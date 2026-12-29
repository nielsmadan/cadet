use cadet_backend_remote::{
    ListedProject, RemoteBackend, RemoteServer, RemoteUndoPreview, RemoteUndoStatus, ServerListing,
    StorageKind,
};
use cadet_core::conformance;
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, FieldValue, Priority, ProjectConfig, PutOptions,
    Task, TaskKey, TaskUid,
};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::sqlite::SqliteStorage;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::sync::Arc;
use std::sync::mpsc;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const TEST_TOKEN: &str = "remote-test-secret-token";

struct LiveServer {
    base_url: String,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LiveServer {
    fn start() -> Self {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let storage = Arc::new(SqliteStorage::open_in_memory(2_592_000).unwrap());
                let state = AppState::new(storage, TEST_TOKEN.into(), 2 * 1024 * 1024);
                let router = build_router(state);
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                ready_tx.send(addr).unwrap();
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
        });
        let addr = ready_rx.recv().unwrap();
        Self {
            base_url: format!("http://{addr}"),
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
        }
    }

    fn backend(&self, project_id: &str) -> RemoteBackend {
        self.backend_with_token(project_id, TEST_TOKEN)
    }

    fn backend_with_token(&self, project_id: &str, token: &str) -> RemoteBackend {
        RemoteBackend::new(&self.base_url, project_id, token).unwrap()
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn project_toml(id: &str, prefix: &str, extra_fields: &str) -> String {
    format!(
        r#"[project]
id = "{id}"
name = "Test {id}"
prefix = "{prefix}"

[workflow]
states = ["todo", "todo-moved", "doing", "done"]
initial = "todo"
terminal = ["done"]
{extra_fields}"#
    )
}

fn make_task(prefix: &str, num: u32, title: &str) -> Task {
    let mut fields = BTreeMap::new();
    fields.insert("owner".into(), FieldValue::Str("alice".into()));
    Task {
        uid: TaskUid::generate(),
        key: TaskKey::new(prefix, num),
        title: title.into(),
        state: "todo".into(),
        created: "2026-01-02T03:04:05Z".parse().unwrap(),
        updated: "2026-01-02T03:04:05Z".parse().unwrap(),
        due: None,
        priority: Priority::Normal,
        tags: vec!["alpha".into()],
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields,
        body: "hello".into(),
    }
}

struct ScriptedResponse {
    status: String,
    headers: Vec<(String, String)>,
    body: String,
}

fn spawn_scripted_http(
    responses: Vec<ScriptedResponse>,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::with_capacity(responses.len());
        for ScriptedResponse {
            status,
            headers,
            body,
        } in responses
        {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            requests.push(String::from_utf8_lossy(&buf[..n]).into_owned());
            let mut response = format!("HTTP/1.1 {status}\r\n");
            for (k, v) in headers {
                response.push_str(&format!("{k}: {v}\r\n"));
            }
            response.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ));
            stream.write_all(response.as_bytes()).unwrap();
            let _ = stream.flush();
        }
        requests
    });
    (format!("http://{addr}"), handle)
}

fn spawn_one_shot_http(
    status: &str,
    headers: &[(&str, &str)],
    body: &'static str,
) -> (String, std::thread::JoinHandle<()>) {
    let owned_headers = headers
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let (url, handle) = spawn_scripted_http(vec![ScriptedResponse {
        status: status.to_string(),
        headers: owned_headers,
        body: body.to_string(),
    }]);
    let wrapper = std::thread::spawn(move || {
        let _ = handle.join().unwrap();
    });
    (url, wrapper)
}

fn setup_project(server: &LiveServer, id: &str, extra_fields: &str) -> RemoteBackend {
    let backend = server.backend(id);
    assert!(!backend.project_exists().unwrap());
    backend
        .create_project(&project_toml(id, "WRK", extra_fields))
        .unwrap();
    assert!(backend.project_exists().unwrap());
    backend
}

#[test]
fn conformance_suite_passes_over_http() {
    let server = LiveServer::start();
    let owner_field = r#"
[[fields]]
name = "owner"
type = "str"
"#;

    let b1 = setup_project(&server, "c-snap", owner_field);
    conformance::assert_scan_is_a_complete_snapshot(&b1);

    let b2 = setup_project(&server, "c-stale", owner_field);
    conformance::assert_stale_revision_is_rejected(&b2, make_task("WRK", 1, "stale"));

    let b3 = setup_project(&server, "c-round", owner_field);
    conformance::assert_round_trip(&b3, make_task("WRK", 1, "round"));

    let b4 = setup_project(&server, "c-carry", owner_field);
    conformance::assert_default_put_carries_the_task_forward(&b4, make_task("WRK", 1, "carry"));

    let b5 = setup_project(&server, "c-del", owner_field);
    conformance::assert_delete_removes_the_task(&b5, make_task("WRK", 1, "delete"));

    let b6 = setup_project(&server, "c-detect", owner_field);
    conformance::assert_scan_detects_a_change(&b6, make_task("WRK", 1, "detect"));

    let b7 = setup_project(&server, "c-delta", owner_field);
    conformance::assert_deltas_reconstruct_the_snapshot(&b7, make_task("WRK", 1, "seed"), true);
}

#[test]
fn config_etag_updates_and_reflects_other_client_changes() {
    let server = LiveServer::start();
    let client_a = setup_project(&server, "cfg-etag", "");
    let client_b = server.backend("cfg-etag");

    let cfg1 = client_a.load_project().unwrap();
    assert_eq!(cfg1.name, "Test cfg-etag");
    let cfg1_cached = client_a.load_project().unwrap();
    assert_eq!(cfg1_cached, cfg1);

    let (toml_b, ver_b) = client_b.load_project_toml().unwrap();
    assert_eq!(ver_b, 1);
    let updated_toml = toml_b.replace("Test cfg-etag", "Renamed cfg-etag");
    let ver_new = client_b
        .save_project_toml(&updated_toml, Some(ver_b))
        .unwrap();
    assert_eq!(ver_new, 2);

    let stale = client_a.save_project_toml(&toml_b, Some(ver_b));
    assert!(matches!(stale, Err(BackendError::RevisionMismatch)));

    let cfg2 = client_a.load_project().unwrap();
    assert_eq!(cfg2.name, "Renamed cfg-etag");

    let mut cfg3 = ProjectConfig::parse(&updated_toml).unwrap();
    cfg3.name = "Saved via trait".into();
    client_a.save_project(cfg3).unwrap();
    let loaded = client_b.load_project().unwrap();
    assert_eq!(loaded.name, "Saved via trait");
}

#[test]
fn allocate_key_number_and_multi_client_deletes() {
    let server = LiveServer::start();
    let client_a = setup_project(&server, "multi", "");
    let client_b = server.backend("multi");

    assert!(client_a.has_authoritative_snapshots());
    assert_eq!(client_a.allocate_key_number("WRK".into()).unwrap(), Some(1));
    assert_eq!(client_b.allocate_key_number("WRK".into()).unwrap(), Some(2));
    assert_eq!(client_a.allocate_key_number("WRK".into()).unwrap(), Some(3));

    let task = make_task("WRK", 1, "shared");
    let mut no_owner = task.clone();
    no_owner.fields.clear();
    client_a
        .put(no_owner.clone(), None, PutOptions::default())
        .unwrap();

    let ChangeSet::Snapshot {
        cursor: Some(cursor_b),
        ..
    } = client_b.scan(None).unwrap()
    else {
        panic!("expected snapshot with cursor");
    };

    client_a.delete(no_owner.uid.clone(), None).unwrap();
    let ChangeSet::Delta {
        deletes: deletes_a, ..
    } = client_a.scan(Some(cursor_b.clone())).unwrap()
    else {
        panic!("expected delta for client_a");
    };
    assert_eq!(deletes_a, vec![no_owner.uid.clone()]);

    let ChangeSet::Delta {
        deletes: deletes_b, ..
    } = client_b.scan(Some(cursor_b)).unwrap()
    else {
        panic!("expected delta for client_b");
    };
    assert_eq!(deletes_b, vec![no_owner.uid]);
}

#[test]
fn unowned_missing_project_and_unsupported_methods() {
    let server = LiveServer::start();
    let no_owner_cfg = setup_project(&server, "unowned-err", "");
    assert!(matches!(
        no_owner_cfg.unowned_task_uids(),
        Err(BackendError::UnsafeOwnership(_))
    ));

    let owner_field = r#"
[[fields]]
name = "owner"
type = "str"
"#;
    let with_owner_cfg = setup_project(&server, "unowned-ok", owner_field);
    let owned = make_task("WRK", 1, "owned");
    let mut unowned = make_task("WRK", 2, "unowned");
    unowned.fields.clear();
    with_owner_cfg
        .put(owned, None, PutOptions::default())
        .unwrap();
    with_owner_cfg
        .put(unowned.clone(), None, PutOptions::default())
        .unwrap();
    assert_eq!(
        with_owner_cfg.unowned_task_uids().unwrap(),
        vec![unowned.uid.clone()]
    );
    assert!(with_owner_cfg.check_ownership(unowned.uid.clone()).is_ok());
    assert_eq!(
        with_owner_cfg.location_of(unowned.uid.clone()).unwrap(),
        None
    );
    assert!(matches!(
        with_owner_cfg.adopt(
            "ignored.md".into(),
            TaskUid::generate(),
            TaskKey::new("WRK", 9),
            "2026-01-02T03:04:05Z".parse().unwrap(),
            None,
        ),
        Err(BackendError::Unsupported { .. })
    ));

    let missing_project = server.backend("does-not-exist");
    assert!(matches!(
        missing_project.get(TaskUid::generate()),
        Err(BackendError::NotFound)
    ));
    assert!(matches!(
        missing_project.load_project(),
        Err(BackendError::NotFound)
    ));
    assert!(matches!(
        missing_project.scan(None),
        Err(BackendError::NotFound)
    ));
}

#[test]
fn failure_classification_covers_offline_auth_proxy_redirects_and_bad_delta() {
    let server = LiveServer::start();
    let _ = setup_project(&server, "auth-check", "");

    let bad_token = "wrong-secret-never-leak";
    let wrong_auth = server.backend_with_token("auth-check", bad_token);
    assert!(matches!(
        wrong_auth.load_project(),
        Err(BackendError::TokenRejected)
    ));

    let offline = RemoteBackend::new("http://127.0.0.1:1", "auth-check", TEST_TOKEN).unwrap();
    assert!(matches!(
        offline.load_project(),
        Err(BackendError::Unavailable(_))
    ));

    let (url_502, h_502) = spawn_one_shot_http(
        "502 Bad Gateway",
        &[("Content-Type", "text/html")],
        "<h1>502 Bad Gateway</h1>",
    );
    let proxy_502 = RemoteBackend::new(url_502, "p", TEST_TOKEN).unwrap();
    assert!(matches!(
        proxy_502.scan(None),
        Err(BackendError::Unavailable(msg)) if msg.contains("502")
    ));
    h_502.join().unwrap();

    let (url_401, h_401) = spawn_one_shot_http(
        "401 Unauthorized",
        &[("Content-Type", "text/html")],
        "<html>nope</html>",
    );
    let proxy_401 = RemoteBackend::new(url_401, "p", TEST_TOKEN).unwrap();
    assert!(matches!(
        proxy_401.scan(None),
        Err(BackendError::TokenRejected)
    ));
    h_401.join().unwrap();

    let (url_302, h_302) =
        spawn_one_shot_http("302 Found", &[("Location", "http://127.0.0.1:1/evil")], "");
    let redirect = RemoteBackend::new(url_302, "p", TEST_TOKEN).unwrap();
    assert!(matches!(
        redirect.scan(None),
        Err(BackendError::Io(msg)) if msg.contains("redirect")
    ));
    h_302.join().unwrap();

    let (url_bad_delta, h_bad_delta) = spawn_one_shot_http(
        "200 OK",
        &[("Content-Type", "application/json")],
        r#"{"kind":"delta","upserts":[],"deletes":["not-a-ulid"],"cursor":"ep:1"}"#,
    );
    let bad_delta = RemoteBackend::new(url_bad_delta, "p", TEST_TOKEN).unwrap();
    assert!(matches!(
        bad_delta.scan(Some(Cursor(b"ep:0".to_vec()))),
        Err(BackendError::Malformed { path, .. }) if path == "not-a-ulid"
    ));
    h_bad_delta.join().unwrap();

    let (url_bad_cfg, h_bad_cfg) = spawn_one_shot_http(
        "400 Bad Request",
        &[("Content-Type", "application/json")],
        r#"{"code":"bad_request","message":"invalid config"}"#,
    );
    let bad_cfg = RemoteBackend::new(&url_bad_cfg, "p", TEST_TOKEN).unwrap();
    assert!(matches!(
        bad_cfg.save_project_toml("broken", None),
        Err(BackendError::MalformedProjectConfig { path, reason })
            if path == format!("{url_bad_cfg}/v1/projects/p/config") && reason == "invalid config"
    ));
    h_bad_cfg.join().unwrap();

    let (url_echo, h_echo) = spawn_one_shot_http(
        "500 Internal Server Error",
        &[("Content-Type", "text/plain")],
        "echoed remote-test-secret-token",
    );
    let echo = RemoteBackend::new(url_echo, "p", TEST_TOKEN).unwrap();
    match echo.scan(None) {
        Err(BackendError::Io(msg)) => {
            assert!(msg.contains("[REDACTED]"));
            assert!(!msg.contains(TEST_TOKEN));
        }
        other => panic!("expected redacted BackendError::Io, got {other:?}"),
    }
    h_echo.join().unwrap();

    let (url_403, h_403) = spawn_one_shot_http(
        "403 Forbidden",
        &[("Content-Type", "text/plain")],
        "forbidden",
    );
    let proxy_403 = RemoteBackend::new(url_403, "p", TEST_TOKEN).unwrap();
    assert!(matches!(
        proxy_403.scan(None),
        Err(BackendError::TokenRejected)
    ));
    h_403.join().unwrap();

    for status in ["503 Service Unavailable", "504 Gateway Timeout"] {
        let (url, h) =
            spawn_one_shot_http(status, &[("Content-Type", "text/plain")], "unavailable");
        let backend = RemoteBackend::new(url, "p", TEST_TOKEN).unwrap();
        assert!(matches!(
            backend.scan(None),
            Err(BackendError::Unavailable(_))
        ));
        h.join().unwrap();
    }

    let (url_304, h_304) = spawn_one_shot_http("304 Not Modified", &[], "");
    let unexpected_304 = RemoteBackend::new(url_304, "p", TEST_TOKEN).unwrap();
    assert!(matches!(
        unexpected_304.scan(None),
        Err(BackendError::Io(msg)) if msg.contains("304 Not Modified") && !msg.contains("redirect")
    ));
    h_304.join().unwrap();

    let (url_404_other, h_404_other) = spawn_one_shot_http(
        "404 Not Found",
        &[("Content-Type", "text/html")],
        "<html>wrong path</html>",
    );
    let wrong_404 = RemoteBackend::new(url_404_other, "p", TEST_TOKEN).unwrap();
    assert!(matches!(
        wrong_404.project_exists(),
        Err(BackendError::NotFound)
    ));
    h_404_other.join().unwrap();

    let (url_bad_create, h_bad_create) = spawn_one_shot_http(
        "201 Created",
        &[("Content-Type", "application/json")],
        r#"{"id":"p","config_version":1,"change_seq":0,"config_toml":"not valid toml = ["}"#,
    );
    let bad_create = RemoteBackend::new(url_bad_create, "p", TEST_TOKEN).unwrap();
    assert!(matches!(
        bad_create.create_project(&project_toml("p", "WRK", "")),
        Err(BackendError::MalformedProjectConfig { .. })
    ));
    h_bad_create.join().unwrap();
}

#[test]
fn transfer_lookup_takes_only_cadets_not_found_as_never_moved() {
    let key = TaskKey::new("WRK", 1);

    let (url, h) = spawn_one_shot_http(
        "404 Not Found",
        &[("Content-Type", "application/json")],
        r#"{"code":"not_found","message":"no transfer record for WRK-1"}"#,
    );
    let backend = RemoteBackend::new(url, "p", TEST_TOKEN).unwrap();
    assert!(backend.lookup_remote_transfer(&key).unwrap().is_none());
    h.join().unwrap();

    let (url, h) = spawn_one_shot_http(
        "404 Not Found",
        &[("Content-Type", "text/html")],
        "<html><body>404 Not Found</body></html>",
    );
    let backend = RemoteBackend::new(url, "p", TEST_TOKEN).unwrap();
    let err = backend.lookup_remote_transfer(&key).unwrap_err();
    assert!(
        matches!(err, BackendError::ProjectUnavailable(_)),
        "a proxy page must not read as never moved: {err:?}"
    );
    h.join().unwrap();

    let (url, h) = spawn_one_shot_http(
        "404 Not Found",
        &[("Content-Type", "application/json")],
        r#"{"code":"project_not_found","message":"project p not found"}"#,
    );
    let backend = RemoteBackend::new(url, "p", TEST_TOKEN).unwrap();
    let err = backend.lookup_remote_transfer(&key).unwrap_err();
    assert!(
        matches!(&err, BackendError::ProjectUnavailable(msg) if msg.contains("project p not found")),
        "{err:?}"
    );
    h.join().unwrap();
}

#[test]
fn config_etag_sends_if_none_match_handles_304_retry_and_clears_cache_on_404() {
    let toml_v1 = project_toml("p", "WRK", "");
    let toml_v1_recreated = toml_v1.replace("Test p", "Recreated p");
    let body_v1 = serde_json::json!({
        "config_toml": toml_v1,
        "version": 1,
    })
    .to_string();
    let body_recreated = serde_json::json!({
        "config_toml": toml_v1_recreated,
        "version": 1,
    })
    .to_string();
    let json_ct = vec![("Content-Type".into(), "application/json".into())];
    let not_found_body =
        r#"{"code":"project_not_found","message":"project p not found"}"#.to_string();

    let (url, handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "200 OK".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("ETag".into(), "\"1\"".into()),
            ],
            body: body_v1.clone(),
        },
        ScriptedResponse {
            status: "304 Not Modified".into(),
            headers: vec![],
            body: String::new(),
        },
        ScriptedResponse {
            status: "404 Not Found".into(),
            headers: json_ct.clone(),
            body: not_found_body,
        },
        ScriptedResponse {
            status: "200 OK".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("ETag".into(), "\"1\"".into()),
            ],
            body: body_recreated,
        },
    ]);

    let backend = RemoteBackend::new(url, "p", TEST_TOKEN).unwrap();
    let cfg1 = backend.load_project().unwrap();
    assert_eq!(cfg1.name, "Test p");

    let cfg1_304 = backend.load_project().unwrap();
    assert_eq!(cfg1_304, cfg1);

    assert!(matches!(
        backend.load_project(),
        Err(BackendError::NotFound)
    ));

    let cfg_recreated = backend.load_project().unwrap();
    assert_eq!(cfg_recreated.name, "Recreated p");

    let requests = handle.join().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(!requests[0].to_ascii_lowercase().contains("if-none-match:"));
    assert!(
        requests[1]
            .to_ascii_lowercase()
            .contains("if-none-match: \"1\"")
    );
    assert!(
        requests[2]
            .to_ascii_lowercase()
            .contains("if-none-match: \"1\"")
    );
    assert!(!requests[3].to_ascii_lowercase().contains("if-none-match:"));

    let (retry_url, retry_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "304 Not Modified".into(),
            headers: vec![],
            body: String::new(),
        },
        ScriptedResponse {
            status: "200 OK".into(),
            headers: json_ct,
            body: body_v1,
        },
    ]);
    let retry_backend = RemoteBackend::new(retry_url, "p", TEST_TOKEN).unwrap();
    let recovered = retry_backend.load_project().unwrap();
    assert_eq!(recovered.name, "Test p");
    let retry_requests = retry_handle.join().unwrap();
    assert_eq!(retry_requests.len(), 2);
    assert!(
        !retry_requests[1]
            .to_ascii_lowercase()
            .contains("if-none-match:")
    );
}

#[test]
fn next_key_exhaustion_maps_to_key_space_exhausted() {
    let json_ct = vec![("Content-Type".into(), "application/json".into())];
    let (url, handle) = spawn_scripted_http(vec![ScriptedResponse {
        status: "409 Conflict".into(),
        headers: json_ct,
        body: r#"{"code":"key_space_exhausted","message":"key space exhausted for prefix `WRK`"}"#
            .into(),
    }]);

    let backend = RemoteBackend::new(url, "p", TEST_TOKEN).unwrap();
    let err = backend.allocate_key_number("WRK".into()).unwrap_err();
    assert!(matches!(err, BackendError::KeySpaceExhausted), "{err:?}");
    handle.join().unwrap();
}

#[test]
fn a_server_lists_its_projects_and_opens_them() {
    let server = LiveServer::start();
    let _ = setup_project(&server, "alpha", "");
    let _ = setup_project(&server, "beta", "");

    let remote = RemoteServer::new(&server.base_url, TEST_TOKEN).unwrap();
    assert_eq!(remote.project_ids().unwrap(), ["alpha", "beta"]);
    assert_eq!(
        remote.project("beta").unwrap().load_project().unwrap().id,
        "beta"
    );
    assert!(remote.project("../beta").is_err());

    let rejected = RemoteServer::new(&server.base_url, "wrong-secret").unwrap();
    assert!(matches!(
        rejected.project_ids(),
        Err(BackendError::TokenRejected)
    ));
}

#[test]
fn a_listing_with_an_unusable_project_id_is_refused() {
    let (url, handle) = spawn_one_shot_http(
        "200 OK",
        &[("Content-Type", "application/json")],
        r#"[{"id":"../../etc","config_toml":"","config_version":1,"change_seq":0}]"#,
    );
    let err = RemoteServer::new(url, TEST_TOKEN)
        .unwrap()
        .project_ids()
        .unwrap_err();
    assert!(
        matches!(&err, BackendError::Io(msg) if msg.contains("invalid id")),
        "{err:?}"
    );
    handle.join().unwrap();
}

#[test]
fn load_project_config_fresh_bypasses_etag_cache_and_sees_flipped_supports_transfer() {
    let toml = project_toml("p", "WRK", "");
    let body_true = serde_json::json!({
        "config_toml": toml,
        "version": 1,
        "supports_transfer": true,
    })
    .to_string();
    let body_false = serde_json::json!({
        "config_toml": toml,
        "version": 1,
        "supports_transfer": false,
    })
    .to_string();
    let headers = vec![
        ("Content-Type".into(), "application/json".into()),
        ("ETag".into(), "\"1\"".into()),
    ];
    let (url, handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "200 OK".into(),
            headers: headers.clone(),
            body: body_true,
        },
        ScriptedResponse {
            status: "200 OK".into(),
            headers,
            body: body_false,
        },
    ]);

    let backend = RemoteBackend::new(url, "p", TEST_TOKEN).unwrap();
    let _ = backend.load_project().unwrap();
    let (_, supports_transfer) = backend.load_project_config_fresh().unwrap();
    assert!(!supports_transfer);

    let requests = handle.join().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[1].to_ascii_lowercase().contains("if-none-match:"),
        "fresh transfer config check must omit If-None-Match: {:?}",
        requests[1]
    );
}

#[test]
fn list_projects_handles_version_storage_absent_fields_and_unfamiliar_types() {
    let server = LiveServer::start();
    let _ = setup_project(&server, "alpha", "");
    let remote = RemoteServer::new(&server.base_url, TEST_TOKEN).unwrap();
    let listing = remote.list_projects().unwrap();
    assert!(
        listing
            .server_version
            .as_deref()
            .is_some_and(|v| !v.is_empty()),
        "{listing:?}"
    );
    assert_eq!(
        listing.projects,
        vec![ListedProject {
            id: "alpha".into(),
            storage: Some(StorageKind::Sqlite),
        }]
    );

    let backend = remote.project("alpha").unwrap();
    let _ = backend.load_project().unwrap();
    assert_eq!(backend.server_storage(), Some(StorageKind::Sqlite));
    assert_eq!(backend.server_version(), listing.server_version);

    let (legacy_url, legacy_handle) = spawn_one_shot_http(
        "200 OK",
        &[("Content-Type", "application/json")],
        r#"[{"id":"old","config_toml":"","config_version":1,"change_seq":0}]"#,
    );
    let legacy = RemoteServer::new(legacy_url, TEST_TOKEN)
        .unwrap()
        .list_projects()
        .unwrap();
    assert_eq!(
        legacy,
        ServerListing {
            server_version: None,
            projects: vec![ListedProject {
                id: "old".into(),
                storage: None,
            }],
        }
    );
    legacy_handle.join().unwrap();

    let (future_url, future_handle) = spawn_one_shot_http(
        "200 OK",
        &[
            ("Content-Type", "application/json"),
            ("X-Cadet-Version", "2.3.4+feedface"),
        ],
        r#"[{"id":"pg","config_toml":"","config_version":1,"change_seq":0,"storage":"postgres"},{"id":"md","config_toml":"","config_version":1,"change_seq":0,"storage":"markdown"}]"#,
    );
    let future = RemoteServer::new(future_url, TEST_TOKEN)
        .unwrap()
        .list_projects()
        .unwrap();
    assert_eq!(
        future,
        ServerListing {
            server_version: Some("2.3.4+feedface".into()),
            projects: vec![
                ListedProject {
                    id: "pg".into(),
                    storage: Some(StorageKind::Unknown),
                },
                ListedProject {
                    id: "md".into(),
                    storage: Some(StorageKind::Markdown),
                },
            ],
        }
    );
    future_handle.join().unwrap();

    let (blank_url, blank_handle) = spawn_one_shot_http(
        "200 OK",
        &[
            ("Content-Type", "application/json"),
            ("X-Cadet-Version", "   "),
        ],
        "[]",
    );
    let blank = RemoteServer::new(blank_url, TEST_TOKEN)
        .unwrap()
        .list_projects()
        .unwrap();
    assert_eq!(blank.server_version, None);
    blank_handle.join().unwrap();
}

#[test]
fn config_304_preserves_storage_and_updates_or_clears_server_version() {
    let body = serde_json::to_string(&cadet_remote_protocol::ProjectConfigResponse {
        config_toml: project_toml("p", "PRJ", ""),
        version: 1,
        storage: Some(StorageKind::Markdown),
        checks_operations: false,
        supports_transfer: false,
        supports_custom_priorities: false,
        supports_parent: false,
        supports_remote_undo: false,
    })
    .unwrap();
    let (url, handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "200 OK".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("ETag".into(), "\"1\"".into()),
                ("X-Cadet-Version".into(), "1.0.0+aaaa".into()),
            ],
            body,
        },
        ScriptedResponse {
            status: "304 Not Modified".into(),
            headers: vec![("X-Cadet-Version".into(), "1.1.0+bbbb".into())],
            body: String::new(),
        },
        ScriptedResponse {
            status: "304 Not Modified".into(),
            headers: Vec::new(),
            body: String::new(),
        },
    ]);

    let backend = RemoteBackend::new(url, "p", TEST_TOKEN).unwrap();
    let _ = backend.load_project().unwrap();
    assert_eq!(backend.server_storage(), Some(StorageKind::Markdown));
    assert_eq!(backend.server_version().as_deref(), Some("1.0.0+aaaa"));

    let _ = backend.load_project().unwrap();
    assert_eq!(backend.server_storage(), Some(StorageKind::Markdown));
    assert_eq!(backend.server_version().as_deref(), Some("1.1.0+bbbb"));

    let _ = backend.load_project().unwrap();
    assert_eq!(backend.server_storage(), Some(StorageKind::Markdown));
    assert_eq!(backend.server_version(), None);

    let requests = handle.join().unwrap();
    assert_eq!(requests.len(), 3);
}

#[test]
fn remote_server_identity_and_etag_handle_new_and_old_servers() {
    let server = LiveServer::start();
    let _backend = setup_project(&server, "id-check", "");
    let remote = RemoteServer::new(&server.base_url, TEST_TOKEN).unwrap();

    let ident = remote.identity().unwrap().unwrap();
    assert_eq!(ident.id, None);
    assert_eq!(ident.kind, cadet_backend_remote::ActorKindDto::Shared);

    let rejected = RemoteServer::new(&server.base_url, "wrong-token").unwrap();
    assert!(matches!(
        rejected.identity(),
        Err(BackendError::TokenRejected)
    ));

    let (old_url, old_handle) = spawn_one_shot_http(
        "404 Not Found",
        &[("Content-Type", "application/json")],
        r#"{"code":"not_found","message":"route not found"}"#,
    );
    assert_eq!(
        RemoteServer::new(old_url, TEST_TOKEN)
            .unwrap()
            .identity()
            .unwrap(),
        None
    );
    old_handle.join().unwrap();

    let (proxy_url, proxy_handle) = spawn_one_shot_http(
        "404 Not Found",
        &[("Content-Type", "text/html")],
        "<html><body>404 Not Found</body></html>",
    );
    assert!(matches!(
        RemoteServer::new(proxy_url, TEST_TOKEN).unwrap().identity(),
        Err(BackendError::Io(_))
    ));
    proxy_handle.join().unwrap();

    for invalid_body in [
        r#"{"kind":"individual"}"#,
        r#"{"id":"alice","kind":"shared"}"#,
        r#"{"id":"Alice","kind":"individual"}"#,
    ] {
        let (bad_url, bad_handle) = spawn_one_shot_http(
            "200 OK",
            &[("Content-Type", "application/json")],
            invalid_body,
        );
        assert!(
            matches!(
                RemoteServer::new(bad_url, TEST_TOKEN).unwrap().identity(),
                Err(BackendError::Malformed { .. })
            ),
            "{invalid_body}"
        );
        bad_handle.join().unwrap();
    }

    let toml = project_toml("md", "MD", "");
    let body = serde_json::json!({
        "config_toml": toml,
        "version": 1,
        "checks_operations": true,
    })
    .to_string();
    let (url, handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "200 OK".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("ETag".into(), "\"1:0\"".into()),
            ],
            body,
        },
        ScriptedResponse {
            status: "304 Not Modified".into(),
            headers: vec![("ETag".into(), "\"1:0\"".into())],
            body: String::new(),
        },
    ]);
    let client = RemoteBackend::new(url, "md", TEST_TOKEN).unwrap();
    let cfg = client.load_project().unwrap();
    assert_eq!(cfg.prefix, "MD");
    let cfg2 = client.load_project().unwrap();
    assert_eq!(cfg2.prefix, "MD");
    let requests = handle.join().unwrap();
    assert!(
        requests[0].contains("identity_bound=true"),
        "{:?}",
        requests[0]
    );
    assert!(
        requests[1].contains("if-none-match: \"1:0\"")
            || requests[1].contains("If-None-Match: \"1:0\""),
        "{:?}",
        requests[1]
    );
}

#[test]
fn remote_undo_client_flow_older_server_and_lost_reply_recovery() {
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = TempDir(std::env::temp_dir().join(format!(
        "cadet-remote-undo-{}",
        TaskUid::generate().as_str()
    )));
    let home = dir.0.join("home");
    let work_dir = dir.0.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();
    std::fs::write(
        work_dir.join("project.toml"),
        project_toml(
            "work",
            "WRK",
            "\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n",
        ),
    )
    .unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[projects.work]\nbackend = \"markdown\"\npath = \"{}\"\n",
            work_dir.display()
        ),
    )
    .unwrap();

    let (ready_tx, ready_rx) = mpsc::channel();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_home = home.clone();
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let policy = cadet_server::auth::IdentitiesPolicy {
                retired: vec![],
                identities: vec![
                    cadet_server::auth::IdentityRule {
                        id: "alice".into(),
                        kind: cadet_server::auth::ActorKind::Individual,
                        token_envs: vec!["TOK_A1".into(), "TOK_A2".into()],
                    },
                    cadet_server::auth::IdentityRule {
                        id: "sync-bot".into(),
                        kind: cadet_server::auth::ActorKind::Automated,
                        token_envs: vec!["TOK_BOT".into()],
                    },
                ],
            };
            let auth = cadet_server::auth::AuthRegistry::from_policy(
                Some(TEST_TOKEN),
                &policy,
                |k| match k {
                    "TOK_A1" => Some("alice-dev-1".into()),
                    "TOK_A2" => Some("alice-dev-2".into()),
                    "TOK_BOT" => Some("bot-tok".into()),
                    _ => None,
                },
            )
            .unwrap();
            let storage = Arc::new(
                cadet_server::storage::configured::ConfiguredStorage::open(server_home, None)
                    .unwrap(),
            );
            let router = build_router(AppState::with_auth(storage, auth, 2 * 1024 * 1024));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            ready_tx.send(addr).unwrap();
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });
    });
    let base_url = format!("http://{}", ready_rx.recv().unwrap());

    let alice_1 = RemoteBackend::new(&base_url, "work", "alice-dev-1").unwrap();
    let alice_2 = RemoteBackend::new(&base_url, "work", "alice-dev-2").unwrap();
    let bot = RemoteBackend::new(&base_url, "work", "bot-tok").unwrap();
    let shared = RemoteBackend::new(&base_url, "work", TEST_TOKEN).unwrap();

    assert!(alice_1.load_project_supports_remote_undo_fresh().unwrap());
    assert!(alice_1.supports_remote_undo().unwrap());
    assert!(!bot.load_project_supports_remote_undo_fresh().unwrap());
    assert!(!shared.load_project_supports_remote_undo_fresh().unwrap());

    let num = alice_1.allocate_key_number("WRK".into()).unwrap().unwrap();
    let mut task = make_task("WRK", num, "Initial");
    let rev1 = alice_1
        .put(task.clone(), None, PutOptions::default())
        .unwrap();
    task.title = "Edited on device 1".into();
    let cmd = TaskUid::generate();
    let _rev2 = alice_1
        .clone()
        .for_command(cmd.clone())
        .put(task.clone(), Some(rev1), PutOptions::default())
        .unwrap();

    let preview = alice_2.preview_remote_undo().unwrap();
    assert_eq!(preview.actor_id, "alice");
    assert_eq!(preview.command_id, cmd);
    assert_eq!(preview.keys, vec![TaskKey::new("WRK", 1)]);
    assert_eq!(
        alice_2
            .remote_undo_status(&preview.command_id, &preview.op_id, &preview.preview_token)
            .unwrap(),
        RemoteUndoStatus::NotApplied
    );

    let outcome = alice_2.execute_remote_undo(&preview).unwrap();
    assert!(!outcome.confirmed_after_lost_reply);
    assert_eq!(outcome.command_id, cmd);
    assert_eq!(
        alice_2.get(task.uid.clone()).unwrap().unwrap().title,
        "Initial"
    );
    assert_eq!(
        alice_2
            .remote_undo_status(&preview.command_id, &preview.op_id, &preview.preview_token)
            .unwrap(),
        RemoteUndoStatus::Applied {
            undo_commit_id: outcome.undo_commit_id,
        }
    );

    let _ = shutdown_tx.send(());
    handle.join().unwrap();

    let sqlite = LiveServer::start();
    let sql_backend = setup_project(&sqlite, "sql", "");
    assert!(!sql_backend.supports_remote_undo().unwrap());
    let sql_err = sql_backend.preview_remote_undo().unwrap_err();
    assert!(
        matches!(&sql_err, BackendError::Refused(msg) if msg.contains("Markdown-backed")),
        "{sql_err:?}"
    );

    let (old_url, old_handle) = spawn_one_shot_http(
        "404 Not Found",
        &[("Content-Type", "application/json")],
        r#"{"code":"not_found","message":"route not found"}"#,
    );
    let old_err = RemoteBackend::new(old_url, "work", TEST_TOKEN)
        .unwrap()
        .preview_remote_undo()
        .unwrap_err();
    assert!(
        matches!(&old_err, BackendError::Unsupported { capability } if capability.contains("update cadet-server")),
        "{old_err:?}"
    );
    old_handle.join().unwrap();

    let (proxy_url, proxy_handle) = spawn_one_shot_http(
        "404 Not Found",
        &[("Content-Type", "text/html")],
        "<html>404 Not Found</html>",
    );
    let proxy_err = RemoteBackend::new(proxy_url, "work", TEST_TOKEN)
        .unwrap()
        .preview_remote_undo()
        .unwrap_err();
    assert!(matches!(&proxy_err, BackendError::Io(_)), "{proxy_err:?}");
    proxy_handle.join().unwrap();

    let sample_preview = RemoteUndoPreview {
        actor_id: "alice".into(),
        command_id: TaskUid::generate(),
        op_id: "0123456789abcdef".into(),
        preview_token: "fedcba9876543210".into(),
        at: "2026-12-29T12:00:00Z".parse().unwrap(),
        changes: vec!["update WRK-1".into()],
        keys: vec![TaskKey::new("WRK", 1)],
        tasks: Vec::new(),
    };

    let (applied_url, applied_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "502 Bad Gateway".into(),
            headers: vec![("Content-Type".into(), "text/html".into())],
            body: "<html>502</html>".into(),
        },
        ScriptedResponse {
            status: "200 OK".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"status":"applied","undo_commit_id":"deadbeef1234"}"#.into(),
        },
    ]);
    let confirmed = RemoteBackend::new(applied_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap();
    assert!(confirmed.confirmed_after_lost_reply);
    assert_eq!(confirmed.undo_commit_id, "deadbeef1234");
    let applied_reqs = applied_handle.join().unwrap();
    assert_eq!(applied_reqs.len(), 2);
    assert!(applied_reqs[0].starts_with("POST /v1/projects/work/undo "));
    assert!(applied_reqs[1].starts_with("GET /v1/projects/work/undo/status?"));

    let (not_applied_url, not_applied_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "502 Bad Gateway".into(),
            headers: vec![("Content-Type".into(), "text/html".into())],
            body: "<html>502</html>".into(),
        },
        ScriptedResponse {
            status: "200 OK".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"status":"not_applied"}"#.into(),
        },
    ]);
    let not_applied_err = RemoteBackend::new(not_applied_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&not_applied_err, BackendError::Unavailable(_)),
        "{not_applied_err:?}"
    );
    let not_applied_reqs = not_applied_handle.join().unwrap();
    assert_eq!(not_applied_reqs.len(), 2);
    assert!(not_applied_reqs[0].starts_with("POST /v1/projects/work/undo "));
    assert!(not_applied_reqs[1].starts_with("GET /v1/projects/work/undo/status?"));

    let (uncertain_url, uncertain_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "500 Internal Server Error".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"internal server error"}"#.into(),
        },
        ScriptedResponse {
            status: "409 Conflict".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"conflict","message":"an unrecorded change occurred"}"#.into(),
        },
    ]);
    let uncertain_err = RemoteBackend::new(uncertain_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&uncertain_err, BackendError::WriteUncertain(msg) if msg.contains("undo may have been applied")),
        "{uncertain_err:?}"
    );
    uncertain_handle.join().unwrap();

    let dead_listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let offline_err = RemoteBackend::new(format!("http://{dead_addr}"), "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&offline_err, BackendError::Unavailable(_)),
        "{offline_err:?}"
    );

    let mismatch_body = serde_json::json!({
        "actor_id": "bob",
        "command_id": sample_preview.command_id.as_str(),
        "op_id": sample_preview.op_id,
        "undo_commit_id": "abc123",
        "preview_token": sample_preview.preview_token,
        "at": "2026-12-29T12:00:00Z",
        "changes": [],
        "keys": [],
        "tasks": [],
    })
    .to_string();
    let (mismatch_url, mismatch_handle) = spawn_scripted_http(vec![ScriptedResponse {
        status: "200 OK".into(),
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: mismatch_body,
    }]);
    let mismatch_err = RemoteBackend::new(mismatch_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&mismatch_err, BackendError::Malformed { .. }),
        "{mismatch_err:?}"
    );
    mismatch_handle.join().unwrap();

    let toml = project_toml("p", "WRK", "");
    let (flip_url, flip_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "200 OK".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("ETag".into(), "\"999:1:1\"".into()),
            ],
            body: serde_json::json!({
                "config_toml": toml,
                "version": 999,
                "supports_remote_undo": true,
            })
            .to_string(),
        },
        ScriptedResponse {
            status: "200 OK".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("ETag".into(), "\"42\"".into()),
            ],
            body: serde_json::json!({
                "config_toml": toml,
                "version": 42,
                "supports_remote_undo": false,
            })
            .to_string(),
        },
    ]);
    let flip_backend = RemoteBackend::new(flip_url, "p", TEST_TOKEN).unwrap();
    assert!(flip_backend.supports_remote_undo().unwrap());
    assert!(
        !flip_backend
            .load_project_supports_remote_undo_fresh()
            .unwrap()
    );
    assert!(!flip_backend.supports_remote_undo().unwrap());
    let flip_reqs = flip_handle.join().unwrap();
    assert_eq!(flip_reqs.len(), 2);
    assert!(!flip_reqs[1].to_ascii_lowercase().contains("if-none-match:"));

    let (trunc_url, trunc_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "200 OK".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: "{\"actor_id\":\"ali".into(),
        },
        ScriptedResponse {
            status: "200 OK".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"status":"applied","undo_commit_id":"cafebabe5678"}"#.into(),
        },
    ]);
    let trunc_confirmed = RemoteBackend::new(trunc_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap();
    assert!(trunc_confirmed.confirmed_after_lost_reply);
    assert_eq!(trunc_confirmed.undo_commit_id, "cafebabe5678");
    let trunc_reqs = trunc_handle.join().unwrap();
    assert_eq!(trunc_reqs.len(), 2);
    assert!(trunc_reqs[0].starts_with("POST /v1/projects/work/undo "));
    assert!(trunc_reqs[1].starts_with("GET /v1/projects/work/undo/status?"));

    let (busy_url, busy_handle) = spawn_scripted_http(vec![ScriptedResponse {
        status: "503 Service Unavailable".into(),
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: r#"{"code":"internal","message":"the project is busy — try again"}"#.into(),
    }]);
    let busy_err = RemoteBackend::new(busy_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&busy_err, BackendError::ProjectUnavailable(msg) if msg.contains("busy")),
        "{busy_err:?}"
    );
    let busy_reqs = busy_handle.join().unwrap();
    assert_eq!(busy_reqs.len(), 1);

    let (nogit_url, nogit_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"git is unavailable on the server"}"#.into(),
        },
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"git is unavailable on the server"}"#.into(),
        },
    ]);
    let nogit_err = RemoteBackend::new(nogit_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&nogit_err, BackendError::ProjectUnavailable(msg) if msg.contains("git is unavailable")),
        "{nogit_err:?}"
    );
    assert_eq!(nogit_handle.join().unwrap().len(), 2);

    let (store_503_url, store_503_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"the project's store is unavailable"}"#.into(),
        },
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"the project's store is unavailable"}"#.into(),
        },
    ]);
    let store_503_err = RemoteBackend::new(store_503_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&store_503_err, BackendError::ProjectUnavailable(msg) if msg.contains("store is unavailable")),
        "{store_503_err:?}"
    );
    assert_eq!(store_503_handle.join().unwrap().len(), 2);

    let (status_409_url, status_409_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"the project's undo history cannot be read"}"#
                .into(),
        },
        ScriptedResponse {
            status: "409 Conflict".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"conflict","message":"an unrecorded change occurred since that change, so undoing it is not safe"}"#
                .into(),
        },
    ]);
    let status_409_err = RemoteBackend::new(status_409_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&status_409_err, BackendError::WriteUncertain(msg) if msg.contains("undo may have been applied")),
        "{status_409_err:?}"
    );
    assert_eq!(status_409_handle.join().unwrap().len(), 2);

    let (apply_503_url, apply_503_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"remote undo could not be applied — check the server log"}"#
                .into(),
        },
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"the project's store is unavailable"}"#.into(),
        },
    ]);
    let apply_503_err = RemoteBackend::new(apply_503_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&apply_503_err, BackendError::WriteUncertain(msg) if msg.contains("undo may have been applied")),
        "{apply_503_err:?}"
    );
    let apply_503_reqs = apply_503_handle.join().unwrap();
    assert_eq!(apply_503_reqs.len(), 2);
    assert!(apply_503_reqs[0].starts_with("POST /v1/projects/work/undo "));
    assert!(apply_503_reqs[1].starts_with("GET /v1/projects/work/undo/status?"));

    let (failed_restore_url, failed_restore_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"remote undo failed and the project folder could not be restored automatically — check the server log"}"#
                .into(),
        },
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"the project's store is unavailable"}"#.into(),
        },
    ]);
    let failed_restore_err = RemoteBackend::new(failed_restore_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&failed_restore_err, BackendError::WriteUncertain(msg) if msg.contains("undo may have been applied")),
        "{failed_restore_err:?}"
    );
    let failed_restore_reqs = failed_restore_handle.join().unwrap();
    assert_eq!(failed_restore_reqs.len(), 2);
    assert!(failed_restore_reqs[0].starts_with("POST /v1/projects/work/undo "));
    assert!(failed_restore_reqs[1].starts_with("GET /v1/projects/work/undo/status?"));

    let (unknown_503_url, unknown_503_handle) = spawn_scripted_http(vec![
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"could not confirm result"}"#.into(),
        },
        ScriptedResponse {
            status: "503 Service Unavailable".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"code":"internal","message":"the project's store is unavailable"}"#.into(),
        },
    ]);
    let unknown_503_err = RemoteBackend::new(unknown_503_url, "work", TEST_TOKEN)
        .unwrap()
        .execute_remote_undo(&sample_preview)
        .unwrap_err();
    assert!(
        matches!(&unknown_503_err, BackendError::WriteUncertain(msg) if msg.contains("undo may have been applied")),
        "{unknown_503_err:?}"
    );
    let unknown_503_reqs = unknown_503_handle.join().unwrap();
    assert_eq!(unknown_503_reqs.len(), 2);
    assert!(unknown_503_reqs[0].starts_with("POST /v1/projects/work/undo "));
    assert!(unknown_503_reqs[1].starts_with("GET /v1/projects/work/undo/status?"));

    let secret = "undo-secret-redaction-token";
    let bad_preview_body = serde_json::json!({
        "actor_id": "alice",
        "command_id": format!("bad-{secret}"),
        "op_id": "abc",
        "preview_token": "def",
        "at": "2026-12-29T12:00:00Z",
        "changes": [],
        "keys": [],
        "tasks": [],
    })
    .to_string();
    let (redact_url, redact_handle) = spawn_scripted_http(vec![ScriptedResponse {
        status: "200 OK".into(),
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: bad_preview_body,
    }]);
    let redact_err = RemoteBackend::new(redact_url, "work", secret)
        .unwrap()
        .preview_remote_undo()
        .unwrap_err()
        .to_string();
    assert!(!redact_err.contains(secret), "{redact_err}");
    assert!(redact_err.contains("[REDACTED]"), "{redact_err}");
    redact_handle.join().unwrap();
}
