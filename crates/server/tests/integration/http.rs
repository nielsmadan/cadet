use cadet_core::{Priority, Revision, Task, TaskKey, TaskUid};
use cadet_remote_protocol::{
    ActorKindDto, COMMAND_HEADER, CreateProjectRequest, ErrorCode, ErrorResponse, GetTaskResponse,
    HealthResponse, IdentityResponse, NextKeyRequest, NextKeyResponse, ProjectConfigResponse,
    ProjectSummaryDto, PutTaskRequest, PutTaskResponse, RemoteUndoExecuteRequest,
    RemoteUndoExecuteResponse, RemoteUndoPreviewResponse, RemoteUndoStatusResponse, ScanResponse,
    StorageKind, TaskDto, TransferLookupResponse, UnownedResponse, UpdateProjectConfigRequest,
    VERSION_HEADER,
};
use cadet_server::auth::{ActorKind, AuthRegistry, IdentitiesPolicy, IdentityRule};
use cadet_server::config::{resolve_bind, resolve_token};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_server::storage::sqlite::SqliteStorage;
use cadet_server::storage::{BoxFuture, ProjectRecord, ScanResult, Storage, StorageError};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::process::Command;
use std::sync::Arc;
use tokio::net::TcpListener;

const TEST_TOKEN: &str = "s3cr3t-test-token";

struct HttpResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("invalid json ({e}) in body: {:?}", self.body))
    }
}

async fn send_raw(addr: SocketAddr, req: String) -> HttpResp {
    tokio::task::spawn_blocking(move || {
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8(raw).unwrap();
        let (head, body_raw) = text
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("missing header separator in {text:?}"));
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut resp_headers = Vec::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                resp_headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let body = if resp_headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("transfer-encoding") && v.eq_ignore_ascii_case("chunked")
        }) {
            decode_chunked(body_raw)
        } else {
            body_raw.to_string()
        };
        HttpResp {
            status,
            headers: resp_headers,
            body,
        }
    })
    .await
    .unwrap()
}

async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty()
        && !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    if !body.is_empty()
        && !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
    {
        req.push_str("Content-Type: application/json\r\n");
    }
    req.push_str("\r\n");
    req.push_str(body);
    send_raw(addr, req).await
}

fn decode_chunked(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((len_hex, rest)) = s.split_once("\r\n") {
        let len = usize::from_str_radix(len_hex.trim(), 16).unwrap();
        if len == 0 {
            break;
        }
        out.push_str(&rest[..len]);
        s = &rest[len + 2..];
    }
    out
}

async fn send_chunked(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Transfer-Encoding: chunked\r\nContent-Type: application/json\r\n"
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    if !body.is_empty() {
        req.push_str(&format!("{:x}\r\n{body}\r\n", body.len()));
    }
    req.push_str("0\r\n\r\n");
    send_raw(addr, req).await
}

async fn spawn_server(storage: Arc<dyn Storage>, max_body_bytes: usize) -> SocketAddr {
    let state = AppState::new(storage, TEST_TOKEN.into(), max_body_bytes);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    addr
}

fn project_config(id: &str, with_owner: bool) -> String {
    let owner = if with_owner {
        "\n[[fields]]\nname = \"owner\"\ntype = \"string\"\n"
    } else {
        ""
    };
    format!(
        "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"WRK\"\n\n\
         [tasks]\nmatch = \"frontmatter\"\n\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n{owner}"
    )
}

fn sample_task(key_num: u32, title: &str) -> Task {
    Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("WRK", key_num),
        title: title.into(),
        state: "todo".into(),
        created: "2026-01-02T03:04:05Z".parse().unwrap(),
        updated: "2026-01-02T03:04:05Z".parse().unwrap(),
        due: None,
        priority: Priority::Normal,
        tags: vec!["http".into()],
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: vec![],
        parent: None,
        fields: BTreeMap::new(),
        body: "notes".into(),
    }
}

struct FailingStorage;

impl Storage for FailingStorage {
    fn health_check(&self) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret db path /var/x".into())) })
    }
    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret db path /var/x".into())) })
    }
    fn create_project(
        &self,
        _id: String,
        _config_toml: String,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret".into())) })
    }
    fn get_project(
        &self,
        _project_id: &str,
    ) -> BoxFuture<'_, Result<Option<ProjectRecord>, StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret".into())) })
    }
    fn save_project_config(
        &self,
        _project_id: &str,
        _config_toml: String,
        _expected_version: Option<i64>,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret".into())) })
    }
    fn allocate_key_number(
        &self,
        _project_id: &str,
        _prefix: &str,
    ) -> BoxFuture<'_, Result<u32, StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret".into())) })
    }
    fn get_task(
        &self,
        _project_id: &str,
        _uid: TaskUid,
    ) -> BoxFuture<'_, Result<Option<Task>, StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret".into())) })
    }
    fn put_task(
        &self,
        _project_id: &str,
        _task: Task,
        _expected: Option<Revision>,
        _intent: cadet_server::storage::WriteIntent,
    ) -> BoxFuture<'_, Result<(Revision, cadet_server::storage::Written), StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret".into())) })
    }
    fn delete_task(
        &self,
        _project_id: &str,
        _uid: TaskUid,
        _expected: Option<Revision>,
        _command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<cadet_server::storage::Written, StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret".into())) })
    }
    fn scan(
        &self,
        _project_id: &str,
        _since: Option<&str>,
    ) -> BoxFuture<'_, Result<ScanResult, StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret".into())) })
    }
    fn unowned_task_uids(
        &self,
        _project_id: &str,
    ) -> BoxFuture<'_, Result<Vec<TaskUid>, StorageError>> {
        Box::pin(async { Err(StorageError::Internal("secret".into())) })
    }
}

#[tokio::test]
async fn healthz_is_public_and_reports_unhealthy_storage() {
    let ok_addr = spawn_server(Arc::new(SqliteStorage::open_in_memory(60).unwrap()), 1024).await;
    let resp = send(ok_addr, "GET", "/healthz", &[], "").await;
    assert_eq!(resp.status, 200);
    let body: HealthResponse = resp.json();
    assert_eq!(body.status, "ok");
    assert_eq!(body.version, env!("CADET_VERSION"));

    let bad_addr = spawn_server(Arc::new(FailingStorage), 1024).await;
    let resp = send(bad_addr, "GET", "/healthz", &[], "").await;
    assert_eq!(resp.status, 503);
    let err: ErrorResponse = resp.json();
    assert_eq!(err.code, ErrorCode::Internal);
    assert_eq!(err.message, "storage unavailable");

    let auth_header = format!("Bearer {TEST_TOKEN}");
    let resp = send(
        bad_addr,
        "GET",
        "/v1/projects",
        &[("Authorization", &auth_header)],
        "",
    )
    .await;
    assert_eq!(resp.status, 500);
    let err: ErrorResponse = resp.json();
    assert_eq!(err.code, ErrorCode::Internal);
    assert_eq!(err.message, "internal server error");
}

#[tokio::test]
async fn bearer_auth_enforces_rfc6750_and_exact_token() {
    let addr = spawn_server(Arc::new(SqliteStorage::open_in_memory(60).unwrap()), 1024).await;
    let wrong = "Bearer wrong-token";
    let prefix = format!("Bearer {}", &TEST_TOKEN[..TEST_TOKEN.len() - 1]);
    let double_space = format!("Bearer  {TEST_TOKEN}");
    let basic = format!("Basic {TEST_TOKEN}");

    let rejected: Vec<Vec<(&str, &str)>> = vec![
        vec![],
        vec![("Authorization", &basic)],
        vec![("Authorization", "Bearer ")],
        vec![("Authorization", wrong)],
        vec![("Authorization", &prefix)],
        vec![("Authorization", &double_space)],
        vec![
            ("Authorization", "Bearer s3cr3t-test-token"),
            ("Authorization", "Bearer s3cr3t-test-token"),
        ],
    ];
    for headers in rejected {
        let resp = send(addr, "GET", "/v1/projects", &headers, "").await;
        assert_eq!(resp.status, 401, "headers: {headers:?}");
        let err: ErrorResponse = resp.json();
        assert_eq!(err.code, ErrorCode::Unauthorized);
    }

    let unauth_unknown = send(addr, "GET", "/v1/unknown", &[], "").await;
    assert_eq!(unauth_unknown.status, 401);
    assert_eq!(
        unauth_unknown.json::<ErrorResponse>().code,
        ErrorCode::Unauthorized
    );

    let auth_val = format!("Bearer {TEST_TOKEN}");
    let auth_unknown = send(
        addr,
        "GET",
        "/v1/unknown",
        &[("Authorization", &auth_val)],
        "",
    )
    .await;
    assert_eq!(auth_unknown.status, 404);
    assert_eq!(
        auth_unknown.json::<ErrorResponse>().code,
        ErrorCode::NotFound
    );

    for scheme in ["Bearer", "bearer", "BeArEr"] {
        let val = format!("{scheme} {TEST_TOKEN}");
        let resp = send(addr, "GET", "/v1/projects", &[("Authorization", &val)], "").await;
        assert_eq!(resp.status, 200, "scheme: {scheme}");
        let projects: Vec<ProjectSummaryDto> = resp.json();
        assert!(projects.is_empty());
    }
}

#[tokio::test]
async fn full_http_lifecycle_and_error_contracts() {
    let addr = spawn_server(
        Arc::new(SqliteStorage::open_in_memory(60).unwrap()),
        64 * 1024,
    )
    .await;
    let auth_val = format!("Bearer {TEST_TOKEN}");
    let auth = [("Authorization", auth_val.as_str())];

    let create_body = serde_json::to_string(&CreateProjectRequest {
        id: "work".into(),
        config_toml: project_config("work", false),
        force: false,
    })
    .unwrap();
    let resp = send(addr, "POST", "/v1/projects", &auth, &create_body).await;
    assert_eq!(resp.status, 201);
    let created: ProjectSummaryDto = resp.json();
    assert_eq!(created.id, "work");
    assert_eq!(created.config_version, 1);

    let resp = send(addr, "GET", "/v1/projects", &auth, "").await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json::<Vec<ProjectSummaryDto>>(), vec![created]);

    let dup = send(addr, "POST", "/v1/projects", &auth, &create_body).await;
    assert_eq!(dup.status, 409);
    assert_eq!(dup.json::<ErrorResponse>().code, ErrorCode::Conflict);

    let bad_toml = serde_json::to_string(&CreateProjectRequest {
        id: "broken".into(),
        config_toml: "not toml {{{".into(),
        force: false,
    })
    .unwrap();
    let resp = send(addr, "POST", "/v1/projects", &auth, &bad_toml).await;
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json::<ErrorResponse>().code, ErrorCode::BadRequest);

    let resp = send(addr, "GET", "/v1/projects/work/config", &auth, "").await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("etag"), Some("\"1\""));
    let cfg: ProjectConfigResponse = resp.json();
    assert_eq!(cfg.version, 1);

    for inm in ["\"1\"", "W/\"1\"", "*"] {
        let resp = send(
            addr,
            "GET",
            "/v1/projects/work/config",
            &[("Authorization", &auth_val), ("If-None-Match", inm)],
            "",
        )
        .await;
        assert_eq!(resp.status, 304, "If-None-Match: {inm}");
        assert_eq!(resp.header("etag"), Some("\"1\""));
        assert!(resp.body.is_empty());
    }

    let resp = send(
        addr,
        "GET",
        "/v1/projects/work/config",
        &[("Authorization", &auth_val), ("If-None-Match", "\"99\"")],
        "",
    )
    .await;
    assert_eq!(resp.status, 200);

    let resp = send(addr, "GET", "/v1/projects/work/unowned", &auth, "").await;
    assert_eq!(resp.status, 422);
    assert_eq!(
        resp.json::<ErrorResponse>().code,
        ErrorCode::UnsafeOwnership
    );

    let update_cfg_body = serde_json::to_string(&UpdateProjectConfigRequest {
        config_toml: project_config("work", true),
        expected_version: Some(1),
    })
    .unwrap();
    let resp = send(
        addr,
        "PUT",
        "/v1/projects/work/config",
        &auth,
        &update_cfg_body,
    )
    .await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("etag"), Some("\"2\""));
    assert_eq!(resp.json::<ProjectConfigResponse>().version, 2);

    let resp = send(
        addr,
        "PUT",
        "/v1/projects/work/config",
        &auth,
        &update_cfg_body,
    )
    .await;
    assert_eq!(resp.status, 409);
    assert_eq!(
        resp.json::<ErrorResponse>().code,
        ErrorCode::RevisionMismatch
    );

    let next_body = serde_json::to_string(&NextKeyRequest {
        prefix: "WRK".into(),
    })
    .unwrap();
    let resp = send(
        addr,
        "POST",
        "/v1/projects/work/next-key",
        &auth,
        &next_body,
    )
    .await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json::<NextKeyResponse>().number, 1);

    let mut task = sample_task(1, "first task");
    let uid = task.uid.as_str().to_string();
    let put_body = serde_json::to_string(&PutTaskRequest {
        task: TaskDto::from_task_legacy(&task).unwrap(),
        expected_revision: None,
        operation: None,
        normalize_due_spelling: false,
        set: Default::default(),
        transfer_from: None,
        parent_aware: true,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{uid}"),
        &auth,
        &put_body,
    )
    .await;
    assert_eq!(resp.status, 200);
    let put_resp: PutTaskResponse = resp.json();
    let rev1 = put_resp.revision.clone();

    let resp = send(
        addr,
        "GET",
        &format!("/v1/projects/work/tasks/{uid}"),
        &auth,
        "",
    )
    .await;
    assert_eq!(resp.status, 200);
    let got: GetTaskResponse = resp.json();
    assert_eq!(got.revision, rev1);
    assert_eq!(Task::try_from(got.task).unwrap(), task);

    let missing_uid = TaskUid::generate().as_str().to_string();
    let resp = send(
        addr,
        "GET",
        &format!("/v1/projects/work/tasks/{missing_uid}"),
        &auth,
        "",
    )
    .await;
    assert_eq!(resp.status, 404);
    assert_eq!(resp.json::<ErrorResponse>().code, ErrorCode::NotFound);

    let resp = send(
        addr,
        "GET",
        &format!("/v1/projects/nope/tasks/{uid}"),
        &auth,
        "",
    )
    .await;
    assert_eq!(resp.status, 404);
    assert_eq!(
        resp.json::<ErrorResponse>().code,
        ErrorCode::ProjectNotFound
    );

    let resp = send(addr, "GET", "/v1/projects/work/tasks/not-a-ulid", &auth, "").await;
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json::<ErrorResponse>().code, ErrorCode::BadRequest);

    let mismatch_resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{missing_uid}"),
        &auth,
        &put_body,
    )
    .await;
    assert_eq!(mismatch_resp.status, 400);
    assert_eq!(
        mismatch_resp.json::<ErrorResponse>().code,
        ErrorCode::BadRequest
    );

    task.title = "updated".into();
    let stale_put = serde_json::to_string(&PutTaskRequest {
        task: TaskDto::from_task_legacy(&task).unwrap(),
        expected_revision: Some("wrong-rev".into()),
        operation: None,
        normalize_due_spelling: false,
        set: Default::default(),
        transfer_from: None,
        parent_aware: true,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{uid}"),
        &auth,
        &stale_put,
    )
    .await;
    assert_eq!(resp.status, 409);
    assert_eq!(
        resp.json::<ErrorResponse>().code,
        ErrorCode::RevisionMismatch
    );

    let resp = send(addr, "GET", "/v1/projects/work/unowned", &auth, "").await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json::<UnownedResponse>().uids, vec![uid.clone()]);

    let resp = send(addr, "GET", "/v1/projects/work/scan", &auth, "").await;
    assert_eq!(resp.status, 200);
    let ScanResponse::Snapshot {
        complete,
        tasks,
        cursor,
        ..
    } = resp.json()
    else {
        panic!("expected snapshot");
    };
    assert!(complete);
    assert_eq!(tasks.len(), 1);

    let resp = send(
        addr,
        "GET",
        &format!("/v1/projects/work/scan?since={cursor}"),
        &auth,
        "",
    )
    .await;
    assert_eq!(resp.status, 200);
    let ScanResponse::Delta {
        upserts,
        deletes,
        cursor: empty_delta_cursor,
        ..
    } = resp.json()
    else {
        panic!("expected delta");
    };
    assert!(upserts.is_empty());
    assert!(deletes.is_empty());
    assert_eq!(empty_delta_cursor, cursor);

    let update_put = serde_json::to_string(&PutTaskRequest {
        task: TaskDto::from_task_legacy(&task).unwrap(),
        expected_revision: Some(rev1),
        operation: None,
        normalize_due_spelling: false,
        set: Default::default(),
        transfer_from: None,
        parent_aware: true,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{uid}"),
        &auth,
        &update_put,
    )
    .await;
    assert_eq!(resp.status, 200);

    let resp = send(
        addr,
        "GET",
        &format!("/v1/projects/work/scan?since={cursor}"),
        &auth,
        "",
    )
    .await;
    assert_eq!(resp.status, 200);
    let ScanResponse::Delta {
        upserts,
        deletes,
        cursor: after_upsert_cursor,
        ..
    } = resp.json()
    else {
        panic!("expected delta after upsert");
    };
    assert_eq!(upserts.len(), 1);
    assert_eq!(Task::try_from(upserts[0].clone()).unwrap(), task);
    assert!(deletes.is_empty());
    assert_ne!(after_upsert_cursor, cursor);

    for qs in ["?since=abc", "?since="] {
        let resp = send(
            addr,
            "GET",
            &format!("/v1/projects/work/scan{qs}"),
            &auth,
            "",
        )
        .await;
        assert_eq!(resp.status, 200, "qs: {qs}");
        assert!(
            matches!(
                resp.json::<ScanResponse>(),
                ScanResponse::Snapshot { complete: true, .. }
            ),
            "qs: {qs}"
        );
    }

    let resp = send(
        addr,
        "DELETE",
        &format!("/v1/projects/work/tasks/{uid}?expected_revision=wrong"),
        &auth,
        "",
    )
    .await;
    assert_eq!(resp.status, 409);
    assert_eq!(
        resp.json::<ErrorResponse>().code,
        ErrorCode::RevisionMismatch
    );

    let resp = send(
        addr,
        "DELETE",
        &format!("/v1/projects/work/tasks/{uid}?expected_revision="),
        &auth,
        "",
    )
    .await;
    assert_eq!(resp.status, 204);

    let resp = send(
        addr,
        "GET",
        &format!("/v1/projects/work/scan?since={after_upsert_cursor}"),
        &auth,
        "",
    )
    .await;
    assert_eq!(resp.status, 200);
    let ScanResponse::Delta {
        upserts,
        deletes,
        cursor: after_delete_cursor,
        ..
    } = resp.json()
    else {
        panic!("expected delta after delete");
    };
    assert!(upserts.is_empty());
    assert_eq!(deletes, vec![uid.clone()]);
    assert_ne!(after_delete_cursor, after_upsert_cursor);

    let resp = send(
        addr,
        "DELETE",
        &format!("/v1/projects/work/tasks/{uid}"),
        &auth,
        "",
    )
    .await;
    assert_eq!(resp.status, 404);
    assert_eq!(resp.json::<ErrorResponse>().code, ErrorCode::NotFound);

    let resp = send(addr, "POST", "/v1/projects", &auth, "{broken").await;
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json::<ErrorResponse>().code, ErrorCode::BadRequest);
}

#[tokio::test]
async fn body_size_limit_returns_json_413_for_fixed_and_chunked_requests() {
    let limit = 64;
    let addr = spawn_server(Arc::new(SqliteStorage::open_in_memory(60).unwrap()), limit).await;
    let auth_val = format!("Bearer {TEST_TOKEN}");
    let auth = [("Authorization", auth_val.as_str())];

    let exact_bad_json = "x".repeat(limit);
    let resp = send(addr, "POST", "/v1/projects", &auth, &exact_bad_json).await;
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json::<ErrorResponse>().code, ErrorCode::BadRequest);

    let over = "x".repeat(limit + 1);
    let resp = send(addr, "POST", "/v1/projects", &auth, &over).await;
    assert_eq!(resp.status, 413);
    assert_eq!(
        resp.json::<ErrorResponse>().code,
        ErrorCode::PayloadTooLarge
    );

    let resp = send_chunked(addr, "POST", "/v1/projects", &auth, &over).await;
    assert_eq!(resp.status, 413);
    assert_eq!(
        resp.json::<ErrorResponse>().code,
        ErrorCode::PayloadTooLarge
    );
}

#[test]
fn config_bind_precedence_and_token_validation() {
    assert_eq!(
        resolve_bind(Some("127.0.0.1:9000"), Some("7000"), "0.0.0.0").unwrap(),
        "127.0.0.1:9000".parse().unwrap()
    );
    assert_eq!(
        resolve_bind(Some("  "), Some("7000"), "0.0.0.0").unwrap(),
        "0.0.0.0:7000".parse().unwrap()
    );
    assert_eq!(
        resolve_bind(None, Some(""), "0.0.0.0").unwrap(),
        "0.0.0.0:8080".parse().unwrap()
    );
    assert_eq!(
        resolve_bind(None, None, "0.0.0.0").unwrap(),
        "0.0.0.0:8080".parse().unwrap()
    );
    assert!(resolve_token(None).is_err());
    assert!(resolve_token(Some("   ")).is_err());
    assert!(resolve_token(Some(" abc")).is_err());
    assert!(resolve_token(Some("abc ")).is_err());
    assert!(resolve_token(Some("abc\n")).is_err());
    assert_eq!(resolve_token(Some("abc")).unwrap(), "abc");

    let cli = cadet_server::config::Cli {
        bind: None,
        db: Some(std::path::PathBuf::from("cadet.db")),
        config: None,
        token: Some("super-secret-token".into()),
        tombstone_retention_secs: 60,
        max_body_bytes: 1024,
    };
    let cli_dbg = format!("{cli:?}");
    assert!(cli_dbg.contains("[REDACTED]"));
    assert!(!cli_dbg.contains("super-secret-token"));
    let cfg = cli.into_config(None, || Ok(false)).unwrap();
    let cfg_dbg = format!("{cfg:?}");
    assert!(cfg_dbg.contains("[REDACTED]"));
    assert!(!cfg_dbg.contains("super-secret-token"));
}

#[test]
fn binary_reports_version_and_fails_closed_without_token() {
    let bin = env!("CARGO_BIN_EXE_cadet-server");

    let ver = Command::new(bin).arg("--version").output().unwrap();
    assert!(
        ver.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ver.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&ver.stdout).trim(),
        format!("cadet-server {}", env!("CADET_VERSION"))
    );

    let missing = Command::new(bin)
        .env_remove("CADET_SERVER_TOKEN")
        .env("PORT", "0")
        .output()
        .unwrap();
    assert!(!missing.status.success());

    let blank = Command::new(bin)
        .env("CADET_SERVER_TOKEN", "   ")
        .env("PORT", "0")
        .output()
        .unwrap();
    assert!(!blank.status.success());
}

#[tokio::test]
async fn http_transfer_config_flag_put_idempotency_and_lookup_route() {
    let storage = Arc::new(SqliteStorage::open_in_memory(60).unwrap());
    let addr = spawn_server(storage, 2 * 1024 * 1024).await;
    let auth = [("Authorization", format!("Bearer {TEST_TOKEN}"))];
    let auth_ref: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let create_body = serde_json::to_string(&CreateProjectRequest {
        id: "work".into(),
        config_toml: project_config("work", true),
        force: false,
    })
    .unwrap();
    let resp = send(addr, "POST", "/v1/projects", &auth_ref, &create_body).await;
    assert_eq!(resp.status, 201);

    let resp = send(addr, "GET", "/v1/projects/work/config", &auth_ref, "").await;
    assert_eq!(resp.status, 200);
    let cfg_resp: ProjectConfigResponse = resp.json();
    assert!(cfg_resp.supports_transfer);

    let n1_body = serde_json::to_string(&NextKeyRequest {
        prefix: "WRK".into(),
    })
    .unwrap();
    let resp = send(
        addr,
        "POST",
        "/v1/projects/work/next-key",
        &auth_ref,
        &n1_body,
    )
    .await;
    assert_eq!(resp.status, 200);
    let n1 = resp.json::<NextKeyResponse>().number;
    assert_eq!(n1, 1);

    let mut task = sample_task(n1, "via transfer");
    task.renumbered_from = None;
    task.possible_duplicate_of = None;
    let uid = task.uid.as_str().to_string();
    let put_body = serde_json::to_string(&PutTaskRequest {
        task: TaskDto::from_task_legacy(&task).unwrap(),
        expected_revision: None,
        operation: None,
        normalize_due_spelling: true,
        set: Default::default(),
        transfer_from: Some("laptop/LAP-1".into()),
        parent_aware: true,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{uid}"),
        &auth_ref,
        &put_body,
    )
    .await;
    assert_eq!(resp.status, 200);
    let rev1 = resp.json::<PutTaskResponse>().revision;

    // Idempotent retry succeeds with same revision.
    let resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{uid}"),
        &auth_ref,
        &put_body,
    )
    .await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json::<PutTaskResponse>().revision, rev1);

    // Blank / unsafe transfer_from is rejected with 400 BadRequest.
    let bad_task = sample_task(2, "bad from");
    let bad_from_body = serde_json::to_string(&PutTaskRequest {
        task: TaskDto::from_task_legacy(&bad_task).unwrap(),
        expected_revision: None,
        operation: None,
        normalize_due_spelling: true,
        set: Default::default(),
        transfer_from: Some("   ".into()),
        parent_aware: true,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", bad_task.uid.as_str()),
        &auth_ref,
        &bad_from_body,
    )
    .await;
    assert_eq!(resp.status, 400);
    let bad_err = resp.json::<ErrorResponse>();
    assert_eq!(bad_err.code, ErrorCode::BadRequest);
    assert!(
        bad_err.message.contains("invalid transfer source label"),
        "{}",
        bad_err.message
    );

    // Editing the transferred copy on server causes a retry with transfer_from to return 409 RevisionMismatch.
    let mut edited = task.clone();
    edited.title = "edited on server".into();
    let edit_body = serde_json::to_string(&PutTaskRequest {
        task: TaskDto::from_task_legacy(&edited).unwrap(),
        expected_revision: Some(rev1.clone()),
        operation: None,
        normalize_due_spelling: true,
        set: Default::default(),
        transfer_from: None,
        parent_aware: true,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{uid}"),
        &auth_ref,
        &edit_body,
    )
    .await;
    assert_eq!(resp.status, 200);
    let resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{uid}"),
        &auth_ref,
        &put_body,
    )
    .await;
    assert_eq!(resp.status, 409);
    assert_eq!(
        resp.json::<ErrorResponse>().code,
        ErrorCode::RevisionMismatch
    );

    // Lookup route returns 404 for non-transferred key, 404 ProjectNotFound for missing project,
    // 401 Unauthorized without bearer token, and 400 for invalid key.
    let resp = send(
        addr,
        "GET",
        "/v1/projects/work/transfers/WRK-1",
        &auth_ref,
        "",
    )
    .await;
    assert_eq!(resp.status, 404);
    assert_eq!(resp.json::<ErrorResponse>().code, ErrorCode::NotFound);

    let resp = send(
        addr,
        "GET",
        "/v1/projects/nope/transfers/WRK-1",
        &auth_ref,
        "",
    )
    .await;
    assert_eq!(resp.status, 404);
    assert_eq!(
        resp.json::<ErrorResponse>().code,
        ErrorCode::ProjectNotFound
    );

    let resp = send(addr, "GET", "/v1/projects/work/transfers/WRK-1", &[], "").await;
    assert_eq!(resp.status, 401);

    let resp = send(
        addr,
        "GET",
        "/v1/projects/work/transfers/not-a-key",
        &auth_ref,
        "",
    )
    .await;
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json::<ErrorResponse>().code, ErrorCode::BadRequest);
}

#[tokio::test]
async fn http_configured_storage_transfer_lookup_returns_live_hidden_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("cadet");
    let a_dir = dir.path().join("a");
    let b_dir = dir.path().join("b");
    let secret_dir = dir.path().join("secret");
    for (p, id, pref) in [
        (&a_dir, "a", "AAA"),
        (&b_dir, "b", "BBB"),
        (&secret_dir, "secret", "SEC"),
    ] {
        std::fs::create_dir_all(p.join("transferred")).unwrap();
        std::fs::write(
            p.join("project.toml"),
            format!(
                "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{pref}\"\n\
                 [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
            ),
        )
        .unwrap();
    }
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[projects.a]\nbackend = \"markdown\"\npath = \"{}\"\n\
             [projects.b]\nbackend = \"markdown\"\npath = \"{}\"\n\
             [projects.secret]\nbackend = \"markdown\"\npath = \"{}\"\n",
            a_dir.display(),
            b_dir.display(),
            secret_dir.display(),
        ),
    )
    .unwrap();

    let now = jiff::Timestamp::now();
    let u_live = TaskUid::generate();
    let u_hidden = TaskUid::generate();
    let u_deleted = TaskUid::generate();
    std::fs::write(
        a_dir.join("transferred/AAA-1.toml"),
        cadet_core::TransferRecord {
            from_key: TaskKey::new("AAA", 1),
            uid: u_live.clone(),
            to_project: "b".into(),
            to_key: TaskKey::new("BBB", 1),
            transferred_at: now,
        }
        .render_toml(),
    )
    .unwrap();
    std::fs::write(
        b_dir.join("BBB-1.md"),
        format!(
            "---\nuid: {}\nkey: BBB-1\ntitle: Live over HTTP\nstate: todo\n---\n",
            u_live.as_str()
        ),
    )
    .unwrap();
    std::fs::write(
        a_dir.join("transferred/AAA-2.toml"),
        cadet_core::TransferRecord {
            from_key: TaskKey::new("AAA", 2),
            uid: u_hidden.clone(),
            to_project: "secret".into(),
            to_key: TaskKey::new("SEC", 1),
            transferred_at: now,
        }
        .render_toml(),
    )
    .unwrap();
    std::fs::write(
        secret_dir.join("SEC-1.md"),
        format!(
            "---\nuid: {}\nkey: SEC-1\ntitle: Secret task\nstate: todo\n---\n",
            u_hidden.as_str()
        ),
    )
    .unwrap();
    std::fs::write(
        a_dir.join("transferred/AAA-3.toml"),
        cadet_core::TransferRecord {
            from_key: TaskKey::new("AAA", 3),
            uid: u_deleted,
            to_project: "b".into(),
            to_key: TaskKey::new("BBB", 9),
            transferred_at: now,
        }
        .render_toml(),
    )
    .unwrap();

    let storage = Arc::new(ConfiguredStorage::open(home, Some(&["a".into(), "b".into()])).unwrap());
    let addr = spawn_server(storage, 2 * 1024 * 1024).await;
    let auth = [("Authorization", format!("Bearer {TEST_TOKEN}"))];
    let auth_ref: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let r1 = send(addr, "GET", "/v1/projects/a/transfers/AAA-1", &auth_ref, "").await;
    assert_eq!(r1.status, 200);
    assert!(matches!(
        r1.json::<TransferLookupResponse>(),
        TransferLookupResponse::Live { ref project, ref key, .. } if project == "b" && key == "BBB-1"
    ));

    let r2 = send(addr, "GET", "/v1/projects/a/transfers/AAA-2", &auth_ref, "").await;
    assert_eq!(r2.status, 200);
    assert!(!r2.body.contains("secret") && !r2.body.contains("SEC-1"));
    assert!(matches!(
        r2.json::<TransferLookupResponse>(),
        TransferLookupResponse::Hidden { .. }
    ));

    let r3 = send(addr, "GET", "/v1/projects/a/transfers/AAA-3", &auth_ref, "").await;
    assert_eq!(r3.status, 200);
    assert!(matches!(
        r3.json::<TransferLookupResponse>(),
        TransferLookupResponse::Deleted { ref project, ref key, .. } if project == "b" && key == "BBB-9"
    ));
}

#[tokio::test]
async fn standalone_rejects_bad_due_default_in_project_create_and_config_update() {
    let storage = Arc::new(SqliteStorage::open_in_memory(3600).unwrap());
    let addr = spawn_server(storage, 2 * 1024 * 1024).await;
    let auth = [("Authorization", format!("Bearer {TEST_TOKEN}"))];
    let auth_ref: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let good_toml = "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
                     [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n";
    let bad_toml = format!("{good_toml}\n[defaults]\ndue = \"7日\"\n");

    let create_bad = send(
        addr,
        "POST",
        "/v1/projects",
        &auth_ref,
        &serde_json::to_string(&CreateProjectRequest {
            id: "p".into(),
            config_toml: bad_toml.clone(),
            force: false,
        })
        .unwrap(),
    )
    .await;
    assert_eq!(create_bad.status, 400, "{}", create_bad.body);
    assert!(create_bad.body.contains("due"), "{}", create_bad.body);

    let create_ok = send(
        addr,
        "POST",
        "/v1/projects",
        &auth_ref,
        &serde_json::to_string(&CreateProjectRequest {
            id: "p".into(),
            config_toml: good_toml.into(),
            force: false,
        })
        .unwrap(),
    )
    .await;
    assert_eq!(create_ok.status, 201, "{}", create_ok.body);

    let update_bad = send(
        addr,
        "PUT",
        "/v1/projects/p/config",
        &auth_ref,
        &serde_json::to_string(&UpdateProjectConfigRequest {
            config_toml: bad_toml,
            expected_version: Some(1),
        })
        .unwrap(),
    )
    .await;
    assert_eq!(update_bad.status, 400, "{}", update_bad.body);
    assert!(update_bad.body.contains("due"), "{}", update_bad.body);
}

fn create_md_project(dir: &std::path::Path, id: &str, prefix: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("project.toml"),
        format!(
            "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\n\
             [[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n"
        ),
    )
    .unwrap();
}

fn write_home_config(home: &std::path::Path, entries: &[(&str, &std::path::Path)]) {
    let text = entries
        .iter()
        .map(|(id, path)| {
            format!(
                "[projects.{id}]\nbackend = \"markdown\"\npath = \"{}\"\n",
                path.display()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(home.join("config.toml"), text).unwrap();
}

async fn assert_project_looks_absent(
    addr: SocketAddr,
    auth: &[(&str, &str)],
    project: &str,
    uid: &TaskUid,
) {
    let list = send(addr, "GET", "/v1/projects", auth, "").await;
    assert_eq!(list.status, 200, "{}", list.body);
    let listed: Vec<ProjectSummaryDto> = list.json();
    assert!(
        !listed.iter().any(|p| p.id == project),
        "{project} should not be listed: {listed:?}"
    );

    let dummy_put = serde_json::to_string(&PutTaskRequest {
        task: TaskDto {
            uid: uid.as_str().to_string(),
            key: "PRV-1".into(),
            title: "probe".into(),
            state: "todo".into(),
            created: "2026-01-01T00:00:00Z".into(),
            updated: "2026-01-01T00:00:00Z".into(),
            due: None,
            priority: cadet_remote_protocol::PriorityDto::Normal,
            priority_name: None,
            tags: vec![],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: vec![],
            parent: None,
            has_hidden_sub_tasks: false,
            fields: std::collections::BTreeMap::new(),
            body: String::new(),
        },
        expected_revision: None,
        operation: None,
        normalize_due_spelling: false,
        set: std::collections::BTreeSet::new(),
        transfer_from: None,
        parent_aware: false,
        allow_open_sub_tasks: false,
    })
    .unwrap();

    let dummy_undo = serde_json::to_string(&RemoteUndoExecuteRequest {
        command_id: uid.as_str().to_string(),
        op_id: "0123456789abcdef".into(),
        preview_token: "fedcba9876543210".into(),
    })
    .unwrap();

    for (method, path, body) in [
        ("GET", format!("/v1/projects/{project}/config"), ""),
        (
            "PUT",
            format!("/v1/projects/{project}/config"),
            r#"{"config_toml":"","expected_version":null}"#,
        ),
        (
            "POST",
            format!("/v1/projects/{project}/next-key"),
            r#"{"prefix":"PRV"}"#,
        ),
        ("GET", format!("/v1/projects/{project}/scan"), ""),
        (
            "GET",
            format!("/v1/projects/{project}/tasks/{}", uid.as_str()),
            "",
        ),
        (
            "PUT",
            format!("/v1/projects/{project}/tasks/{}", uid.as_str()),
            dummy_put.as_str(),
        ),
        (
            "DELETE",
            format!("/v1/projects/{project}/tasks/{}", uid.as_str()),
            "",
        ),
        ("GET", format!("/v1/projects/{project}/unowned"), ""),
        ("GET", format!("/v1/projects/{project}/transfers/PRV-1"), ""),
        ("POST", format!("/v1/projects/{project}/undo/preview"), ""),
        (
            "POST",
            format!("/v1/projects/{project}/undo"),
            dummy_undo.as_str(),
        ),
        (
            "GET",
            format!(
                "/v1/projects/{project}/undo/status?command_id={}&op_id=0123456789abcdef&preview_token=fedcba9876543210",
                uid.as_str()
            ),
            "",
        ),
    ] {
        let resp = send(addr, method, &path, auth, body).await;
        assert_eq!(resp.status, 404, "{method} {path}: {}", resp.body);
        if path.contains("/undo") {
            assert_eq!(
                resp.header("vary"),
                Some("Authorization"),
                "{method} {path}"
            );
            assert_eq!(
                resp.header("cache-control"),
                Some("no-store"),
                "{method} {path}"
            );
        }
        let err: ErrorResponse = resp.json();
        assert_eq!(
            err.code,
            ErrorCode::ProjectNotFound,
            "{method} {path}: {}",
            err.message
        );
        assert_eq!(err.message, format!("project not found: {project}"));
    }
}

#[tokio::test]
async fn excluded_project_looks_absent_on_every_route_including_transfers_and_prereqs() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let shared_dir = dir.path().join("shared");
    let private_dir = dir.path().join("private-vault");
    std::fs::create_dir_all(&home).unwrap();
    create_md_project(&shared_dir, "shared", "SHR");
    create_md_project(&private_dir, "private-vault", "PRV");
    write_home_config(
        &home,
        &[("shared", &shared_dir), ("private-vault", &private_dir)],
    );

    let now: jiff::Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    let u_priv = TaskUid::generate();
    let u_dep = TaskUid::generate();
    let u_transferred = TaskUid::generate();

    std::fs::write(
        private_dir.join("PRV-1-secret.md"),
        format!(
            "---\nuid: {}\nkey: PRV-1\ntitle: Top Secret\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\npriority: normal\n---\n",
            u_priv.as_str()
        ),
    )
    .unwrap();
    std::fs::write(
        private_dir.join("PRV-2-moved.md"),
        format!(
            "---\nuid: {}\nkey: PRV-2\ntitle: Moved Secret\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\npriority: normal\n---\n",
            u_transferred.as_str()
        ),
    )
    .unwrap();
    std::fs::write(
        shared_dir.join("SHR-1-waiting.md"),
        format!(
            "---\nuid: {}\nkey: SHR-1\ntitle: Waiting on private\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\npriority: normal\ndepends_on:\n- {}\n---\n",
            u_dep.as_str(),
            u_priv.as_str()
        ),
    )
    .unwrap();
    std::fs::create_dir_all(shared_dir.join("transferred")).unwrap();
    std::fs::write(
        shared_dir.join("transferred/SHR-9.toml"),
        cadet_core::TransferRecord {
            from_key: TaskKey::new("SHR", 9),
            uid: u_transferred,
            to_project: "private-vault".into(),
            to_key: TaskKey::new("PRV", 2),
            transferred_at: now,
        }
        .render_toml(),
    )
    .unwrap();

    let all_filter = cadet_registry::ProjectFilter::parse(Some(&["*".into()]), None).unwrap();
    let storage_all =
        Arc::new(ConfiguredStorage::open_with_filter(home.clone(), all_filter).unwrap());
    let addr_all = spawn_server(storage_all, 2 * 1024 * 1024).await;
    let auth = [("Authorization", format!("Bearer {TEST_TOKEN}"))];
    let auth_ref: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let live_lookup = send(
        addr_all,
        "GET",
        "/v1/projects/shared/transfers/SHR-9",
        &auth_ref,
        "",
    )
    .await;
    assert_eq!(live_lookup.status, 200);
    assert!(matches!(
        live_lookup.json::<TransferLookupResponse>(),
        TransferLookupResponse::Live { ref project, ref key, .. }
            if project == "private-vault" && key == "PRV-2"
    ));

    let filtered =
        cadet_registry::ProjectFilter::parse(Some(&["*".into()]), Some(&["private-*".into()]))
            .unwrap();
    let storage = Arc::new(ConfiguredStorage::open_with_filter(home, filtered).unwrap());
    let addr = spawn_server(storage, 2 * 1024 * 1024).await;

    assert_project_looks_absent(addr, &auth_ref, "private-vault", &u_priv).await;
    assert_project_looks_absent(addr, &auth_ref, "never-existed", &u_priv).await;

    let hidden_lookup = send(
        addr,
        "GET",
        "/v1/projects/shared/transfers/SHR-9",
        &auth_ref,
        "",
    )
    .await;
    assert_eq!(hidden_lookup.status, 200);
    assert!(
        !hidden_lookup.body.contains("private-vault") && !hidden_lookup.body.contains("PRV-2"),
        "{}",
        hidden_lookup.body
    );
    assert!(matches!(
        hidden_lookup.json::<TransferLookupResponse>(),
        TransferLookupResponse::Hidden { .. }
    ));

    let got: GetTaskResponse = send(
        addr,
        "GET",
        &format!("/v1/projects/shared/tasks/{}", u_dep.as_str()),
        &auth_ref,
        "",
    )
    .await
    .json();
    let mut claimed = got.task.clone();
    claimed.state = "doing".into();
    claimed.fields.insert(
        "owner".into(),
        cadet_remote_protocol::FieldValueDto::Str("alice".into()),
    );
    let claim_body = serde_json::to_string(&PutTaskRequest {
        task: claimed,
        expected_revision: Some(got.revision),
        operation: Some(cadet_remote_protocol::WriteOperationDto::Claim),
        normalize_due_spelling: false,
        set: std::collections::BTreeSet::new(),
        transfer_from: None,
        parent_aware: false,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let claim_resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/shared/tasks/{}", u_dep.as_str()),
        &auth_ref,
        &claim_body,
    )
    .await;
    assert_eq!(claim_resp.status, 409, "{}", claim_resp.body);
    assert!(
        claim_resp.body.contains("is waiting for"),
        "{}",
        claim_resp.body
    );
    let private_path_str = private_dir.to_string_lossy();
    assert!(
        !claim_resp.body.contains("private-vault")
            && !claim_resp.body.contains("PRV-1")
            && !claim_resp.body.contains("Top Secret")
            && !claim_resp.body.contains(private_path_str.as_ref()),
        "excluded project leaked in prerequisite error: {}",
        claim_resp.body
    );

    let u_shared_needed = TaskUid::generate();
    std::fs::write(
        shared_dir.join("SHR-2-needed.md"),
        format!(
            "---\nuid: {}\nkey: SHR-2\ntitle: Needed by private\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\npriority: normal\n---\n",
            u_shared_needed.as_str()
        ),
    )
    .unwrap();
    let u_priv_dependent = TaskUid::generate();
    std::fs::write(
        private_dir.join("PRV-3-dependent.md"),
        format!(
            "---\nuid: {}\nkey: PRV-3\ntitle: Private Dependent\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\npriority: normal\ndepends_on:\n- {}\n---\n",
            u_priv_dependent.as_str(),
            u_shared_needed.as_str()
        ),
    )
    .unwrap();
    let got_needed: GetTaskResponse = send(
        addr,
        "GET",
        &format!("/v1/projects/shared/tasks/{}", u_shared_needed.as_str()),
        &auth_ref,
        "",
    )
    .await
    .json();
    let del_resp = send(
        addr,
        "DELETE",
        &format!(
            "/v1/projects/shared/tasks/{}?expected_revision={}",
            u_shared_needed.as_str(),
            got_needed.revision
        ),
        &auth_ref,
        "",
    )
    .await;
    assert_eq!(del_resp.status, 409, "{}", del_resp.body);
    assert!(
        del_resp.body.contains("another task depends on it"),
        "{}",
        del_resp.body
    );
    assert!(
        !del_resp.body.contains("private-vault")
            && !del_resp.body.contains("PRV-3")
            && !del_resp.body.contains("Private Dependent")
            && !del_resp.body.contains(private_path_str.as_ref()),
        "excluded project leaked in delete error: {}",
        del_resp.body
    );

    let dup_transfer_body = serde_json::to_string(&PutTaskRequest {
        task: TaskDto {
            uid: u_priv.as_str().to_string(),
            key: "SHR-5".into(),
            title: "Duplicate UID transfer".into(),
            state: "todo".into(),
            created: "2026-01-01T00:00:00Z".into(),
            updated: "2026-01-01T00:00:00Z".into(),
            due: None,
            priority: cadet_remote_protocol::PriorityDto::Normal,
            priority_name: None,
            tags: vec![],
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: vec![],
            parent: None,
            has_hidden_sub_tasks: false,
            fields: std::collections::BTreeMap::new(),
            body: String::new(),
        },
        expected_revision: None,
        operation: None,
        normalize_due_spelling: false,
        set: std::collections::BTreeSet::new(),
        transfer_from: Some("elsewhere/ELS-1".into()),
        parent_aware: false,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let dup_resp = send(
        addr,
        "PUT",
        &format!("/v1/projects/shared/tasks/{}", u_priv.as_str()),
        &auth_ref,
        &dup_transfer_body,
    )
    .await;
    assert_eq!(dup_resp.status, 409, "{}", dup_resp.body);
    assert!(
        !dup_resp.body.contains("private-vault")
            && !dup_resp.body.contains("PRV-1")
            && !dup_resp.body.contains("Top Secret")
            && !dup_resp.body.contains(private_path_str.as_ref()),
        "excluded project leaked in transfer duplicate error: {}",
        dup_resp.body
    );
}

#[tokio::test]
async fn server_reloads_home_projects_without_restart_and_survives_broken_home_config() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let alpha_dir = dir.path().join("alpha");
    let beta_dir = dir.path().join("beta");
    let priv_dir = dir.path().join("private-new");
    std::fs::create_dir_all(&home).unwrap();
    create_md_project(&alpha_dir, "alpha", "ALP");
    create_md_project(&beta_dir, "beta", "BET");
    create_md_project(&priv_dir, "private-new", "PRV");
    write_home_config(&home, &[("alpha", &alpha_dir)]);

    let filter =
        cadet_registry::ProjectFilter::parse(Some(&["*".into()]), Some(&["private-*".into()]))
            .unwrap();
    let storage = Arc::new(ConfiguredStorage::open_with_filter(home.clone(), filter).unwrap());
    let addr = spawn_server(storage, 2 * 1024 * 1024).await;
    let auth = [("Authorization", format!("Bearer {TEST_TOKEN}"))];
    let auth_ref: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let ids =
        |body: Vec<ProjectSummaryDto>| -> Vec<String> { body.into_iter().map(|p| p.id).collect() };

    let list1: Vec<ProjectSummaryDto> = send(addr, "GET", "/v1/projects", &auth_ref, "")
        .await
        .json();
    assert_eq!(ids(list1), vec!["alpha"]);

    write_home_config(
        &home,
        &[
            ("alpha", &alpha_dir),
            ("beta", &beta_dir),
            ("private-new", &priv_dir),
        ],
    );
    let list2: Vec<ProjectSummaryDto> = send(addr, "GET", "/v1/projects", &auth_ref, "")
        .await
        .json();
    assert_eq!(ids(list2), vec!["alpha", "beta"]);
    assert_eq!(
        send(addr, "GET", "/v1/projects/beta/scan", &auth_ref, "")
            .await
            .status,
        200
    );
    assert_project_looks_absent(addr, &auth_ref, "private-new", &TaskUid::generate()).await;

    std::fs::write(home.join("config.toml"), "[projects.broken\n").unwrap();
    let list_broken: Vec<ProjectSummaryDto> = send(addr, "GET", "/v1/projects", &auth_ref, "")
        .await
        .json();
    assert_eq!(ids(list_broken), vec!["alpha", "beta"]);
    assert_eq!(
        send(addr, "GET", "/v1/projects/alpha/scan", &auth_ref, "")
            .await
            .status,
        200
    );
    assert_eq!(
        send(addr, "GET", "/v1/projects/private-new/scan", &auth_ref, "")
            .await
            .status,
        404
    );

    std::fs::remove_file(home.join("config.toml")).unwrap();
    assert_eq!(
        send(addr, "GET", "/v1/projects", &auth_ref, "")
            .await
            .status,
        503
    );
    assert_eq!(
        send(addr, "GET", "/v1/projects/alpha/scan", &auth_ref, "")
            .await
            .status,
        503
    );

    write_home_config(&home, &[("alpha", &alpha_dir)]);
    let list3: Vec<ProjectSummaryDto> = send(addr, "GET", "/v1/projects", &auth_ref, "")
        .await
        .json();
    assert_eq!(ids(list3), vec!["alpha"]);
    assert_project_looks_absent(addr, &auth_ref, "beta", &TaskUid::generate()).await;
}

struct DelayedPutStorage {
    inner: Arc<SqliteStorage>,
    entered: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl Storage for DelayedPutStorage {
    fn health_check(&self) -> BoxFuture<'_, Result<(), StorageError>> {
        self.inner.health_check()
    }
    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StorageError>> {
        self.inner.list_projects()
    }
    fn create_project(
        &self,
        id: String,
        config_toml: String,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        self.inner.create_project(id, config_toml)
    }
    fn get_project(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<Option<ProjectRecord>, StorageError>> {
        self.inner.get_project(project_id)
    }
    fn save_project_config(
        &self,
        project_id: &str,
        config_toml: String,
        expected_version: Option<i64>,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        self.inner
            .save_project_config(project_id, config_toml, expected_version)
    }
    fn allocate_key_number(
        &self,
        project_id: &str,
        prefix: &str,
    ) -> BoxFuture<'_, Result<u32, StorageError>> {
        self.inner.allocate_key_number(project_id, prefix)
    }
    fn get_task(
        &self,
        project_id: &str,
        uid: TaskUid,
    ) -> BoxFuture<'_, Result<Option<Task>, StorageError>> {
        self.inner.get_task(project_id, uid)
    }
    fn put_task(
        &self,
        project_id: &str,
        task: Task,
        expected: Option<Revision>,
        intent: cadet_server::storage::WriteIntent,
    ) -> BoxFuture<'_, Result<(Revision, cadet_server::storage::Written), StorageError>> {
        let project_id = project_id.to_string();
        Box::pin(async move {
            if let Some(tx) = self.entered.lock().await.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().await.take() {
                let _ = rx.await;
            }
            self.inner
                .put_task(&project_id, task, expected, intent)
                .await
        })
    }
    fn delete_task(
        &self,
        project_id: &str,
        uid: TaskUid,
        expected: Option<Revision>,
        command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<cadet_server::storage::Written, StorageError>> {
        self.inner.delete_task(project_id, uid, expected, command)
    }
    fn scan(
        &self,
        project_id: &str,
        since: Option<&str>,
    ) -> BoxFuture<'_, Result<ScanResult, StorageError>> {
        self.inner.scan(project_id, since)
    }
    fn unowned_task_uids(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<Vec<TaskUid>, StorageError>> {
        self.inner.unowned_task_uids(project_id)
    }
}

#[tokio::test]
async fn shutdown_drains_in_flight_write_before_exiting() {
    use std::time::{Duration, Instant};

    let inner = Arc::new(SqliteStorage::open_in_memory(60).unwrap());
    inner
        .create_project("work".into(), project_config("work", false))
        .await
        .unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let storage: Arc<dyn Storage> = Arc::new(DelayedPutStorage {
        inner: Arc::clone(&inner),
        entered: tokio::sync::Mutex::new(Some(entered_tx)),
        release: tokio::sync::Mutex::new(Some(release_rx)),
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(AppState::new(storage, TEST_TOKEN.into(), 2 * 1024 * 1024));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        cadet_server::serve::serve_with_shutdown_grace(
            listener,
            router,
            async move {
                let _ = shutdown_rx.await;
            },
            Duration::from_secs(2),
        )
        .await
    });

    let task = sample_task(1, "in flight during shutdown");
    let uid = task.uid.clone();
    let body = serde_json::to_string(&PutTaskRequest {
        task: TaskDto::from_task_legacy(&task).unwrap(),
        expected_revision: None,
        operation: None,
        normalize_due_spelling: true,
        set: Default::default(),
        transfer_from: None,
        parent_aware: true,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let auth_header = format!("Bearer {TEST_TOKEN}");
    let put_path = format!("/v1/projects/work/tasks/{}", uid.as_str());
    let req_task = tokio::spawn(async move {
        send(
            addr,
            "PUT",
            &put_path,
            &[("Authorization", auth_header.as_str())],
            &body,
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .unwrap()
        .unwrap();
    let started = Instant::now();
    let _ = shutdown_tx.send(());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !server.is_finished(),
        "server must wait for in-flight write"
    );
    let _ = release_tx.send(());

    let resp = tokio::time::timeout(Duration::from_secs(2), req_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resp.status, 200, "{}", resp.body);
    let server_res = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    server_res.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "drain should complete right after write finishes"
    );
    let saved = inner.get_task("work", uid).await.unwrap().unwrap();
    assert_eq!(saved.title, "in flight during shutdown");
}

#[tokio::test]
async fn shutdown_stops_within_grace_with_half_sent_header() {
    use std::time::{Duration, Instant};

    let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::open_in_memory(60).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(AppState::new(storage, TEST_TOKEN.into(), 2 * 1024 * 1024));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let grace = Duration::from_millis(200);
    let server = tokio::spawn(async move {
        cadet_server::serve::serve_with_shutdown_grace(
            listener,
            router,
            async move {
                let _ = shutdown_rx.await;
            },
            grace,
        )
        .await
    });

    let mut stalled = std::net::TcpStream::connect(addr).unwrap();
    stalled.write_all(b"GET /healthz HTTP/1.1\r\n").unwrap();
    assert_eq!(send(addr, "GET", "/healthz", &[], "").await.status, 200);

    let started = Instant::now();
    let _ = shutdown_tx.send(());
    let server_res = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    server_res.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(150) && elapsed < Duration::from_secs(1),
        "expected shutdown near {grace:?}, took {elapsed:?}"
    );
    stalled
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut probe = [0u8; 16];
    match stalled.read(&mut probe) {
        Ok(0) => {}
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            ) => {}
        other => panic!("expected stalled socket to be closed after grace expiry, got {other:?}"),
    }
}

#[tokio::test]
async fn shutdown_stops_within_grace_with_half_sent_body() {
    use std::time::{Duration, Instant};

    let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::open_in_memory(60).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(AppState::new(storage, TEST_TOKEN.into(), 2 * 1024 * 1024));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let grace = Duration::from_millis(200);
    let server = tokio::spawn(async move {
        cadet_server::serve::serve_with_shutdown_grace(
            listener,
            router,
            async move {
                let _ = shutdown_rx.await;
            },
            grace,
        )
        .await
    });

    let mut stalled = tokio::task::spawn_blocking(move || {
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(
            stream,
            "POST /v1/projects HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TEST_TOKEN}\r\n\
             Content-Type: application/json\r\nExpect: 100-continue\r\nContent-Length: 200\r\n\r\n"
        )
        .unwrap();
        let mut interim = Vec::new();
        let mut chunk = [0u8; 64];
        while !interim.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "connection closed before 100 Continue");
            interim.extend_from_slice(&chunk[..n]);
        }
        let text = String::from_utf8(interim).unwrap();
        assert!(text.starts_with("HTTP/1.1 100 Continue"), "{text:?}");
        stream.write_all(br#"{"id":"w"#).unwrap();
        stream
    })
    .await
    .unwrap();

    let started = Instant::now();
    let _ = shutdown_tx.send(());
    let server_res = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    server_res.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(150) && elapsed < Duration::from_secs(1),
        "expected shutdown near {grace:?}, took {elapsed:?}"
    );
    stalled
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut probe = [0u8; 16];
    match stalled.read(&mut probe) {
        Ok(0) => {}
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            ) => {}
        other => panic!("expected stalled socket to be closed after grace expiry, got {other:?}"),
    }
}

#[tokio::test]
async fn header_read_timeout_closes_idle_and_half_sent_connections() {
    use cadet_server::serve::{ServerLimits, serve_with_limits};
    use std::time::Duration;

    let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::open_in_memory(60).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(AppState::new(storage, TEST_TOKEN.into(), 2 * 1024 * 1024));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        serve_with_limits(
            listener,
            router,
            async move {
                let _ = shutdown_rx.await;
            },
            ServerLimits {
                shutdown_grace: Duration::from_secs(1),
                header_read_timeout: Duration::from_millis(200),
                max_connections: 32,
            },
        )
        .await
    });

    assert_eq!(send(addr, "GET", "/healthz", &[], "").await.status, 200);

    let wait_closed = tokio::task::spawn_blocking(move || {
        let mut zero_bytes = std::net::TcpStream::connect(addr).unwrap();
        let mut partial = std::net::TcpStream::connect(addr).unwrap();
        partial.write_all(b"GET /healthz HTTP/1.1\r\n").unwrap();
        let mut idle_keep_alive = std::net::TcpStream::connect(addr).unwrap();
        idle_keep_alive
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(
            idle_keep_alive,
            "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: keep-alive\r\n\r\n"
        )
        .unwrap();
        let mut first_resp = [0u8; 512];
        let n = idle_keep_alive.read(&mut first_resp).unwrap();
        assert!(
            std::str::from_utf8(&first_resp[..n])
                .unwrap()
                .starts_with("HTTP/1.1 200")
        );

        for (label, stream) in [
            ("zero-byte", &mut zero_bytes),
            ("partial", &mut partial),
            ("idle-keep-alive", &mut idle_keep_alive),
        ] {
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut buf = Vec::new();
            let res = stream.read_to_end(&mut buf);
            match res {
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                    ) => {}
                Err(err) => panic!("{label} connection did not close on timeout: {err}"),
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(3), wait_closed)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(send(addr, "GET", "/healthz", &[], "").await.status, 200);
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn body_read_timeout_returns_408_json_for_fixed_and_chunked_bodies() {
    use cadet_server::serve::{ServerLimits, serve_with_limits};
    use std::time::Duration;

    let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::open_in_memory(60).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = AppState::new(storage, TEST_TOKEN.into(), 2 * 1024 * 1024)
        .with_body_read_timeout(Duration::from_millis(200));
    let router = build_router(state);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        serve_with_limits(
            listener,
            router,
            async move {
                let _ = shutdown_rx.await;
            },
            ServerLimits {
                shutdown_grace: Duration::from_secs(1),
                header_read_timeout: Duration::from_secs(2),
                max_connections: 32,
            },
        )
        .await
    });

    for raw in [
        format!(
            "POST /v1/projects HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TEST_TOKEN}\r\n\
             Content-Type: application/json\r\nContent-Length: 200\r\n\r\n{{\"id\":\"w"
        ),
        format!(
            "POST /v1/projects HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TEST_TOKEN}\r\n\
             Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{{\"id"
        ),
    ] {
        let resp = tokio::time::timeout(Duration::from_secs(2), send_raw(addr, raw))
            .await
            .unwrap();
        assert_eq!(resp.status, 408, "{}", resp.body);
        let err: ErrorResponse = resp.json();
        assert_eq!(err.code, ErrorCode::BadRequest);
        assert!(err.message.contains("timed out"), "{}", err.message);
    }

    assert_eq!(send(addr, "GET", "/healthz", &[], "").await.status, 200);
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn saturated_connection_cap_recovers_after_header_timeout() {
    use cadet_server::serve::{ServerLimits, serve_with_limits};
    use std::time::Duration;

    let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::open_in_memory(60).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(AppState::new(storage, TEST_TOKEN.into(), 2 * 1024 * 1024));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        serve_with_limits(
            listener,
            router,
            async move {
                let _ = shutdown_rx.await;
            },
            ServerLimits {
                shutdown_grace: Duration::from_secs(1),
                header_read_timeout: Duration::from_millis(200),
                max_connections: 8,
            },
        )
        .await
    });

    assert_eq!(send(addr, "GET", "/healthz", &[], "").await.status, 200);

    let stalled: Vec<std::net::TcpStream> = tokio::task::spawn_blocking(move || {
        (0..16)
            .map(|_| {
                let mut stream = std::net::TcpStream::connect(addr).unwrap();
                stream.write_all(b"GET /healthz HTTP/1.1\r\n").unwrap();
                stream
            })
            .collect()
    })
    .await
    .unwrap();

    let health = tokio::time::timeout(
        Duration::from_secs(3),
        send(addr, "GET", "/healthz", &[], ""),
    )
    .await
    .unwrap();
    assert_eq!(health.status, 200, "{}", health.body);

    let auth = [("Authorization", format!("Bearer {TEST_TOKEN}"))];
    let auth_ref: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let create_body = serde_json::to_string(&CreateProjectRequest {
        id: "work".into(),
        config_toml: project_config("work", false),
        force: false,
    })
    .unwrap();
    let created = tokio::time::timeout(
        Duration::from_secs(3),
        send(addr, "POST", "/v1/projects", &auth_ref, &create_body),
    )
    .await
    .unwrap();
    assert_eq!(created.status, 201, "{}", created.body);

    drop(stalled);
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn keep_alive_connection_serves_multiple_requests() {
    use cadet_server::serve::{ServerLimits, serve_with_limits};
    use std::time::Duration;

    let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::open_in_memory(60).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(AppState::new(storage, TEST_TOKEN.into(), 2 * 1024 * 1024));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        serve_with_limits(
            listener,
            router,
            async move {
                let _ = shutdown_rx.await;
            },
            ServerLimits::default(),
        )
        .await
    });

    let responses = tokio::task::spawn_blocking(move || {
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(
            stream,
            "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: keep-alive\r\n\r\n\
             GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        raw
    })
    .await
    .unwrap();

    assert_eq!(
        responses.matches("HTTP/1.1 200 OK").count(),
        2,
        "{responses}"
    );
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn configured_and_standalone_servers_report_storage_and_version_without_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("server-home");
    let notes_dir = root.join("secret-notes-folder");
    let tracker_db = root.join("secret-tracker-dir").join("tracker.db");
    std::fs::create_dir_all(&notes_dir).unwrap();
    std::fs::create_dir_all(tracker_db.parent().unwrap()).unwrap();
    std::fs::write(
        notes_dir.join("project.toml"),
        project_config("notes", false).replace("prefix = \"WRK\"", "prefix = \"NOTE\""),
    )
    .unwrap();
    let tracker_toml = tracker_db.with_extension("toml");
    cadet_backend_local_db::LocalDbBackend::initialize(&cadet_backend_local_db::Place::new(
        tracker_db.clone(),
        tracker_toml.clone(),
    ))
    .unwrap();
    std::fs::write(
        &tracker_toml,
        project_config("tracker", false).replace("prefix = \"WRK\"", "prefix = \"TRK\""),
    )
    .unwrap();

    let mut reg = cadet_registry::Registry::load_from(home.clone()).unwrap();
    reg.upsert_project(cadet_registry::Project {
        id: "notes".into(),
        path: Some(notes_dir.clone()),
        place: None,
        backend: cadet_registry::BackendKind::Markdown,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    });
    reg.upsert_project(cadet_registry::Project {
        id: "tracker".into(),
        path: Some(tracker_db.clone()),
        place: None,
        backend: cadet_registry::BackendKind::LocalDb,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    });
    reg.save().unwrap();

    let projects_dir = root.join("secret-created-projects");
    std::fs::create_dir_all(&projects_dir).unwrap();
    let exclude = vec!["private-*".to_string()];
    let configured_addr = spawn_server(
        Arc::new(
            ConfiguredStorage::open_with_options(
                home.clone(),
                cadet_registry::ProjectFilter::parse(None, Some(&exclude)).unwrap(),
                Some(cadet_server::config::ProjectCreation {
                    root: projects_dir.clone(),
                }),
            )
            .unwrap(),
        ),
        2 * 1024 * 1024,
    )
    .await;
    let auth = format!("Bearer {TEST_TOKEN}");
    let auth_ref = [("Authorization", auth.as_str())];

    let health = send(configured_addr, "GET", "/healthz", &[], "").await;
    assert_eq!(health.status, 200);
    let health_body: HealthResponse = health.json();
    assert_eq!(health_body.version, env!("CADET_VERSION"));

    let unauth = send(configured_addr, "GET", "/v1/projects", &[], "").await;
    assert_eq!(unauth.status, 401);
    assert_eq!(unauth.header(VERSION_HEADER), None);

    let list_resp = send(configured_addr, "GET", "/v1/projects", &auth_ref, "").await;
    assert_eq!(list_resp.status, 200);
    assert_eq!(
        list_resp.header(VERSION_HEADER),
        Some(health_body.version.as_str())
    );
    let summaries: Vec<ProjectSummaryDto> = list_resp.json();
    let by_id: BTreeMap<String, Option<StorageKind>> = summaries
        .iter()
        .map(|p| (p.id.clone(), p.storage))
        .collect();
    assert_eq!(by_id.get("notes"), Some(&Some(StorageKind::Markdown)));
    assert_eq!(by_id.get("tracker"), Some(&Some(StorageKind::Sqlite)));

    let notes_cfg_resp = send(
        configured_addr,
        "GET",
        "/v1/projects/notes/config",
        &auth_ref,
        "",
    )
    .await;
    assert_eq!(notes_cfg_resp.status, 200);
    assert_eq!(
        notes_cfg_resp.header(VERSION_HEADER),
        Some(health_body.version.as_str())
    );
    let notes_cfg: ProjectConfigResponse = notes_cfg_resp.json();
    assert_eq!(notes_cfg.storage, Some(StorageKind::Markdown));

    let etag = notes_cfg_resp.header("etag").unwrap().to_string();
    let cond_headers = [
        ("Authorization", auth.as_str()),
        ("If-None-Match", etag.as_str()),
    ];
    let not_mod = send(
        configured_addr,
        "GET",
        "/v1/projects/notes/config",
        &cond_headers,
        "",
    )
    .await;
    assert_eq!(not_mod.status, 304);
    assert_eq!(
        not_mod.header(VERSION_HEADER),
        Some(health_body.version.as_str())
    );

    let tracker_cfg_resp = send(
        configured_addr,
        "GET",
        "/v1/projects/tracker/config",
        &auth_ref,
        "",
    )
    .await;
    assert_eq!(tracker_cfg_resp.status, 200);
    assert_eq!(
        tracker_cfg_resp.json::<ProjectConfigResponse>().storage,
        Some(StorageKind::Sqlite)
    );

    let created_configured_body = serde_json::to_string(&CreateProjectRequest {
        id: "created-md".into(),
        config_toml: project_config("created-md", false)
            .replace("prefix = \"WRK\"", "prefix = \"CRMD\""),
        force: false,
    })
    .unwrap();
    let created_configured = send(
        configured_addr,
        "POST",
        "/v1/projects",
        &auth_ref,
        &created_configured_body,
    )
    .await;
    assert_eq!(
        created_configured.status, 201,
        "{}",
        created_configured.body
    );
    assert_eq!(
        created_configured.header(VERSION_HEADER),
        Some(health_body.version.as_str())
    );
    let created_summary: ProjectSummaryDto = created_configured.json();
    assert_eq!(created_summary.id, "created-md");
    assert_eq!(created_summary.storage, Some(StorageKind::Markdown));
    assert_eq!(created_summary.not_shared_reason, None);

    let unshared_refused_body = serde_json::to_string(&CreateProjectRequest {
        id: "private-forced".into(),
        config_toml: project_config("private-forced", false)
            .replace("prefix = \"WRK\"", "prefix = \"PRIV\""),
        force: false,
    })
    .unwrap();
    let unshared_refused = send(
        configured_addr,
        "POST",
        "/v1/projects",
        &auth_ref,
        &unshared_refused_body,
    )
    .await;
    assert_eq!(unshared_refused.status, 409, "{}", unshared_refused.body);
    assert_eq!(
        unshared_refused.header(VERSION_HEADER),
        Some(health_body.version.as_str())
    );

    let unshared_forced_body = serde_json::to_string(&CreateProjectRequest {
        id: "private-forced".into(),
        config_toml: project_config("private-forced", false)
            .replace("prefix = \"WRK\"", "prefix = \"PRIV\""),
        force: true,
    })
    .unwrap();
    let unshared_forced = send(
        configured_addr,
        "POST",
        "/v1/projects",
        &auth_ref,
        &unshared_forced_body,
    )
    .await;
    assert_eq!(unshared_forced.status, 201, "{}", unshared_forced.body);
    assert_eq!(
        unshared_forced.header(VERSION_HEADER),
        Some(health_body.version.as_str())
    );
    let unshared_summary: ProjectSummaryDto = unshared_forced.json();
    assert_eq!(unshared_summary.id, "private-forced");
    assert_eq!(unshared_summary.storage, Some(StorageKind::Markdown));
    assert!(
        unshared_summary.not_shared_reason.is_some(),
        "{unshared_summary:?}"
    );

    let list_after_create = send(configured_addr, "GET", "/v1/projects", &auth_ref, "").await;
    assert_eq!(list_after_create.status, 200);
    let after_by_id: BTreeMap<String, Option<StorageKind>> = list_after_create
        .json::<Vec<ProjectSummaryDto>>()
        .into_iter()
        .map(|p| (p.id, p.storage))
        .collect();
    assert_eq!(
        after_by_id.get("created-md"),
        Some(&Some(StorageKind::Markdown))
    );
    assert_eq!(after_by_id.get("private-forced"), None);

    for secret_path in [
        home.to_string_lossy(),
        notes_dir.to_string_lossy(),
        tracker_db.to_string_lossy(),
        projects_dir.to_string_lossy(),
    ] {
        for resp in [
            &list_resp,
            &notes_cfg_resp,
            &tracker_cfg_resp,
            &created_configured,
            &unshared_refused,
            &unshared_forced,
            &list_after_create,
        ] {
            assert!(!resp.body.contains(secret_path.as_ref()), "{}", resp.body);
            for (k, v) in &resp.headers {
                assert!(
                    !v.contains(secret_path.as_ref()),
                    "header {k} leaked path: {v}"
                );
            }
        }
    }

    let standalone_addr = spawn_server(
        Arc::new(SqliteStorage::open_in_memory(60).unwrap()),
        2 * 1024 * 1024,
    )
    .await;
    let create_body = serde_json::to_string(&CreateProjectRequest {
        id: "solo".into(),
        config_toml: project_config("solo", false),
        force: false,
    })
    .unwrap();
    let created_resp = send(
        standalone_addr,
        "POST",
        "/v1/projects",
        &auth_ref,
        &create_body,
    )
    .await;
    assert_eq!(created_resp.status, 201);
    assert_eq!(
        created_resp.header(VERSION_HEADER),
        Some(env!("CADET_VERSION"))
    );
    assert_eq!(
        created_resp.json::<ProjectSummaryDto>().storage,
        Some(StorageKind::Sqlite)
    );

    let solo_list = send(standalone_addr, "GET", "/v1/projects", &auth_ref, "").await;
    assert_eq!(solo_list.status, 200);
    assert_eq!(
        solo_list.header(VERSION_HEADER),
        Some(env!("CADET_VERSION"))
    );
    assert_eq!(
        solo_list.json::<Vec<ProjectSummaryDto>>()[0].storage,
        Some(StorageKind::Sqlite)
    );
    let solo_cfg = send(
        standalone_addr,
        "GET",
        "/v1/projects/solo/config",
        &auth_ref,
        "",
    )
    .await;
    assert_eq!(solo_cfg.status, 200);
    assert_eq!(
        solo_cfg.json::<ProjectConfigResponse>().storage,
        Some(StorageKind::Sqlite)
    );
}

#[tokio::test]
async fn identity_endpoint_and_legacy_client_outbox_gate_on_configured_server() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let proj_dir = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::write(proj_dir.join("project.toml"), project_config("work", false)).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[projects.work]\nbackend = \"markdown\"\npath = \"{}\"\n",
            proj_dir.display()
        ),
    )
    .unwrap();

    let policy = IdentitiesPolicy {
        retired: vec![],
        identities: vec![
            IdentityRule {
                id: "alice".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["TOK_ALICE".into()],
            },
            IdentityRule {
                id: "sync-bot".into(),
                kind: ActorKind::Automated,
                token_envs: vec!["TOK_BOT".into()],
            },
        ],
    };
    let auth = AuthRegistry::from_policy(Some(TEST_TOKEN), &policy, |k| match k {
        "TOK_ALICE" => Some("alice-token-secret".into()),
        "TOK_BOT" => Some("bot-token-secret".into()),
        _ => None,
    })
    .unwrap();

    let storage: Arc<dyn Storage> = Arc::new(ConfiguredStorage::open(home, None).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(AppState::with_auth(storage, auth, 2 * 1024 * 1024));
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let unauth = send(addr, "GET", "/v1/identity", &[], "").await;
    assert_eq!(unauth.status, 401);

    let shared_id = send(
        addr,
        "GET",
        "/v1/identity",
        &[("Authorization", &format!("Bearer {TEST_TOKEN}"))],
        "",
    )
    .await;
    assert_eq!(shared_id.status, 200);
    assert_eq!(shared_id.header("vary"), Some("Authorization"));
    assert_eq!(shared_id.header("cache-control"), Some("no-store"));
    assert_eq!(
        shared_id.json::<IdentityResponse>(),
        IdentityResponse {
            id: None,
            kind: ActorKindDto::Shared,
        }
    );

    let alice_auth = [("Authorization", "Bearer alice-token-secret")];
    let alice_id = send(addr, "GET", "/v1/identity", &alice_auth, "").await;
    assert_eq!(alice_id.status, 200);
    assert_eq!(alice_id.header("vary"), Some("Authorization"));
    assert_eq!(alice_id.header("cache-control"), Some("no-store"));
    assert_eq!(
        alice_id.json::<IdentityResponse>(),
        IdentityResponse {
            id: Some("alice".into()),
            kind: ActorKindDto::Individual,
        }
    );

    let bot_auth = [("Authorization", "Bearer bot-token-secret")];
    let bot_id = send(addr, "GET", "/v1/identity", &bot_auth, "").await;
    assert_eq!(bot_id.status, 200);
    assert_eq!(bot_id.header("vary"), Some("Authorization"));
    assert_eq!(bot_id.header("cache-control"), Some("no-store"));
    assert_eq!(
        bot_id.json::<IdentityResponse>(),
        IdentityResponse {
            id: Some("sync-bot".into()),
            kind: ActorKindDto::Automated,
        }
    );

    let legacy_shared_cfg = send(
        addr,
        "GET",
        "/v1/projects/work/config",
        &[("Authorization", &format!("Bearer {TEST_TOKEN}"))],
        "",
    )
    .await;
    assert_eq!(legacy_shared_cfg.status, 200);
    let legacy_etag = legacy_shared_cfg.header("etag").unwrap().to_string();
    assert_eq!(legacy_shared_cfg.header("vary"), Some("Authorization"));
    let parsed_shared: ProjectConfigResponse = legacy_shared_cfg.json();
    assert!(parsed_shared.checks_operations);

    let legacy_alice_cfg = send(
        addr,
        "GET",
        "/v1/projects/work/config",
        &[
            ("Authorization", "Bearer alice-token-secret"),
            ("If-None-Match", &legacy_etag),
        ],
        "",
    )
    .await;
    assert_eq!(legacy_alice_cfg.status, 200);
    let legacy_alice_etag = legacy_alice_cfg.header("etag").unwrap().to_string();
    assert_ne!(legacy_alice_etag, legacy_etag);
    let parsed_legacy_alice: ProjectConfigResponse = legacy_alice_cfg.json();
    assert!(!parsed_legacy_alice.checks_operations);

    let bound_alice_cfg = send(
        addr,
        "GET",
        "/v1/projects/work/config?identity_bound=true",
        &alice_auth,
        "",
    )
    .await;
    assert_eq!(bound_alice_cfg.status, 200);
    let alice_etag = bound_alice_cfg.header("etag").unwrap().to_string();
    let parsed_bound_alice: ProjectConfigResponse = bound_alice_cfg.json();
    assert!(parsed_bound_alice.checks_operations);

    let not_modified = send(
        addr,
        "GET",
        "/v1/projects/work/config?identity_bound=true",
        &[
            ("Authorization", "Bearer alice-token-secret"),
            ("If-None-Match", &alice_etag),
        ],
        "",
    )
    .await;
    assert_eq!(not_modified.status, 304);

    let bound_bot_cfg = send(
        addr,
        "GET",
        "/v1/projects/work/config?identity_bound=true",
        &bot_auth,
        "",
    )
    .await;
    assert_eq!(bound_bot_cfg.status, 200);
    let parsed_bot: ProjectConfigResponse = bound_bot_cfg.json();
    assert!(parsed_bot.checks_operations);
    assert!(!parsed_bot.supports_remote_undo);
    assert!(parsed_bound_alice.supports_remote_undo);
    assert!(!parsed_shared.supports_remote_undo);
    assert_ne!(bound_bot_cfg.header("etag"), Some(alice_etag.as_str()));

    let shared_bearer = format!("Bearer {TEST_TOKEN}");
    for auth_header in ["Bearer bot-token-secret", shared_bearer.as_str()] {
        let cross_token_cfg = send(
            addr,
            "GET",
            "/v1/projects/work/config?identity_bound=true",
            &[
                ("Authorization", auth_header),
                ("If-None-Match", &alice_etag),
            ],
            "",
        )
        .await;
        assert_eq!(cross_token_cfg.status, 200, "{}", cross_token_cfg.body);
        assert_eq!(cross_token_cfg.header("vary"), Some("Authorization"));
        let parsed: ProjectConfigResponse = cross_token_cfg.json();
        assert!(!parsed.supports_remote_undo);
    }
}

#[tokio::test]
async fn remote_undo_endpoints_enforce_identity_storage_headers_and_conflict_guards() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work_dir = dir.path().join("work");
    let localdb_dir = dir.path().join("localdb");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();
    std::fs::create_dir_all(&localdb_dir).unwrap();
    std::fs::write(work_dir.join("project.toml"), project_config("work", false)).unwrap();
    let localdb_cfg =
        project_config("localdb", false).replace("prefix = \"WRK\"", "prefix = \"LDB\"");
    std::fs::write(localdb_dir.join("localdb.toml"), &localdb_cfg).unwrap();
    let localdb_path = localdb_dir.join("localdb.db");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[projects.work]\nbackend = \"markdown\"\npath = \"{}\"\n\n\
             [projects.localdb]\nbackend = \"local-db\"\npath = \"{}\"\n",
            work_dir.display(),
            localdb_path.display()
        ),
    )
    .unwrap();
    {
        let reg = cadet_registry::Registry::load_existing(home.clone()).unwrap();
        let proj = reg.find("localdb").unwrap();
        cadet_backend_local_db::LocalDbBackend::initialize(&proj.place().unwrap()).unwrap();
    }

    let policy = IdentitiesPolicy {
        retired: vec![],
        identities: vec![
            IdentityRule {
                id: "alice".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["TOK_ALICE_LAPTOP".into(), "TOK_ALICE_DESKTOP".into()],
            },
            IdentityRule {
                id: "bob".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["TOK_BOB".into()],
            },
            IdentityRule {
                id: "sync-bot".into(),
                kind: ActorKind::Automated,
                token_envs: vec!["TOK_BOT".into()],
            },
        ],
    };
    let auth = AuthRegistry::from_policy(Some(TEST_TOKEN), &policy, |k| match k {
        "TOK_ALICE_LAPTOP" => Some("alice-laptop-secret".into()),
        "TOK_ALICE_DESKTOP" => Some("alice-desktop-secret".into()),
        "TOK_BOB" => Some("bob-secret".into()),
        "TOK_BOT" => Some("bot-secret".into()),
        _ => None,
    })
    .unwrap();

    let storage: Arc<dyn Storage> = Arc::new(ConfiguredStorage::open(home.clone(), None).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(AppState::with_auth(storage, auth, 2 * 1024 * 1024));
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let alice_laptop = [("Authorization", "Bearer alice-laptop-secret")];
    let alice_desktop = [("Authorization", "Bearer alice-desktop-secret")];
    let bob = [("Authorization", "Bearer bob-secret")];
    let bot = [("Authorization", "Bearer bot-secret")];
    let shared_hdr = format!("Bearer {TEST_TOKEN}");
    let shared = [("Authorization", shared_hdr.as_str())];

    let md_alice_cfg = send(
        addr,
        "GET",
        "/v1/projects/work/config?identity_bound=true",
        &alice_laptop,
        "",
    )
    .await;
    assert_eq!(md_alice_cfg.status, 200);
    assert!(
        md_alice_cfg
            .json::<ProjectConfigResponse>()
            .supports_remote_undo
    );

    let ldb_alice_cfg = send(
        addr,
        "GET",
        "/v1/projects/localdb/config?identity_bound=true",
        &alice_laptop,
        "",
    )
    .await;
    assert_eq!(ldb_alice_cfg.status, 200);
    assert!(
        !ldb_alice_cfg
            .json::<ProjectConfigResponse>()
            .supports_remote_undo
    );

    for (label, headers) in [
        ("alice", alice_laptop.as_slice()),
        ("bot", bot.as_slice()),
        ("shared", shared.as_slice()),
    ] {
        let resp = send(
            addr,
            "POST",
            "/v1/projects/localdb/undo/preview",
            headers,
            "",
        )
        .await;
        assert_eq!(resp.status, 409, "{label}: {}", resp.body);
        assert_eq!(resp.header("vary"), Some("Authorization"));
        assert_eq!(resp.header("cache-control"), Some("no-store"));
        let err: ErrorResponse = resp.json();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert!(
            err.message.contains("Markdown-backed"),
            "{label}: {}",
            err.message
        );
    }

    let dummy_exec_body = serde_json::to_string(&RemoteUndoExecuteRequest {
        command_id: TaskUid::generate().as_str().to_string(),
        op_id: "0123456789abcdef".into(),
        preview_token: "fedcba9876543210".into(),
    })
    .unwrap();
    let dummy_status_path = format!(
        "/v1/projects/work/undo/status?command_id={}&op_id=0123456789abcdef&preview_token=fedcba9876543210",
        TaskUid::generate().as_str()
    );
    let missing_status_path = format!(
        "/v1/projects/never-existed/undo/status?command_id={}&op_id=0123456789abcdef&preview_token=fedcba9876543210",
        TaskUid::generate().as_str()
    );

    for (label, headers) in [
        ("alice", alice_laptop.as_slice()),
        ("bot", bot.as_slice()),
        ("shared", shared.as_slice()),
    ] {
        for (method, path, body) in [
            ("POST", "/v1/projects/never-existed/undo/preview", ""),
            (
                "POST",
                "/v1/projects/never-existed/undo",
                dummy_exec_body.as_str(),
            ),
            ("GET", missing_status_path.as_str(), ""),
        ] {
            let resp = send(addr, method, path, headers, body).await;
            assert_eq!(resp.status, 404, "{label} {method} {path}: {}", resp.body);
            assert_eq!(resp.header("vary"), Some("Authorization"));
            assert_eq!(resp.header("cache-control"), Some("no-store"));
            assert_eq!(
                resp.json::<ErrorResponse>().code,
                ErrorCode::ProjectNotFound
            );
        }
    }

    for (label, headers, expected_substr) in [
        ("shared", shared.as_slice(), "shared logins"),
        ("bot", bot.as_slice(), "automated"),
    ] {
        for (method, path, body) in [
            ("POST", "/v1/projects/work/undo/preview", ""),
            ("POST", "/v1/projects/work/undo", dummy_exec_body.as_str()),
            ("GET", dummy_status_path.as_str(), ""),
        ] {
            let resp = send(addr, method, path, headers, body).await;
            assert_eq!(resp.status, 409, "{label} {method} {path}: {}", resp.body);
            assert_eq!(resp.header("vary"), Some("Authorization"));
            assert_eq!(resp.header("cache-control"), Some("no-store"));
            assert!(
                resp.json::<ErrorResponse>()
                    .message
                    .contains(expected_substr),
                "{label} {method} {path}: {}",
                resp.body
            );
        }
    }

    let force_body = serde_json::json!({
        "command_id": TaskUid::generate().as_str(),
        "op_id": "abc123",
        "preview_token": "def456",
        "force": true,
    })
    .to_string();
    let force_resp = send(
        addr,
        "POST",
        "/v1/projects/work/undo",
        &alice_laptop,
        &force_body,
    )
    .await;
    assert_eq!(force_resp.status, 400, "{}", force_resp.body);
    assert_eq!(force_resp.header("vary"), Some("Authorization"));
    assert_eq!(force_resp.header("cache-control"), Some("no-store"));

    let bad_status = send(
        addr,
        "GET",
        "/v1/projects/work/undo/status?command_id=bad&op_id=abc&preview_token=def",
        &alice_laptop,
        "",
    )
    .await;
    assert_eq!(bad_status.status, 400, "{}", bad_status.body);
    assert_eq!(bad_status.header("vary"), Some("Authorization"));
    assert_eq!(bad_status.header("cache-control"), Some("no-store"));

    let put_task = |uid: &TaskUid, num: u32, title: &str, expected: Option<String>| {
        serde_json::to_string(&PutTaskRequest {
            task: TaskDto {
                uid: uid.as_str().to_string(),
                key: format!("WRK-{num}"),
                title: title.into(),
                state: "todo".into(),
                created: "2026-01-01T00:00:00Z".into(),
                updated: "2026-01-01T00:00:00Z".into(),
                due: None,
                priority: cadet_remote_protocol::PriorityDto::Normal,
                priority_name: None,
                tags: vec![],
                renumbered_from: None,
                possible_duplicate_of: None,
                depends_on: vec![],
                parent: None,
                has_hidden_sub_tasks: false,
                fields: BTreeMap::new(),
                body: String::new(),
            },
            expected_revision: expected,
            operation: Some(cadet_remote_protocol::WriteOperationDto::Edit),
            normalize_due_spelling: false,
            set: std::collections::BTreeSet::new(),
            transfer_from: None,
            parent_aware: false,
            allow_open_sub_tasks: false,
        })
        .unwrap()
    };

    let u1 = TaskUid::generate();
    let u2 = TaskUid::generate();
    let n1: NextKeyResponse = send(
        addr,
        "POST",
        "/v1/projects/work/next-key",
        &alice_laptop,
        &serde_json::to_string(&NextKeyRequest {
            prefix: "WRK".into(),
        })
        .unwrap(),
    )
    .await
    .json();
    let seed = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u1.as_str()),
        &alice_laptop,
        &put_task(&u1, n1.number, "Initial", None),
    )
    .await;
    assert_eq!(seed.status, 200, "{}", seed.body);
    let rev1 = seed.json::<PutTaskResponse>().revision;

    let cmd_edit = TaskUid::generate();
    let edit_headers = [
        ("Authorization", "Bearer alice-laptop-secret"),
        (COMMAND_HEADER, cmd_edit.as_str()),
    ];
    let edited = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u1.as_str()),
        &edit_headers,
        &put_task(&u1, n1.number, "Alice edit", Some(rev1)),
    )
    .await;
    assert_eq!(edited.status, 200, "{}", edited.body);
    let rev2 = edited.json::<PutTaskResponse>().revision;

    let bob_preview = send(addr, "POST", "/v1/projects/work/undo/preview", &bob, "").await;
    assert_eq!(bob_preview.status, 409, "{}", bob_preview.body);
    assert!(
        bob_preview
            .json::<ErrorResponse>()
            .message
            .contains("nothing to undo"),
        "{}",
        bob_preview.body
    );

    let preview_resp = send(
        addr,
        "POST",
        "/v1/projects/work/undo/preview",
        &alice_desktop,
        "",
    )
    .await;
    assert_eq!(preview_resp.status, 200, "{}", preview_resp.body);
    assert_eq!(preview_resp.header("vary"), Some("Authorization"));
    assert_eq!(preview_resp.header("cache-control"), Some("no-store"));
    let preview: RemoteUndoPreviewResponse = preview_resp.json();
    assert_eq!(preview.actor_id, "alice");
    assert_eq!(preview.command_id, cmd_edit.as_str());
    assert_eq!(preview.keys, vec!["WRK-1"]);

    let status_before = send(
        addr,
        "GET",
        &format!(
            "/v1/projects/work/undo/status?command_id={}&op_id={}&preview_token={}",
            preview.command_id, preview.op_id, preview.preview_token
        ),
        &alice_desktop,
        "",
    )
    .await;
    assert_eq!(status_before.status, 200, "{}", status_before.body);
    assert_eq!(status_before.header("vary"), Some("Authorization"));
    assert_eq!(status_before.header("cache-control"), Some("no-store"));
    assert_eq!(
        status_before.json::<RemoteUndoStatusResponse>(),
        RemoteUndoStatusResponse::NotApplied
    );

    let n2: NextKeyResponse = send(
        addr,
        "POST",
        "/v1/projects/work/next-key",
        &bob,
        &serde_json::to_string(&NextKeyRequest {
            prefix: "WRK".into(),
        })
        .unwrap(),
    )
    .await
    .json();
    let bob_unrelated = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u2.as_str()),
        &bob,
        &put_task(&u2, n2.number, "Bob separate task", None),
    )
    .await;
    assert_eq!(bob_unrelated.status, 200, "{}", bob_unrelated.body);

    let bob_intervening = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u1.as_str()),
        &bob,
        &put_task(&u1, n1.number, "Bob changed it", Some(rev2)),
    )
    .await;
    assert_eq!(bob_intervening.status, 200, "{}", bob_intervening.body);
    let rev3 = bob_intervening.json::<PutTaskResponse>().revision;

    let exec_stale = send(
        addr,
        "POST",
        "/v1/projects/work/undo",
        &alice_desktop,
        &serde_json::to_string(&RemoteUndoExecuteRequest {
            command_id: preview.command_id.clone(),
            op_id: preview.op_id.clone(),
            preview_token: preview.preview_token.clone(),
        })
        .unwrap(),
    )
    .await;
    assert_eq!(exec_stale.status, 409, "{}", exec_stale.body);
    assert_eq!(exec_stale.header("vary"), Some("Authorization"));
    assert_eq!(exec_stale.header("cache-control"), Some("no-store"));
    let still_bob: GetTaskResponse = send(
        addr,
        "GET",
        &format!("/v1/projects/work/tasks/{}", u1.as_str()),
        &alice_desktop,
        "",
    )
    .await
    .json();
    assert_eq!(still_bob.task.title, "Bob changed it");

    let edit_again = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u1.as_str()),
        &alice_laptop,
        &put_task(&u1, 1, "Alice second edit", Some(rev3)),
    )
    .await;
    assert_eq!(edit_again.status, 200, "{}", edit_again.body);

    let preview2: RemoteUndoPreviewResponse = send(
        addr,
        "POST",
        "/v1/projects/work/undo/preview",
        &alice_desktop,
        "",
    )
    .await
    .json();
    let exec_body2 = serde_json::to_string(&RemoteUndoExecuteRequest {
        command_id: preview2.command_id.clone(),
        op_id: preview2.op_id.clone(),
        preview_token: preview2.preview_token.clone(),
    })
    .unwrap();
    let exec_ok = send(
        addr,
        "POST",
        "/v1/projects/work/undo",
        &alice_desktop,
        &exec_body2,
    )
    .await;
    assert_eq!(exec_ok.status, 200, "{}", exec_ok.body);
    assert_eq!(exec_ok.header("vary"), Some("Authorization"));
    assert_eq!(exec_ok.header("cache-control"), Some("no-store"));
    let outcome: RemoteUndoExecuteResponse = exec_ok.json();
    assert_eq!(outcome.actor_id, "alice");
    assert_eq!(outcome.command_id, preview2.command_id);
    assert!(!outcome.undo_commit_id.is_empty());

    let reverted: GetTaskResponse = send(
        addr,
        "GET",
        &format!("/v1/projects/work/tasks/{}", u1.as_str()),
        &alice_desktop,
        "",
    )
    .await
    .json();
    assert_eq!(reverted.task.title, "Bob changed it");

    let status_after = send(
        addr,
        "GET",
        &format!(
            "/v1/projects/work/undo/status?command_id={}&op_id={}&preview_token={}",
            preview2.command_id, preview2.op_id, preview2.preview_token
        ),
        &alice_desktop,
        "",
    )
    .await;
    assert_eq!(status_after.status, 200, "{}", status_after.body);
    assert_eq!(
        status_after.json::<RemoteUndoStatusResponse>(),
        RemoteUndoStatusResponse::Applied {
            undo_commit_id: outcome.undo_commit_id.clone(),
        }
    );

    let repeat_exec = send(
        addr,
        "POST",
        "/v1/projects/work/undo",
        &alice_desktop,
        &exec_body2,
    )
    .await;
    assert_eq!(repeat_exec.status, 409, "{}", repeat_exec.body);
    assert!(
        repeat_exec
            .json::<ErrorResponse>()
            .message
            .contains("already undone"),
        "{}",
        repeat_exec.body
    );

    let del_resp = send(
        addr,
        "DELETE",
        &format!(
            "/v1/projects/work/tasks/{}?expected_revision={}",
            u1.as_str(),
            reverted.revision
        ),
        &alice_laptop,
        "",
    )
    .await;
    assert_eq!(del_resp.status, 204, "{}", del_resp.body);

    let u3 = TaskUid::generate();
    let n3: NextKeyResponse = send(
        addr,
        "POST",
        "/v1/projects/work/next-key",
        &shared,
        &serde_json::to_string(&NextKeyRequest {
            prefix: "WRK".into(),
        })
        .unwrap(),
    )
    .await
    .json();
    let shared_put = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u3.as_str()),
        &shared,
        &put_task(&u3, n3.number, "Shared write", None),
    )
    .await;
    assert_eq!(shared_put.status, 200, "{}", shared_put.body);
    let shared_rev = shared_put.json::<PutTaskResponse>().revision;
    let bot_put = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u3.as_str()),
        &bot,
        &put_task(&u3, n3.number, "Bot write", Some(shared_rev)),
    )
    .await;
    assert_eq!(bot_put.status, 200, "{}", bot_put.body);
    let alice_still_sees_own_delete: RemoteUndoPreviewResponse = send(
        addr,
        "POST",
        "/v1/projects/work/undo/preview",
        &alice_desktop,
        "",
    )
    .await
    .json();
    assert_eq!(alice_still_sees_own_delete.keys, vec!["WRK-1"]);

    let rotated_policy = IdentitiesPolicy {
        retired: vec![],
        identities: vec![IdentityRule {
            id: "alice".into(),
            kind: ActorKind::Individual,
            token_envs: vec!["TOK_ALICE_ROTATED".into()],
        }],
    };
    let rotated_auth = AuthRegistry::from_policy(None, &rotated_policy, |k| match k {
        "TOK_ALICE_ROTATED" => Some("alice-rotated-secret".into()),
        _ => None,
    })
    .unwrap();
    let rotated_storage: Arc<dyn Storage> = Arc::new(ConfiguredStorage::open(home, None).unwrap());
    let rotated_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rotated_addr = rotated_listener.local_addr().unwrap();
    let rotated_router = build_router(AppState::with_auth(
        rotated_storage,
        rotated_auth,
        2 * 1024 * 1024,
    ));
    tokio::spawn(async move {
        axum::serve(rotated_listener, rotated_router).await.unwrap();
    });

    let revoked = send(
        rotated_addr,
        "POST",
        "/v1/projects/work/undo/preview",
        &alice_laptop,
        "",
    )
    .await;
    assert_eq!(revoked.status, 401);
    assert_eq!(revoked.header("vary"), Some("Authorization"));
    assert_eq!(revoked.header("cache-control"), Some("no-store"));

    let alice_rotated = [("Authorization", "Bearer alice-rotated-secret")];
    let del_preview: RemoteUndoPreviewResponse = send(
        rotated_addr,
        "POST",
        "/v1/projects/work/undo/preview",
        &alice_rotated,
        "",
    )
    .await
    .json();
    assert_eq!(del_preview.actor_id, "alice");
    assert_eq!(del_preview.keys, vec!["WRK-1"]);

    let restore_resp = send(
        rotated_addr,
        "POST",
        "/v1/projects/work/undo",
        &alice_rotated,
        &serde_json::to_string(&RemoteUndoExecuteRequest {
            command_id: del_preview.command_id.clone(),
            op_id: del_preview.op_id.clone(),
            preview_token: del_preview.preview_token.clone(),
        })
        .unwrap(),
    )
    .await;
    assert_eq!(restore_resp.status, 200, "{}", restore_resp.body);
    let restored: GetTaskResponse = send(
        rotated_addr,
        "GET",
        &format!("/v1/projects/work/tasks/{}", u1.as_str()),
        &alice_rotated,
        "",
    )
    .await
    .json();
    assert_eq!(restored.task.title, "Bob changed it");

    let bob_still_there: GetTaskResponse = send(
        rotated_addr,
        "GET",
        &format!("/v1/projects/work/tasks/{}", u2.as_str()),
        &alice_rotated,
        "",
    )
    .await
    .json();
    assert_eq!(bob_still_there.task.title, "Bob separate task");
    let bot_still_there: GetTaskResponse = send(
        rotated_addr,
        "GET",
        &format!("/v1/projects/work/tasks/{}", u3.as_str()),
        &alice_rotated,
        "",
    )
    .await
    .json();
    assert_eq!(bot_still_there.task.title, "Bot write");

    let sqlite_storage: Arc<dyn Storage> = Arc::new(SqliteStorage::open_in_memory(60).unwrap());
    let sqlite_addr = spawn_server(sqlite_storage, 2 * 1024 * 1024).await;
    let create_sql = send(
        sqlite_addr,
        "POST",
        "/v1/projects",
        &shared,
        &serde_json::to_string(&CreateProjectRequest {
            id: "sqlproj".into(),
            config_toml: project_config("sqlproj", false),
            force: false,
        })
        .unwrap(),
    )
    .await;
    assert_eq!(create_sql.status, 201, "{}", create_sql.body);
    let sql_preview = send(
        sqlite_addr,
        "POST",
        "/v1/projects/sqlproj/undo/preview",
        &shared,
        "",
    )
    .await;
    assert_eq!(sql_preview.status, 409, "{}", sql_preview.body);
    assert!(
        sql_preview
            .json::<ErrorResponse>()
            .message
            .contains("Markdown-backed"),
        "{}",
        sql_preview.body
    );
    let sql_missing = send(
        sqlite_addr,
        "POST",
        "/v1/projects/missing/undo/preview",
        &shared,
        "",
    )
    .await;
    assert_eq!(sql_missing.status, 404, "{}", sql_missing.body);
    assert_eq!(
        sql_missing.json::<ErrorResponse>().code,
        ErrorCode::ProjectNotFound
    );
}

#[tokio::test]
async fn remote_undo_http_preview_and_confirm_respect_markdown_task_filters() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();
    let base_cfg = project_config("work", false);
    std::fs::write(work_dir.join("project.toml"), &base_cfg).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[projects.work]\nbackend = \"markdown\"\npath = \"{}\"\n",
            work_dir.display()
        ),
    )
    .unwrap();

    let policy = IdentitiesPolicy {
        retired: vec![],
        identities: vec![IdentityRule {
            id: "alice".into(),
            kind: ActorKind::Individual,
            token_envs: vec!["TOK_ALICE".into()],
        }],
    };
    let auth = AuthRegistry::from_policy(None, &policy, |k| match k {
        "TOK_ALICE" => Some("alice-filter-secret".into()),
        _ => None,
    })
    .unwrap();

    let storage: Arc<dyn Storage> = Arc::new(ConfiguredStorage::open(home, None).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(AppState::with_auth(storage, auth, 2 * 1024 * 1024));
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let alice = [("Authorization", "Bearer alice-filter-secret")];
    let put_body = |uid: &TaskUid, num: u32, title: &str, state: &str, expected: Option<String>| {
        serde_json::to_string(&PutTaskRequest {
            task: TaskDto {
                uid: uid.as_str().to_string(),
                key: format!("WRK-{num}"),
                title: title.into(),
                state: state.into(),
                created: "2026-01-01T00:00:00Z".into(),
                updated: "2026-01-01T00:00:00Z".into(),
                due: None,
                priority: cadet_remote_protocol::PriorityDto::Normal,
                priority_name: None,
                tags: vec![],
                renumbered_from: None,
                possible_duplicate_of: None,
                depends_on: vec![],
                parent: None,
                has_hidden_sub_tasks: false,
                fields: BTreeMap::new(),
                body: String::new(),
            },
            expected_revision: expected,
            operation: Some(cadet_remote_protocol::WriteOperationDto::Edit),
            normalize_due_spelling: false,
            set: std::collections::BTreeSet::from(["state".to_string()]),
            transfer_from: None,
            parent_aware: false,
            allow_open_sub_tasks: false,
        })
        .unwrap()
    };

    let u_vis = TaskUid::generate();
    let u_hid = TaskUid::generate();
    let n_vis: NextKeyResponse = send(
        addr,
        "POST",
        "/v1/projects/work/next-key",
        &alice,
        &serde_json::to_string(&NextKeyRequest {
            prefix: "WRK".into(),
        })
        .unwrap(),
    )
    .await
    .json();
    let rev_vis = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u_vis.as_str()),
        &alice,
        &put_body(&u_vis, n_vis.number, "visible", "todo", None),
    )
    .await
    .json::<PutTaskResponse>()
    .revision;

    let n_hid: NextKeyResponse = send(
        addr,
        "POST",
        "/v1/projects/work/next-key",
        &alice,
        &serde_json::to_string(&NextKeyRequest {
            prefix: "WRK".into(),
        })
        .unwrap(),
    )
    .await
    .json();
    let rev_hid = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u_hid.as_str()),
        &alice,
        &put_body(&u_hid, n_hid.number, "hidden", "todo", None),
    )
    .await
    .json::<PutTaskResponse>()
    .revision;

    let cmd = TaskUid::generate();
    let alice_cmd = [
        ("Authorization", "Bearer alice-filter-secret"),
        ("X-Cadet-Command", cmd.as_str()),
    ];
    let edit_vis = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u_vis.as_str()),
        &alice_cmd,
        &put_body(&u_vis, n_vis.number, "visible", "doing", Some(rev_vis)),
    )
    .await;
    assert_eq!(edit_vis.status, 200, "{}", edit_vis.body);
    let edit_hid = send(
        addr,
        "PUT",
        &format!("/v1/projects/work/tasks/{}", u_hid.as_str()),
        &alice_cmd,
        &put_body(&u_hid, n_hid.number, "hidden", "doing", Some(rev_hid)),
    )
    .await;
    assert_eq!(edit_hid.status, 200, "{}", edit_hid.body);

    let preview_resp = send(addr, "POST", "/v1/projects/work/undo/preview", &alice, "").await;
    assert_eq!(preview_resp.status, 200, "{}", preview_resp.body);
    let preview: RemoteUndoPreviewResponse = preview_resp.json();
    assert_eq!(preview.command_id, cmd.as_str());

    let hidden_path = work_dir.join("hidden.md");
    let hidden_bytes = std::fs::read(&hidden_path).unwrap();
    let hidden_mtime = std::fs::metadata(&hidden_path).unwrap().modified().unwrap();
    let exec_body = serde_json::to_string(&RemoteUndoExecuteRequest {
        command_id: preview.command_id.clone(),
        op_id: preview.op_id.clone(),
        preview_token: preview.preview_token.clone(),
    })
    .unwrap();

    for filter_line in ["exclude = [\"hidden.md\"]", "include = [\"visible.md\"]"] {
        std::fs::write(
            work_dir.join("project.toml"),
            base_cfg.replace("[tasks]\n", &format!("[tasks]\n{filter_line}\n")),
        )
        .unwrap();

        let p_err = send(addr, "POST", "/v1/projects/work/undo/preview", &alice, "").await;
        assert_eq!(p_err.status, 409, "{filter_line}: {}", p_err.body);
        assert_eq!(p_err.header("vary"), Some("Authorization"));
        assert_eq!(p_err.header("cache-control"), Some("no-store"));
        let p_msg = p_err.json::<ErrorResponse>().message;
        assert!(
            p_msg.contains("excluded by the project's task filters"),
            "{p_msg}"
        );
        assert!(!p_msg.contains("hidden.md"), "{p_msg}");

        let e_err = send(addr, "POST", "/v1/projects/work/undo", &alice, &exec_body).await;
        assert_eq!(e_err.status, 409, "{filter_line}: {}", e_err.body);
        assert_eq!(e_err.header("vary"), Some("Authorization"));
        assert_eq!(e_err.header("cache-control"), Some("no-store"));
        let e_msg = e_err.json::<ErrorResponse>().message;
        assert!(
            e_msg.contains("excluded by the project's task filters"),
            "{e_msg}"
        );
        assert!(!e_msg.contains("hidden.md"), "{e_msg}");
        assert_eq!(std::fs::read(&hidden_path).unwrap(), hidden_bytes);
        assert_eq!(
            std::fs::metadata(&hidden_path).unwrap().modified().unwrap(),
            hidden_mtime
        );
    }

    std::fs::write(work_dir.join("project.toml"), &base_cfg).unwrap();
    let exec_ok = send(addr, "POST", "/v1/projects/work/undo", &alice, &exec_body).await;
    assert_eq!(exec_ok.status, 200, "{}", exec_ok.body);
    let vis_after: GetTaskResponse = send(
        addr,
        "GET",
        &format!("/v1/projects/work/tasks/{}", u_vis.as_str()),
        &alice,
        "",
    )
    .await
    .json();
    let hid_after: GetTaskResponse = send(
        addr,
        "GET",
        &format!("/v1/projects/work/tasks/{}", u_hid.as_str()),
        &alice,
        "",
    )
    .await
    .json();
    assert_eq!(vis_after.task.state, "todo");
    assert_eq!(hid_after.task.state, "todo");
}
