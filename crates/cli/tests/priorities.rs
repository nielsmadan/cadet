use assert_cmd::Command;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use cadet_backend_remote::RemoteBackend;
use cadet_core::{Backend, Priority, Revision, Task, TaskKey, TaskUid, legacy_revision};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_server::storage::sqlite::SqliteStorage;
use cadet_server::storage::{
    BoxFuture, ProjectRecord, ScanResult, Storage, StorageError, TaskWithPriorities, WriteIntent,
    Written,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use tempfile::TempDir;
use tokio::sync::oneshot;

const TOKEN: &str = "priority-test-token";

struct TestServer {
    url: String,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    fn start(router: Router) -> Self {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                ready_tx.send(listener.local_addr().unwrap()).unwrap();
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
        });
        Self {
            url: format!("http://{}", ready_rx.recv().unwrap()),
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
        }
    }

    fn start_storage(storage: Arc<dyn Storage>) -> Self {
        Self::start(build_router(AppState::new(
            storage,
            TOKEN.into(),
            2 * 1024 * 1024,
        )))
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        let _ = self.thread.take().unwrap().join();
    }
}

fn cadet(home: &Path) -> Command {
    let mut cmd = Command::cargo_bin("cadet").unwrap();
    cmd.env("CADET_HOME", home)
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env_remove("CADET_REMOTE_TOKEN")
        .env_remove("CADET_PROJECT");
    cmd
}

fn ok(home: &Path, args: &[&str]) -> String {
    let out = cadet(home).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "cadet {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8(out.stdout).unwrap()
}

fn fail(home: &Path, args: &[&str]) -> String {
    let out = cadet(home).args(args).output().unwrap();
    assert!(
        !out.status.success(),
        "cadet {:?} unexpectedly succeeded:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8(out.stderr).unwrap()
}

fn setup_local(home: &Path, id: &str, prefix: &str, backend: &str, store: &Path) {
    ok(
        home,
        &[
            "project",
            "add",
            id,
            "--backend",
            backend,
            "--path",
            store.to_str().unwrap(),
            "--prefix",
            prefix,
        ],
    );
}

#[test]
fn invalid_priorities_table_names_config_file() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let store = dir.path().join("notes");
    setup_local(&home, "work", "WRK", "markdown", &store);

    let config_path = store.join("project.toml");
    let mut text = std::fs::read_to_string(&config_path).unwrap();
    text.push_str("\n[priorities]\nvalues = [\"high\", \"HIGH\"]\ndefault = \"high\"\n");
    std::fs::write(&config_path, text).unwrap();

    let err = fail(&home, &["ls"]);
    assert!(err.contains("project.toml"), "{err}");
    assert!(err.contains("case") || err.contains("duplicate"), "{err}");
}

#[test]
fn markdown_and_local_db_full_priority_lifecycle() {
    for backend in ["markdown", "local-db"] {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let store = if backend == "markdown" {
            dir.path().join("work")
        } else {
            dir.path().join("work.db")
        };
        let other_store = dir.path().join("other");
        setup_local(&home, "work", "WRK", backend, &store);
        setup_local(&home, "other", "OTH", "markdown", &other_store);
        ok(&home, &["project", "use", "work"]);

        let initial_ls = ok(&home, &["project", "priority", "ls"]);
        assert_eq!(initial_ls, "high\nnormal  (default)\nlow\n", "{backend}");

        ok(
            &home,
            &["project", "priority", "add", "max", "--before", "high"],
        );
        let after_add = ok(&home, &["project", "priority", "ls"]);
        assert_eq!(
            after_add, "max\nhigh\nnormal  (default)\nlow\n",
            "{backend}"
        );

        ok(&home, &["add", "Low task", "--priority", "low"]);
        ok(&home, &["add", "Default task"]);
        ok(&home, &["add", "High task", "--priority", "high"]);
        ok(&home, &["add", "Top task", "--priority", "MAX"]);
        ok(
            &home,
            &[
                "--project",
                "other",
                "add",
                "Other high",
                "--priority",
                "high",
            ],
        );

        let listed = ok(&home, &["ls"]);
        let lines: Vec<&str> = listed.lines().collect();
        assert_eq!(lines.len(), 4, "{backend}: {listed}");
        assert!(
            lines[0].contains("WRK-4") && lines[0].contains("max"),
            "{listed}"
        );
        assert!(
            lines[1].contains("WRK-3") && lines[1].contains("high"),
            "{listed}"
        );
        assert!(
            lines[2].contains("WRK-2") && !lines[2].contains("normal"),
            "{listed}"
        );
        assert!(
            lines[3].contains("WRK-1") && lines[3].contains("low"),
            "{listed}"
        );

        let filtered = ok(&home, &["ls", "--priority", "max"]);
        assert!(
            filtered.contains("WRK-4") && !filtered.contains("WRK-3"),
            "{filtered}"
        );
        let filtered_ci = ok(&home, &["ls", "--priority", "MAX"]);
        assert_eq!(filtered, filtered_ci, "{backend}");

        let all_max = ok(&home, &["ls", "--all-projects", "--priority", "max"]);
        assert!(
            all_max.contains("WRK-4") && !all_max.contains("OTH-1"),
            "{all_max}"
        );
        let all_bogus = fail(&home, &["ls", "--all-projects", "--priority", "bogus"]);
        assert!(all_bogus.contains("unknown priority"), "{all_bogus}");

        let listed_json: Value = serde_json::from_str(&ok(&home, &["ls", "--json"])).unwrap();
        assert_eq!(listed_json["tasks"][0]["priority"], "max");
        let shown_json: Value =
            serde_json::from_str(&ok(&home, &["show", "WRK-4", "--json"])).unwrap();
        assert_eq!(shown_json["task"]["priority"], "max");
        let shown_default = ok(&home, &["show", "WRK-2"]);
        assert!(!shown_default.contains("priority:"), "{shown_default}");
        let shown_max = ok(&home, &["show", "WRK-4"]);
        assert!(shown_max.contains("priority: max"), "{shown_max}");

        // For Markdown, test unknown line untouched and case-variant line rewritten by rename.
        let mut unknown_file: Option<PathBuf> = None;
        let mut case_variant_file: Option<PathBuf> = None;
        if backend == "markdown" {
            ok(&home, &["add", "Weird priority task"]);
            let wf = store.join("weird-priority-task.md");
            let wtext = std::fs::read_to_string(&wf)
                .unwrap()
                .replace("priority: normal", "priority: mystery");
            std::fs::write(&wf, wtext).unwrap();
            unknown_file = Some(wf);

            let tf = store.join("top-task.md");
            let ttext = std::fs::read_to_string(&tf)
                .unwrap()
                .replace("priority: max", "priority: Max");
            std::fs::write(&tf, ttext).unwrap();
            case_variant_file = Some(tf);
        }

        ok(&home, &["project", "priority", "rename", "max", "urgent"]);
        ok(
            &home,
            &["project", "priority", "rename", "normal", "medium"],
        );
        let after_rename: Value =
            serde_json::from_str(&ok(&home, &["show", "WRK-4", "--json"])).unwrap();
        assert_eq!(after_rename["task"]["priority"], "urgent");
        let after_default_rename: Value =
            serde_json::from_str(&ok(&home, &["show", "WRK-2", "--json"])).unwrap();
        assert_eq!(after_default_rename["task"]["priority"], "medium");
        if let Some(wf) = &unknown_file {
            assert!(
                std::fs::read_to_string(wf)
                    .unwrap()
                    .contains("priority: mystery"),
                "unknown priority line must remain untouched even when renaming default"
            );
        }
        if let Some(tf) = &case_variant_file {
            assert!(
                std::fs::read_to_string(tf)
                    .unwrap()
                    .contains("priority: urgent"),
                "case-variant priority line must be rewritten by rename"
            );
        }

        let rm_refused = fail(&home, &["project", "priority", "rm", "urgent"]);
        assert!(rm_refused.contains("--move-to"), "{rm_refused}");
        ok(
            &home,
            &["project", "priority", "rm", "urgent", "--move-to", "high"],
        );
        let after_rm: Value =
            serde_json::from_str(&ok(&home, &["show", "WRK-4", "--json"])).unwrap();
        assert_eq!(after_rm["task"]["priority"], "high");

        let rm_default = fail(&home, &["project", "priority", "rm", "medium"]);
        assert!(rm_default.contains("default"), "{rm_default}");

        ok(&home, &["project", "priority", "set-default", "high"]);
        ok(&home, &["add", "New default is high"]);
        let newest_key = if backend == "markdown" {
            "WRK-6"
        } else {
            "WRK-5"
        };
        let newest_json: Value =
            serde_json::from_str(&ok(&home, &["show", newest_key, "--json"])).unwrap();
        assert_eq!(newest_json["task"]["priority"], "high");
        let newest_text = ok(&home, &["show", newest_key]);
        assert!(
            !newest_text.contains("priority:"),
            "show must omit the project's default priority: {newest_text}"
        );
    }
}

#[test]
fn standalone_server_and_configured_server_full_priority_lifecycle() {
    // 1. Standalone server
    {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("server.db");
        let storage = Arc::new(SqliteStorage::open(&db, 86_400).unwrap());
        let server = TestServer::start_storage(storage);
        let home = dir.path().join("client");

        ok(
            &home,
            &[
                "project",
                "add",
                "rem",
                "--backend",
                "remote",
                "--url",
                &server.url,
                "--token",
                TOKEN,
                "--prefix",
                "REM",
            ],
        );
        ok(
            &home,
            &["project", "priority", "add", "max", "--before", "high"],
        );
        ok(&home, &["add", "Normal item"]);
        ok(&home, &["add", "Max item", "--priority", "max"]);

        let listed = ok(&home, &["ls"]);
        let lines: Vec<&str> = listed.lines().collect();
        assert!(
            lines[0].contains("REM-2") && lines[0].contains("max"),
            "{listed}"
        );
        assert!(lines[1].contains("REM-1"), "{listed}");

        let filtered = ok(&home, &["ls", "--priority", "max", "--json"]);
        let parsed: Value = serde_json::from_str(&filtered).unwrap();
        assert_eq!(parsed["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["tasks"][0]["priority"], "max");

        ok(&home, &["project", "priority", "rename", "max", "urgent"]);
        let after_rename: Value =
            serde_json::from_str(&ok(&home, &["show", "REM-2", "--json"])).unwrap();
        assert_eq!(after_rename["task"]["priority"], "urgent");

        ok(
            &home,
            &["project", "priority", "rm", "urgent", "--move-to", "high"],
        );
        let after_rm: Value =
            serde_json::from_str(&ok(&home, &["show", "REM-2", "--json"])).unwrap();
        assert_eq!(after_rm["task"]["priority"], "high");
    }

    // 2. Configured server
    {
        let dir = TempDir::new().unwrap();
        let studio = dir.path().join("studio");
        let mac = dir.path().join("mac");
        let store = dir.path().join("work");
        setup_local(&studio, "work", "WRK", "markdown", &store);

        let storage =
            Arc::new(ConfiguredStorage::open(studio.clone(), Some(&["work".into()])).unwrap());
        let server = TestServer::start_storage(storage);

        ok(
            &mac,
            &[
                "project",
                "add",
                "work",
                "--backend",
                "remote",
                "--url",
                &server.url,
                "--token",
                TOKEN,
            ],
        );
        // Remote config mutation on configured server must be refused.
        let remote_refused = fail(
            &mac,
            &["project", "priority", "add", "max", "--before", "high"],
        );
        assert!(
            remote_refused.contains("own machine") || remote_refused.contains("configured"),
            "{remote_refused}"
        );

        // Configure on the server machine, then use from remote client.
        ok(
            &studio,
            &["project", "priority", "add", "max", "--before", "high"],
        );
        ok(&mac, &["add", "Normal remote"]);
        ok(&mac, &["add", "Top remote", "--priority", "max"]);

        let listed = ok(&mac, &["ls"]);
        let lines: Vec<&str> = listed.lines().collect();
        assert!(
            lines[0].contains("WRK-2") && lines[0].contains("max"),
            "{listed}"
        );
        let shown: Value = serde_json::from_str(&ok(&mac, &["show", "WRK-2", "--json"])).unwrap();
        assert_eq!(shown["task"]["priority"], "max");

        ok(&studio, &["project", "priority", "rename", "max", "urgent"]);
        let renamed: Value = serde_json::from_str(&ok(&mac, &["show", "WRK-2", "--json"])).unwrap();
        assert_eq!(renamed["task"]["priority"], "urgent");

        ok(
            &studio,
            &["project", "priority", "rm", "urgent", "--move-to", "high"],
        );
        let moved: Value = serde_json::from_str(&ok(&mac, &["show", "WRK-2", "--json"])).unwrap();
        assert_eq!(moved["task"]["priority"], "high");
    }
}

#[test]
fn transfer_refuses_incompatible_priority_and_accepts_override() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let src_store = dir.path().join("src");
    let dst_store = dir.path().join("dst");
    setup_local(&home, "src", "SRC", "markdown", &src_store);
    setup_local(&home, "dst", "DST", "markdown", &dst_store);
    ok(&home, &["project", "use", "src"]);
    ok(
        &home,
        &["project", "priority", "add", "max", "--before", "high"],
    );
    ok(&home, &["add", "Carry comments", "--priority", "max"]);

    // Add unmanaged frontmatter key and comment to verify raw splicing.
    let src_file = src_store.join("carry-comments.md");
    let text = std::fs::read_to_string(&src_file).unwrap().replace(
        "priority: max\n",
        "# keep this comment\ncustom_raw: 42\npriority: max\n",
    );
    std::fs::write(&src_file, text).unwrap();

    // Without --priority: refused naming target values.
    let preview_out = cadet(&home)
        .args(["transfer", "SRC-1", "--to", "dst", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(!preview_out.status.success());
    let preview_json: Value = serde_json::from_slice(&preview_out.stdout).unwrap();
    assert_eq!(preview_json["ready"], false);
    let prio_err = preview_json["tasks"][0]["priority_error"].as_str().unwrap();
    assert!(prio_err.contains("high, normal, low"), "{prio_err}");

    let err = fail(&home, &["transfer", "SRC-1", "--to", "dst"]);
    assert!(err.contains("cannot transfer"), "{err}");

    // Dry run with --priority high.
    let ok_preview = ok(
        &home,
        &[
            "transfer",
            "SRC-1",
            "--to",
            "dst",
            "--priority",
            "HIGH",
            "--dry-run",
            "--json",
        ],
    );
    let ok_json: Value = serde_json::from_str(&ok_preview).unwrap();
    assert_eq!(ok_json["ready"], true);
    assert_eq!(ok_json["tasks"][0]["priority"], "high");
    assert_eq!(ok_json["tasks"][0]["priority_from"], "max");

    // Actual transfer with --priority high.
    let moved = ok(
        &home,
        &["transfer", "SRC-1", "--to", "dst", "--priority", "high"],
    );
    assert!(moved.contains("priority: max -> high"), "{moved}");
    let dst_file = dst_store.join("carry-comments.md");
    let dst_text = std::fs::read_to_string(&dst_file).unwrap();
    assert!(dst_text.contains("# keep this comment"), "{dst_text}");
    assert!(dst_text.contains("custom_raw: 42"), "{dst_text}");
    assert!(dst_text.contains("priority: high"), "{dst_text}");
    assert!(!dst_text.contains("priority: max"), "{dst_text}");

    // Unfinished transfer intent remembers priority_override and refuses a conflicting --priority on resume.
    ok(&home, &["add", "Resume priority task", "--priority", "max"]);
    let show_res: Value = serde_json::from_str(&ok(&home, &["show", "SRC-2", "--json"])).unwrap();
    let uid2 = show_res["task"]["uid"].as_str().unwrap().to_string();
    let intent_dir = home.join("transfers");
    std::fs::create_dir_all(&intent_dir).unwrap();
    let intent = cadet_app::OpenTransfer {
        version: 1,
        uid: uid2.clone(),
        source_project: "src".into(),
        source_key: "SRC-2".into(),
        source_revision: "rev".into(),
        target_project: "dst".into(),
        target_is_remote: false,
        reserved_key: None,
        target_key: None,
        target_written_revision: None,
        target_written_text_hash: None,
        target_committed: false,
        with_sub_tasks: false,
        source_path: None,
        source_text_hash: None,
        source_text: None,
        dropped_frontmatter_keys: Vec::new(),
        stage: cadet_app::TransferStage::Started,
        state_override: None,
        priority_override: Some("high".into()),
        drop_fields: false,
        dropped_fields: Vec::new(),
        state_mapped_from: None,
        priority_mapped_from: Some("max".into()),
        batch_uids: Vec::new(),
        target_task: None,
        created_at: "2026-12-26T00:00:00Z".into(),
    };
    cadet_app::save_open_transfer(&intent_dir, &intent).unwrap();

    let mismatch = fail(
        &home,
        &["transfer", "SRC-2", "--to", "dst", "--priority", "low"],
    );
    assert!(mismatch.contains("--priority"), "{mismatch}");

    let resumed = ok(&home, &["transfer", "SRC-2", "--to", "dst"]);
    assert!(resumed.contains("priority: max -> high"), "{resumed}");
    let dst2: Value = serde_json::from_str(&ok(&home, &["show", "DST-2", "--json"])).unwrap();
    assert_eq!(dst2["task"]["priority"], "high");
}

#[test]
fn old_client_against_new_server_preserves_custom_priority_and_refuses_undeclared_legacy() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("server.db");
    let storage = Arc::new(SqliteStorage::open(&db, 86_400).unwrap());
    let server = TestServer::start_storage(storage);
    let home = dir.path().join("client");

    ok(
        &home,
        &[
            "project",
            "add",
            "rem",
            "--backend",
            "remote",
            "--url",
            &server.url,
            "--token",
            TOKEN,
            "--prefix",
            "REM",
        ],
    );
    ok(
        &home,
        &["project", "priority", "add", "max", "--before", "high"],
    );
    ok(&home, &["add", "Keep custom", "--priority", "max"]);
    let show: Value = serde_json::from_str(&ok(&home, &["show", "REM-1", "--json"])).unwrap();
    let uid = show["task"]["uid"].as_str().unwrap().to_string();

    // Verify wire shape sent to old clients: legacy priority + priority_name.
    let get_resp: Value = ureq::get(&format!("{}/v1/projects/rem/tasks/{uid}", server.url))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .call()
        .unwrap()
        .body_mut()
        .read_json()
        .unwrap();
    assert_eq!(get_resp["task"]["priority"], "high");
    assert_eq!(get_resp["task"]["priority_name"], "max");

    // Compute the exact legacy revision an older client would compute (seeing priority: "high").
    let task_for_legacy = Task {
        uid: TaskUid::parse(&uid).unwrap(),
        key: TaskKey::parse("REM-1").unwrap(),
        title: "Keep custom".into(),
        state: "todo".into(),
        created: show["task"]["created"].as_str().unwrap().parse().unwrap(),
        updated: show["task"]["updated"].as_str().unwrap().parse().unwrap(),
        due: None,
        priority: Priority::from("max"),
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: Default::default(),
        body: String::new(),
    };
    let cfg_priorities = cadet_core::Priorities {
        values: vec!["max".into(), "high".into(), "normal".into(), "low".into()],
        default: "normal".into(),
    };
    let old_rev = legacy_revision(&task_for_legacy, &cfg_priorities);

    // Literal old-client wire JSON (no priority_name, no set field) editing title only.
    let old_put_body = json!({
        "task": {
            "uid": uid,
            "key": "REM-1",
            "title": "Edited by old client",
            "state": "todo",
            "created": show["task"]["created"].as_str().unwrap(),
            "updated": "2026-12-26T12:00:00Z",
            "due": null,
            "priority": "high",
            "tags": [],
            "renumbered_from": null,
            "possible_duplicate_of": null,
            "depends_on": [],
            "fields": {},
            "body": ""
        },
        "expected_revision": old_rev.as_str(),
        "operation": "edit"
    });
    let put_resp = ureq::put(&format!("{}/v1/projects/rem/tasks/{uid}", server.url))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .send_json(old_put_body)
        .unwrap();
    assert_eq!(put_resp.status(), 200);

    let after_old_edit: Value =
        serde_json::from_str(&ok(&home, &["show", "REM-1", "--json"])).unwrap();
    assert_eq!(after_old_edit["task"]["title"], "Edited by old client");
    assert_eq!(
        after_old_edit["task"]["priority"], "max",
        "old client title edit must preserve real priority"
    );

    // Project whose priorities do not contain high/normal/low: old client setting "low" is refused.
    let studio = dir.path().join("studio");
    let custom_store = dir.path().join("p0proj");
    setup_local(&studio, "p0proj", "PZERO", "markdown", &custom_store);
    let p0_toml = custom_store.join("project.toml");
    let mut p0_text = std::fs::read_to_string(&p0_toml).unwrap();
    p0_text.push_str("\n[priorities]\nvalues = [\"p0\", \"p1\", \"p2\"]\ndefault = \"p1\"\n");
    std::fs::write(&p0_toml, p0_text).unwrap();
    ok(&studio, &["add", "Custom scale task"]);
    let p0_show: Value =
        serde_json::from_str(&ok(&studio, &["show", "PZERO-1", "--json"])).unwrap();
    let p0_uid = p0_show["task"]["uid"].as_str().unwrap().to_string();

    let cfg_storage =
        Arc::new(ConfiguredStorage::open(studio.clone(), Some(&["p0proj".into()])).unwrap());
    let cfg_server = TestServer::start_storage(cfg_storage);
    let p0_task = Task {
        uid: TaskUid::parse(&p0_uid).unwrap(),
        key: TaskKey::parse("PZERO-1").unwrap(),
        title: "Custom scale task".into(),
        state: "todo".into(),
        created: p0_show["task"]["created"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        updated: p0_show["task"]["updated"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        due: None,
        priority: Priority::from("p1"),
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: Default::default(),
        body: String::new(),
    };
    let p0_priorities = cadet_core::Priorities {
        values: vec!["p0".into(), "p1".into(), "p2".into()],
        default: "p1".into(),
    };
    let p0_old_rev = legacy_revision(&p0_task, &p0_priorities);

    let bad_old_put = json!({
        "task": {
            "uid": p0_uid,
            "key": "PZERO-1",
            "title": "Custom scale task",
            "state": "todo",
            "created": p0_show["task"]["created"].as_str().unwrap(),
            "updated": "2026-12-26T12:00:00Z",
            "due": null,
            "priority": "low",
            "tags": [],
            "renumbered_from": null,
            "possible_duplicate_of": null,
            "depends_on": [],
            "fields": {},
            "body": ""
        },
        "expected_revision": p0_old_rev.as_str(),
        "operation": "edit"
    });
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut bad_resp = agent
        .put(&format!(
            "{}/v1/projects/p0proj/tasks/{p0_uid}",
            cfg_server.url
        ))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .send_json(bad_old_put)
        .unwrap();
    assert_eq!(bad_resp.status(), 400);
    let body_text = bad_resp.body_mut().read_to_string().unwrap();
    assert!(body_text.contains("p0, p1, p2"), "{body_text}");
    let still_p1: Value =
        serde_json::from_str(&ok(&studio, &["show", "PZERO-1", "--json"])).unwrap();
    assert_eq!(still_p1["task"]["priority"], "p1");
}

#[derive(Clone, Default)]
struct OldServerCounters {
    next_key_calls: Arc<AtomicUsize>,
    put_task_calls: Arc<AtomicUsize>,
    put_config_calls: Arc<AtomicUsize>,
    put_bodies: Arc<Mutex<Vec<Value>>>,
}

const OLD_SERVER_CONFIG: &str = r#"[project]
id = "old"
name = "Old"
prefix = "OLD"

[tasks]
match = "frontmatter"

[workflow]
states = ["todo", "done"]
initial = "todo"
terminal = ["done"]
"#;

#[test]
fn new_client_against_old_server_works_for_three_and_refuses_custom_before_writing() {
    let counters = OldServerCounters::default();
    let router = Router::new()
        .route(
            "/v1/projects",
            post(|| async {
                (
                    StatusCode::CREATED,
                    [("content-type", "application/json")],
                    json!({
                        "id": "old",
                        "config_toml": OLD_SERVER_CONFIG,
                        "config_version": 1,
                        "change_seq": 0
                    })
                    .to_string(),
                )
            }),
        )
        .route(
            "/v1/projects/old/config",
            get(|| async {
                // Literal old server JSON: no `supports_custom_priorities` field.
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    json!({
                        "version": 1,
                        "config_toml": OLD_SERVER_CONFIG,
                        "supports_transfer": true
                    })
                    .to_string(),
                )
            })
            .put(|State(c): State<OldServerCounters>| async move {
                c.put_config_calls.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }),
        )
        .route(
            "/v1/projects/old/scan",
            get(|| async {
                // Literal old server scan JSON: no `priority_name` field.
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    json!({
                        "kind": "snapshot",
                        "complete": true,
                        "cursor": "ep:1",
                        "tasks": [{
                            "uid": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                            "key": "OLD-1",
                            "title": "Existing old task",
                            "state": "todo",
                            "created": "2026-01-01T00:00:00Z",
                            "updated": "2026-01-01T00:00:00Z",
                            "due": null,
                            "priority": "high",
                            "tags": [],
                            "renumbered_from": null,
                            "possible_duplicate_of": null,
                            "depends_on": [],
                            "fields": {},
                            "body": ""
                        }]
                    })
                    .to_string(),
                )
            }),
        )
        .route(
            "/v1/projects/old/next-key",
            post(|State(c): State<OldServerCounters>| async move {
                c.next_key_calls.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    json!({ "number": 2 }).to_string(),
                )
            }),
        )
        .route(
            "/v1/projects/old/tasks/{uid}",
            put(
                |State(c): State<OldServerCounters>, body: String| async move {
                    c.put_task_calls.fetch_add(1, Ordering::SeqCst);
                    if let Ok(val) = serde_json::from_str::<Value>(&body) {
                        c.put_bodies.lock().unwrap().push(val);
                    }
                    (
                        StatusCode::OK,
                        [("content-type", "application/json")],
                        json!({
                            "revision": "rev",
                            "seq": 2
                        })
                        .to_string(),
                    )
                },
            ),
        )
        .with_state(counters.clone());

    let server = TestServer::start(router);
    let backend = RemoteBackend::new(&server.url, "old", TOKEN).unwrap();

    // Reading config and scanning from old server work cleanly.
    let cfg = backend.load_project().unwrap();
    assert_eq!(cfg.prefix, "OLD");
    assert!(!backend.supports_custom_priorities().unwrap());
    let scanned = backend.scan(None).unwrap();
    match scanned {
        cadet_core::ChangeSet::Snapshot { tasks, .. } => {
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks.values().next().unwrap().priority, Priority::High);
        }
        other => panic!("expected snapshot, got {other:?}"),
    }

    // Writing a custom priority config to old server refuses BEFORE PUT /config.
    let custom_toml = format!(
        "{OLD_SERVER_CONFIG}\n[priorities]\nvalues = [\"max\", \"high\", \"normal\", \"low\"]\ndefault = \"normal\"\n"
    );
    let cfg_err = backend
        .save_project_toml(&custom_toml, Some(1))
        .unwrap_err();
    assert!(
        cfg_err.to_string().contains("update `cadet-server`"),
        "{cfg_err}"
    );
    assert_eq!(counters.put_config_calls.load(Ordering::SeqCst), 0);

    // Cold client (and freshly created project) refuse custom priority BEFORE any write.
    let custom_task = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("OLD", 2),
        title: "Custom on old server".into(),
        state: "todo".into(),
        created: jiff::Timestamp::UNIX_EPOCH,
        updated: jiff::Timestamp::UNIX_EPOCH,
        due: None,
        priority: Priority::from("max"),
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: Default::default(),
        body: String::new(),
    };
    let cold_backend = RemoteBackend::new(&server.url, "old", TOKEN).unwrap();
    let cold_err = cold_backend
        .put(custom_task.clone(), None, Default::default())
        .unwrap_err();
    assert!(
        cold_err.to_string().contains("update `cadet-server`"),
        "{cold_err}"
    );

    let after_create = RemoteBackend::new(&server.url, "old", TOKEN).unwrap();
    after_create.create_project(OLD_SERVER_CONFIG).unwrap();
    let create_err = after_create
        .put(custom_task, None, Default::default())
        .unwrap_err();
    assert!(
        create_err.to_string().contains("update `cadet-server`"),
        "{create_err}"
    );
    assert_eq!(counters.next_key_calls.load(Ordering::SeqCst), 0);
    assert_eq!(counters.put_task_calls.load(Ordering::SeqCst), 0);

    // Transferring a custom-priority task to an old server refuses before writing an intent or allocating a key.
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let src_store = dir.path().join("src");
    setup_local(&home, "src", "SRC", "markdown", &src_store);
    ok(
        &home,
        &[
            "--project",
            "src",
            "project",
            "priority",
            "add",
            "max",
            "--before",
            "high",
        ],
    );
    // Old server declares only high/normal/low; simulate an old server whose config was edited externally to list `max`.
    let old_custom_router = Router::new()
        .route(
            "/v1/projects/oldc/config",
            get({
                let custom_toml = custom_toml.replace("id = \"old\"", "id = \"oldc\"");
                move || {
                    let custom_toml = custom_toml.clone();
                    async move {
                        (
                            StatusCode::OK,
                            [("content-type", "application/json")],
                            json!({
                                "version": 1,
                                "config_toml": custom_toml,
                                "supports_transfer": true
                            })
                            .to_string(),
                        )
                    }
                }
            }),
        )
        .route(
            "/v1/projects/oldc/scan",
            get(|| async {
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    json!({
                        "kind": "snapshot",
                        "complete": true,
                        "cursor": "ep:1",
                        "tasks": []
                    })
                    .to_string(),
                )
            }),
        )
        .route(
            "/v1/projects/oldc/next-key",
            post(|State(c): State<OldServerCounters>| async move {
                c.next_key_calls.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }),
        )
        .route(
            "/v1/projects/oldc/tasks/{uid}",
            put(|State(c): State<OldServerCounters>| async move {
                c.put_task_calls.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }),
        )
        .with_state(counters.clone());
    let old_custom_server = TestServer::start(old_custom_router);
    ok(
        &home,
        &[
            "project",
            "add",
            "oldc",
            "--backend",
            "remote",
            "--url",
            &old_custom_server.url,
            "--token",
            TOKEN,
        ],
    );
    ok(
        &home,
        &["--project", "src", "add", "Max task", "--priority", "max"],
    );
    let transfer_err = fail(&home, &["transfer", "SRC-1", "--to", "oldc"]);
    assert!(
        transfer_err.contains("update `cadet-server`"),
        "{transfer_err}"
    );
    assert_eq!(counters.next_key_calls.load(Ordering::SeqCst), 0);
    assert_eq!(counters.put_task_calls.load(Ordering::SeqCst), 0);
    let (open_intents, malformed) =
        cadet_app::load_all_open_transfers(&home.join("transfers")).unwrap();
    assert!(
        open_intents.is_empty() && malformed.is_empty(),
        "refused transfer to old server must not leave an open intent: {open_intents:?} / {malformed:?}"
    );

    // Writing one of the three legacy values works normally and omits `priority_name` on the wire.
    let normal_task = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("OLD", 2),
        title: "Normal on old server".into(),
        state: "todo".into(),
        created: jiff::Timestamp::UNIX_EPOCH,
        updated: jiff::Timestamp::UNIX_EPOCH,
        due: None,
        priority: Priority::High,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: Default::default(),
        body: String::new(),
    };
    backend.put(normal_task, None, Default::default()).unwrap();
    assert_eq!(counters.put_task_calls.load(Ordering::SeqCst), 1);
    let sent = counters.put_bodies.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["task"]["priority"], "high");
    assert!(
        sent[0]["task"].get("priority_name").is_none(),
        "old server PUT must omit priority_name: {}",
        sent[0]
    );
}

#[test]
fn configured_server_snapshot_hash_advances_when_priority_changes_within_same_legacy_bucket() {
    let dir = TempDir::new().unwrap();
    let studio = dir.path().join("studio");
    let store = dir.path().join("work");
    setup_local(&studio, "work", "WRK", "markdown", &store);
    ok(
        &studio,
        &["project", "priority", "add", "max", "--before", "high"],
    );
    ok(&studio, &["add", "Promote me", "--priority", "high"]);

    let storage =
        Arc::new(ConfiguredStorage::open(studio.clone(), Some(&["work".into()])).unwrap());
    let server = TestServer::start_storage(storage);
    let auth = format!("Bearer {TOKEN}");

    let scan1: Value = ureq::get(&format!("{}/v1/projects/work/scan", server.url))
        .header("Authorization", &auth)
        .call()
        .unwrap()
        .body_mut()
        .read_json()
        .unwrap();
    let cursor1 = scan1["cursor"].as_str().unwrap().to_string();

    // Edit only `priority:` in the file without touching `updated:` so snapshot_hash can only change via priority_name.
    let task_file = store.join("promote-me.md");
    let updated_text = std::fs::read_to_string(&task_file)
        .unwrap()
        .replace("priority: high\n", "priority: max\n");
    std::fs::write(&task_file, updated_text).unwrap();

    let scan2: Value = ureq::get(&format!("{}/v1/projects/work/scan", server.url))
        .header("Authorization", &auth)
        .call()
        .unwrap()
        .body_mut()
        .read_json()
        .unwrap();
    let cursor2 = scan2["cursor"].as_str().unwrap().to_string();
    assert_ne!(
        cursor1, cursor2,
        "changing priority from high to max must advance snapshot cursor"
    );
    assert_eq!(scan2["tasks"][0]["priority"], "high");
    assert_eq!(scan2["tasks"][0]["priority_name"], "max");
}

#[test]
fn standalone_server_case_rename_legacy_renewal_undeclared_row_and_strict_delete() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("server.db");
    let storage = Arc::new(SqliteStorage::open(&db, 86_400).unwrap());
    let server = TestServer::start_storage(storage);
    let home = dir.path().join("client");

    ok(
        &home,
        &[
            "project",
            "add",
            "rem",
            "--backend",
            "remote",
            "--url",
            &server.url,
            "--token",
            TOKEN,
            "--prefix",
            "REM",
        ],
    );
    ok(
        &home,
        &["project", "priority", "add", "max", "--before", "high"],
    );
    ok(&home, &["add", "High item", "--priority", "high"]);
    ok(&home, &["add", "Max item", "--priority", "max"]);
    ok(&home, &["add", "Ghost item", "--priority", "normal"]);

    let show_high: Value = serde_json::from_str(&ok(&home, &["show", "REM-1", "--json"])).unwrap();
    let uid_high = show_high["task"]["uid"].as_str().unwrap().to_string();
    let show_max: Value = serde_json::from_str(&ok(&home, &["show", "REM-2", "--json"])).unwrap();
    let uid_max = show_max["task"]["uid"].as_str().unwrap().to_string();
    let show_ghost: Value = serde_json::from_str(&ok(&home, &["show", "REM-3", "--json"])).unwrap();
    let uid_ghost = show_ghost["task"]["uid"].as_str().unwrap().to_string();

    // Inject an undeclared stored priority row in SQLite for REM-3.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE tasks SET priority = 0 WHERE project_id = 'rem' AND uid = ?1",
            rusqlite::params![uid_ghost],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task_priorities (project_id, uid, priority_name, legacy_priority)
             VALUES ('rem', ?1, 'ghost', 0)",
            rusqlite::params![uid_ghost],
        )
        .unwrap();
    }

    // Undeclared row reads as project default (`normal`), survives title edit and default rename untouched, and does not block config updates.
    let ghost_read: Value = serde_json::from_str(&ok(&home, &["show", "REM-3", "--json"])).unwrap();
    assert_eq!(ghost_read["task"]["priority"], "normal");
    ok(&home, &["set", "REM-3", "title=Ghost renamed"]);
    ok(
        &home,
        &["project", "priority", "rename", "normal", "medium"],
    );
    let ghost_after_default_rename: Value =
        serde_json::from_str(&ok(&home, &["show", "REM-3", "--json"])).unwrap();
    assert_eq!(ghost_after_default_rename["task"]["priority"], "medium");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let (legacy, name, side_legacy): (i64, String, i64) = conn
            .query_row(
                "SELECT t.priority, tp.priority_name, tp.legacy_priority FROM tasks t
                 JOIN task_priorities tp ON tp.project_id = t.project_id AND tp.uid = t.uid
                 WHERE t.project_id = 'rem' AND t.uid = ?1",
                rusqlite::params![uid_ghost],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((legacy, name.as_str(), side_legacy), (0, "ghost", 0));
    }

    // Case-only rename (`high` -> `High`) while tasks hold `high` succeeds atomically on standalone server.
    ok(&home, &["project", "priority", "rename", "high", "High"]);
    let high_after: Value = serde_json::from_str(&ok(&home, &["show", "REM-1", "--json"])).unwrap();
    assert_eq!(high_after["task"]["priority"], "High");

    // Changing default to `High` renews stored legacy ints immediately in SQLite (`High` becomes default => legacy 1, `max` stays 0, `ghost` stays untouched).
    ok(&home, &["project", "priority", "set-default", "High"]);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let row_of = |uid: &str| -> (i64, Option<String>, Option<i64>) {
            conn.query_row(
                "SELECT t.priority, tp.priority_name, tp.legacy_priority
                 FROM tasks t
                 LEFT JOIN task_priorities tp ON tp.project_id = t.project_id AND tp.uid = t.uid
                 WHERE t.project_id = 'rem' AND t.uid = ?1",
                rusqlite::params![uid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };
        assert_eq!(row_of(&uid_high), (1, Some("High".into()), Some(1)));
        assert_eq!(row_of(&uid_max), (0, Some("max".into()), Some(0)));
        assert_eq!(row_of(&uid_ghost), (0, Some("ghost".into()), Some(0)));
    }

    // Explicitly setting priority on REM-3 replaces `ghost`.
    ok(&home, &["set", "REM-3", "priority=High"]);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let row: (i64, Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT t.priority, tp.priority_name, tp.legacy_priority
                 FROM tasks t
                 LEFT JOIN task_priorities tp ON tp.project_id = t.project_id AND tp.uid = t.uid
                 WHERE t.project_id = 'rem' AND t.uid = ?1",
                rusqlite::params![uid_ghost],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (1, Some("High".into()), Some(1)));
    }

    // Strict DELETE rejects stale legacy_revision; legacy DELETE (without strict_revision) still accepts it.
    let max_now: Value = serde_json::from_str(&ok(&home, &["show", "REM-2", "--json"])).unwrap();
    let max_task = Task {
        uid: TaskUid::parse(&uid_max).unwrap(),
        key: TaskKey::parse("REM-2").unwrap(),
        title: max_now["task"]["title"].as_str().unwrap().into(),
        state: max_now["task"]["state"].as_str().unwrap().into(),
        created: max_now["task"]["created"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        updated: max_now["task"]["updated"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        due: None,
        priority: Priority::from("max"),
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: Default::default(),
        body: String::new(),
    };
    let live_priorities = cadet_core::Priorities {
        values: vec!["max".into(), "High".into(), "medium".into(), "low".into()],
        default: "High".into(),
    };
    let max_legacy_rev = legacy_revision(&max_task, &live_priorities);
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let strict_resp = agent
        .delete(&format!(
            "{}/v1/projects/rem/tasks/{uid_max}?expected_revision={}&strict_revision=true",
            server.url,
            max_legacy_rev.as_str()
        ))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .call()
        .unwrap();
    assert_eq!(
        strict_resp.status(),
        409,
        "strict DELETE must reject legacy_revision"
    );

    let legacy_resp = agent
        .delete(&format!(
            "{}/v1/projects/rem/tasks/{uid_max}?expected_revision={}",
            server.url,
            max_legacy_rev.as_str()
        ))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .call()
        .unwrap();
    assert_eq!(
        legacy_resp.status(),
        204,
        "legacy DELETE without strict_revision must accept legacy_revision"
    );
}

struct FaultyStorage {
    inner: SqliteStorage,
    fail_next_put_task: Arc<AtomicBool>,
    config_calls: Arc<AtomicUsize>,
    fail_config_on_call: Arc<AtomicUsize>,
}

impl Storage for FaultyStorage {
    fn supports_transfer(&self) -> bool {
        self.inner.supports_transfer()
    }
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
        let call = self.config_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let target = self.fail_config_on_call.load(Ordering::SeqCst);
        if target != 0 && call == target {
            return Box::pin(async {
                Err(StorageError::Unavailable(
                    "injected config write failure".into(),
                ))
            });
        }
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
    fn get_task_with_priorities(
        &self,
        project_id: &str,
        uid: TaskUid,
    ) -> BoxFuture<'_, Result<Option<TaskWithPriorities>, StorageError>> {
        self.inner.get_task_with_priorities(project_id, uid)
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
        intent: WriteIntent,
    ) -> BoxFuture<'_, Result<(Revision, Written), StorageError>> {
        if self.fail_next_put_task.swap(false, Ordering::SeqCst) {
            return Box::pin(async {
                Err(StorageError::Conflict("injected task move failure".into()))
            });
        }
        self.inner.put_task(project_id, task, expected, intent)
    }
    fn delete_task(
        &self,
        project_id: &str,
        uid: TaskUid,
        expected: Option<Revision>,
        command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        self.inner.delete_task(project_id, uid, expected, command)
    }
    fn delete_task_with_key(
        &self,
        project_id: &str,
        uid: TaskUid,
        expected: Option<Revision>,
        expected_key: Option<TaskKey>,
        strict_revision: bool,
        parent_aware: bool,
        command: Option<TaskUid>,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        self.inner.delete_task_with_key(
            project_id,
            uid,
            expected,
            expected_key,
            strict_revision,
            parent_aware,
            command,
        )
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

#[test]
fn interrupted_rename_recovery_works_for_default_and_non_default() {
    for (is_default, from, to, expected_ls) in [
        (false, "high", "urgent", "urgent\nnormal  (default)\nlow\n"),
        (true, "normal", "medium", "high\nmedium  (default)\nlow\n"),
    ] {
        for fail_on_narrow in [false, true] {
            let dir = TempDir::new().unwrap();
            let db = dir.path().join("server.db");
            let fail_put = Arc::new(AtomicBool::new(false));
            let config_calls = Arc::new(AtomicUsize::new(0));
            let fail_config = Arc::new(AtomicUsize::new(0));
            let storage = Arc::new(FaultyStorage {
                inner: SqliteStorage::open(&db, 86_400).unwrap(),
                fail_next_put_task: Arc::clone(&fail_put),
                config_calls: Arc::clone(&config_calls),
                fail_config_on_call: Arc::clone(&fail_config),
            });
            let server = TestServer::start_storage(storage);
            let home = dir.path().join("client");
            ok(
                &home,
                &[
                    "project",
                    "add",
                    "rem",
                    "--backend",
                    "remote",
                    "--url",
                    &server.url,
                    "--token",
                    TOKEN,
                    "--prefix",
                    "REM",
                ],
            );
            ok(&home, &["add", "Held task", "--priority", from]);

            config_calls.store(0, Ordering::SeqCst);
            if fail_on_narrow {
                fail_config.store(2, Ordering::SeqCst);
            } else {
                fail_put.store(true, Ordering::SeqCst);
            }

            let err = fail(&home, &["project", "priority", "rename", from, to]);
            if fail_on_narrow {
                assert!(err.contains("injected config write failure"), "{err}");
                assert_eq!(config_calls.load(Ordering::SeqCst), 2);
                let mid: Value =
                    serde_json::from_str(&ok(&home, &["show", "REM-1", "--json"])).unwrap();
                assert_eq!(mid["task"]["priority"], to);
            } else {
                assert!(err.contains("injected task move failure"), "{err}");
                assert!(!fail_put.load(Ordering::SeqCst));
                let mid: Value =
                    serde_json::from_str(&ok(&home, &["show", "REM-1", "--json"])).unwrap();
                assert_eq!(mid["task"]["priority"], from);
            }
            if is_default {
                let expected_advice = format!(
                    "finish with `cadet project priority set-default {to}` and `cadet project priority rm {from} --move-to {to}`"
                );
                assert!(
                    err.contains(&expected_advice),
                    "fail_on_narrow={fail_on_narrow}: {err}"
                );
                fail_config.store(0, Ordering::SeqCst);
                ok(&home, &["project", "priority", "set-default", to]);
                ok(&home, &["project", "priority", "rm", from, "--move-to", to]);
            } else {
                let expected_advice =
                    format!("finish with `cadet project priority rm {from} --move-to {to}`");
                assert!(
                    err.contains(&expected_advice),
                    "fail_on_narrow={fail_on_narrow}: {err}"
                );
                fail_config.store(0, Ordering::SeqCst);
                ok(&home, &["project", "priority", "rm", from, "--move-to", to]);
            }

            assert_eq!(ok(&home, &["project", "priority", "ls"]), expected_ls);
            let shown: Value =
                serde_json::from_str(&ok(&home, &["show", "REM-1", "--json"])).unwrap();
            assert_eq!(shown["task"]["priority"], to);
        }
    }
}

#[test]
fn rename_default_preserves_missing_and_unknown_markdown_lines_and_updates_case_variants() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let store = dir.path().join("notes");
    setup_local(&home, "work", "WRK", "markdown", &store);

    ok(&home, &["add", "No priority line"]);
    ok(&home, &["add", "Unknown priority line"]);
    ok(&home, &["add", "Capitalized normal line"]);
    ok(&home, &["add", "Exact normal line"]);

    let no_line_path = store.join("no-priority-line.md");
    let unknown_path = store.join("unknown-priority-line.md");
    let cap_path = store.join("capitalized-normal-line.md");
    let exact_path = store.join("exact-normal-line.md");

    let no_line_bytes = std::fs::read_to_string(&no_line_path)
        .unwrap()
        .replace("priority: normal\n", "");
    std::fs::write(&no_line_path, &no_line_bytes).unwrap();

    let unknown_bytes = std::fs::read_to_string(&unknown_path)
        .unwrap()
        .replace("priority: normal\n", "priority: foo\n");
    std::fs::write(&unknown_path, &unknown_bytes).unwrap();

    let cap_bytes = std::fs::read_to_string(&cap_path)
        .unwrap()
        .replace("priority: normal\n", "priority: Normal\n");
    std::fs::write(&cap_path, &cap_bytes).unwrap();

    ok(
        &home,
        &["project", "priority", "rename", "normal", "medium"],
    );

    assert_eq!(
        std::fs::read_to_string(&no_line_path).unwrap(),
        no_line_bytes,
        "file without priority line must stay byte-for-byte unchanged"
    );
    assert_eq!(
        std::fs::read_to_string(&unknown_path).unwrap(),
        unknown_bytes,
        "file with unknown priority line must stay byte-for-byte unchanged"
    );
    assert!(
        std::fs::read_to_string(&cap_path)
            .unwrap()
            .contains("priority: medium\n"),
        "file with `priority: Normal` must be updated to `priority: medium`"
    );
    assert!(
        std::fs::read_to_string(&exact_path)
            .unwrap()
            .contains("priority: medium\n"),
        "file with `priority: normal` must be updated to `priority: medium`"
    );

    for key in ["WRK-1", "WRK-2", "WRK-3", "WRK-4"] {
        let shown: Value = serde_json::from_str(&ok(&home, &["show", key, "--json"])).unwrap();
        assert_eq!(shown["task"]["priority"], "medium", "{key}");
    }
}

#[test]
fn unicode_priorities_and_case_variant_markdown_transfer_to_local_db() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let md_store = dir.path().join("md");
    let db_store = dir.path().join("dst.db");
    setup_local(&home, "md", "MD", "markdown", &md_store);
    setup_local(&home, "dst", "DST", "local-db", &db_store);
    ok(&home, &["project", "use", "md"]);

    ok(
        &home,
        &["project", "priority", "add", "Höchste", "--before", "high"],
    );
    ok(&home, &["add", "Unicode prio", "--priority", "HÖCHSTE"]);
    let filtered: Value =
        serde_json::from_str(&ok(&home, &["ls", "--priority", "höchste", "--json"])).unwrap();
    assert_eq!(filtered["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["tasks"][0]["priority"], "Höchste");

    ok(&home, &["project", "priority", "rename", "HÖCHSTE", "hoch"]);
    ok(
        &home,
        &["project", "priority", "rm", "HOCH", "--move-to", "high"],
    );
    let moved: Value = serde_json::from_str(&ok(&home, &["show", "MD-1", "--json"])).unwrap();
    assert_eq!(moved["task"]["priority"], "high");

    // Markdown file with `priority: HIGH` (case variant of declared `high`) transfers cleanly to local-db without extras.
    let md_file = md_store.join("unicode-prio.md");
    let upper = std::fs::read_to_string(&md_file)
        .unwrap()
        .replace("priority: high\n", "priority: HIGH\n");
    std::fs::write(&md_file, upper).unwrap();

    let preview: Value = serde_json::from_str(&ok(
        &home,
        &["transfer", "MD-1", "--to", "dst", "--dry-run", "--json"],
    ))
    .unwrap();
    assert_eq!(preview["ready"], true, "{preview}");
    assert!(
        preview["tasks"][0].get("dropped_fields").is_none(),
        "case-variant priority must not be flagged as a dropped extra: {preview}"
    );
    ok(&home, &["transfer", "MD-1", "--to", "dst"]);
    let dst_task: Value = serde_json::from_str(&ok(&home, &["show", "DST-1", "--json"])).unwrap();
    assert_eq!(dst_task["task"]["priority"], "high");
}

#[test]
fn undo_refuses_removed_or_renamed_priority_allows_force_and_allows_unchanged_undeclared() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let store = dir.path().join("md");
    setup_local(&home, "work", "WRK", "markdown", &store);
    ok(&home, &["project", "use", "work"]);
    ok(
        &home,
        &["project", "priority", "add", "max", "--before", "high"],
    );

    ok(&home, &["add", "First top", "--priority", "max"]);
    ok(&home, &["add", "Second top", "--priority", "max"]);
    ok(&home, &["add", "No priority line"]);
    ok(&home, &["add", "Foreign priority"]);

    // Strip priority line from WRK-3 and write an undeclared value on WRK-4; neither may block undoing unrelated edits.
    let p3 = store.join("no-priority-line.md");
    let raw3 = std::fs::read_to_string(&p3).unwrap();
    let without_prio: String = raw3
        .lines()
        .filter(|l| !l.starts_with("priority:"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(&p3, without_prio).unwrap();

    let p4 = store.join("foreign-priority.md");
    let raw4 = std::fs::read_to_string(&p4)
        .unwrap()
        .replace("priority: normal\n", "priority: urgent\n");
    std::fs::write(&p4, raw4).unwrap();

    let undo_clean = |home: &Path| {
        let prompt = fail(home, &["undo"]);
        assert!(
            prompt.contains("`cadet undo --op "),
            "expected clean undo prompt without refusal: {prompt}"
        );
        let op = prompt
            .split("`cadet undo --op ")
            .nth(1)
            .unwrap()
            .split(['`', ' '])
            .next()
            .unwrap()
            .to_string();
        assert!(
            !prompt.contains("--force"),
            "clean undo must not require --force: {prompt}"
        );
        ok(home, &["undo", "--op", &op]);
    };

    // Reconcile the hand edits, then make normal CLI edits so undo has a clean before/after commit.
    ok(&home, &["set", "WRK-3", "title=No priority line edited"]);
    undo_clean(&home);
    assert!(
        !std::fs::read_to_string(&p3)
            .unwrap()
            .contains("\npriority:"),
        "missing priority line must stay absent after undo"
    );

    ok(&home, &["set", "WRK-4", "title=Foreign priority edited"]);
    undo_clean(&home);
    let after4 = std::fs::read_to_string(&p4).unwrap();
    assert!(after4.contains("title: \"Foreign priority\"\n"), "{after4}");
    assert!(after4.contains("priority: urgent\n"), "{after4}");

    // Case variant of a declared priority (`MAX` when `max` is declared) counts as declared.
    let p1 = store.join("first-top.md");
    let upper1 = std::fs::read_to_string(&p1)
        .unwrap()
        .replace("priority: max\n", "priority: MAX\n");
    std::fs::write(&p1, upper1).unwrap();
    ok(&home, &["set", "WRK-1", "priority=high"]);
    undo_clean(&home);
    assert!(
        std::fs::read_to_string(&p1)
            .unwrap()
            .contains("priority: MAX\n")
    );
    ok(&home, &["set", "WRK-1", "priority=max"]);

    // 1. After `rename max top`, undo must refuse cleanly and leave files unchanged; `--force` goes through.
    ok(&home, &["project", "priority", "rename", "max", "top"]);
    let refused_rename = fail(&home, &["undo"]);
    assert!(
        refused_rename.contains(
            "undo would give WRK-1, WRK-2 the priority `max`, which this project does not have — nothing was changed"
        ),
        "{refused_rename}"
    );
    assert!(
        refused_rename.contains("cadet undo --op "),
        "{refused_rename}"
    );
    assert!(refused_rename.contains("--force"), "{refused_rename}");
    let p2 = store.join("second-top.md");
    assert!(
        std::fs::read_to_string(&p1)
            .unwrap()
            .contains("priority: top\n")
    );
    assert!(
        std::fs::read_to_string(&p2)
            .unwrap()
            .contains("priority: top\n")
    );

    let op_rename = refused_rename
        .split("cadet undo --op ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let refused_op_only = fail(&home, &["undo", "--op", &op_rename]);
    assert!(
        refused_op_only.contains("the priority `max`, which this project does not have"),
        "{refused_op_only}"
    );
    ok(&home, &["undo", "--op", &op_rename, "--force"]);
    assert!(
        std::fs::read_to_string(&p1)
            .unwrap()
            .contains("priority: max\n")
    );
    assert!(
        std::fs::read_to_string(&p2)
            .unwrap()
            .contains("priority: max\n")
    );

    // 2. After `rm top --move-to normal`, undo refuses; re-declaring `top` allows clean undo, and `--force` also works.
    ok(&home, &["set", "WRK-1", "priority=top"]);
    ok(
        &home,
        &["project", "priority", "rm", "top", "--move-to", "normal"],
    );
    let refused_rm = fail(&home, &["undo"]);
    assert!(
        refused_rm.contains(
            "undo would give WRK-1 the priority `top`, which this project does not have — nothing was changed"
        ),
        "{refused_rm}"
    );
    assert!(refused_rm.contains("--force"), "{refused_rm}");
    assert!(
        std::fs::read_to_string(&p1)
            .unwrap()
            .contains("priority: normal\n")
    );

    ok(
        &home,
        &["project", "priority", "add", "top", "--before", "high"],
    );
    undo_clean(&home);
    assert!(
        std::fs::read_to_string(&p1)
            .unwrap()
            .contains("priority: top\n")
    );

    ok(
        &home,
        &["project", "priority", "rm", "top", "--move-to", "normal"],
    );
    let refused_rm2 = fail(&home, &["undo"]);
    let op_rm2 = refused_rm2
        .split("cadet undo --op ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    ok(&home, &["undo", "--op", &op_rm2, "--force"]);
    assert!(
        std::fs::read_to_string(&p1)
            .unwrap()
            .contains("priority: top\n")
    );

    // 3. Empty `priority:` line counts as absent and does not block undoing a priority edit back to it.
    let empty_prio = std::fs::read_to_string(&p3)
        .unwrap()
        .replace("---\n\n", "priority:\n---\n\n");
    let empty_prio = if empty_prio.contains("priority:\n") {
        empty_prio
    } else {
        std::fs::read_to_string(&p3)
            .unwrap()
            .replacen("\n---\n", "\npriority:\n---\n", 1)
    };
    std::fs::write(&p3, empty_prio).unwrap();
    ok(&home, &["set", "WRK-3", "priority=high"]);
    undo_clean(&home);
    assert!(
        std::fs::read_to_string(&p3)
            .unwrap()
            .contains("priority:\n")
    );

    // 4. Undoing deletion of a task whose priority was removed since (`now = None`) also refuses.
    ok(
        &home,
        &[
            "project",
            "priority",
            "add",
            "urgent_only",
            "--before",
            "high",
        ],
    );
    ok(
        &home,
        &["add", "Deleted urgent", "--priority", "urgent_only"],
    );
    ok(&home, &["rm", "WRK-5"]);
    ok(&home, &["project", "priority", "rm", "urgent_only"]);
    let refused_del = fail(&home, &["undo"]);
    assert!(
        refused_del.contains(
            "undo would give WRK-5 the priority `urgent_only`, which this project does not have — nothing was changed"
        ),
        "{refused_del}"
    );
}
