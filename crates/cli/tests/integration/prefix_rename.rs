use crate::shared::{isolate, last_change};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_server::storage::sqlite::SqliteStorage;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, mpsc};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const TEST_TOKEN: &str = "prefix-rename-test-token";

struct Home {
    dir: tempfile::TempDir,
    root: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            root: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, project: Option<&str>, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cadet"));
        isolate(&mut cmd);
        cmd.env("CADET_HOME", self.dir.path())
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path())
            .env("PREFIX_TEST_TOKEN", TEST_TOKEN);
        if let Some(p) = project {
            cmd.args(["--project", p]);
        }
        cmd.args(args).output().unwrap()
    }

    fn ok(&self, project: Option<&str>, args: &[&str]) -> String {
        let out = self.run(project, args);
        assert!(
            out.status.success(),
            "{args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn fail(&self, project: Option<&str>, args: &[&str], needle: &str) -> String {
        let out = self.run(project, args);
        assert!(
            !out.status.success(),
            "{args:?} unexpectedly succeeded:\nstdout: {}",
            String::from_utf8_lossy(&out.stdout),
        );
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            stderr.contains(needle),
            "{args:?}: expected {needle:?} in stderr, got:\nstdout: {}\nstderr: {stderr}",
            String::from_utf8_lossy(&out.stdout),
        );
        stderr
    }

    fn add_markdown(&self, id: &str, prefix: &str) -> PathBuf {
        let path = self.root.path().join(id);
        self.ok(
            None,
            &[
                "project",
                "add",
                id,
                "--backend",
                "markdown",
                "--path",
                path.to_str().unwrap(),
                "--prefix",
                prefix,
            ],
        );
        path
    }

    fn add_local_db(&self, id: &str, prefix: &str) -> PathBuf {
        let path = self.root.path().join(format!("{id}.db"));
        self.ok(
            None,
            &[
                "project",
                "add",
                id,
                "--backend",
                "local-db",
                "--path",
                path.to_str().unwrap(),
                "--prefix",
                prefix,
            ],
        );
        path
    }

    fn show_json(&self, project: Option<&str>, key: &str) -> Value {
        let out = self.ok(project, &["show", key, "--json"]);
        serde_json::from_str::<Value>(&out).unwrap()
    }
}

struct LiveServer {
    base_url: String,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LiveServer {
    fn start(storage: Arc<dyn cadet_server::storage::Storage>) -> Self {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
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

fn enable_owner_field(config_path: &Path) {
    let mut raw = std::fs::read_to_string(config_path).unwrap();
    raw.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n");
    std::fs::write(config_path, raw).unwrap();
}

#[test]
fn full_rename_alias_lookup_edits_moves_relationships_and_undo_on_markdown_and_local_db() {
    for backend in ["markdown", "local-db"] {
        let home = Home::new();
        let demo_path = if backend == "markdown" {
            home.add_markdown("demo", "OLD")
        } else {
            home.add_local_db("demo", "OLD")
        };
        let peer_path = if backend == "markdown" {
            home.add_markdown("peer", "PER")
        } else {
            home.add_local_db("peer", "PER")
        };
        let demo_cfg = if backend == "markdown" {
            demo_path.join("project.toml")
        } else {
            demo_path.with_extension("toml")
        };
        enable_owner_field(&demo_cfg);
        let _ = peer_path;

        home.ok(Some("demo"), &["add", "Parent epic"]);
        home.ok(Some("demo"), &["add", "Child task", "--parent", "OLD-1"]);
        home.ok(Some("demo"), &["add", "Dependent task"]);
        home.ok(Some("peer"), &["add", "Peer task"]);

        home.ok(Some("demo"), &["depends", "add", "OLD-3", "OLD-2"]);
        home.ok(Some("peer"), &["depends", "add", "PER-1", "OLD-1"]);
        home.ok(Some("peer"), &["parent", "set", "PER-1", "OLD-1"]);

        let uid1 = home.show_json(Some("demo"), "OLD-1")["task"]["uid"]
            .as_str()
            .unwrap()
            .to_string();
        let uid2 = home.show_json(Some("demo"), "OLD-2")["task"]["uid"]
            .as_str()
            .unwrap()
            .to_string();
        let uid3 = home.show_json(Some("demo"), "OLD-3")["task"]["uid"]
            .as_str()
            .unwrap()
            .to_string();

        let renamed = home.ok(None, &["project", "prefix", "rename", "NEW", "demo"]);
        assert!(renamed.contains("OLD -> NEW"), "{renamed}");
        assert!(renamed.contains("3 task(s) updated"), "{renamed}");

        let shown_prefix = home.ok(None, &["project", "prefix", "show", "demo"]);
        assert!(shown_prefix.contains("prefix: NEW"), "{shown_prefix}");
        assert!(shown_prefix.contains("aliases: OLD"), "{shown_prefix}");

        let t1 = home.show_json(Some("demo"), "NEW-1");
        let t2 = home.show_json(Some("demo"), "OLD-2");
        let t3 = home.show_json(Some("demo"), "OLD-3");
        assert_eq!(t1["task"]["uid"].as_str().unwrap(), uid1);
        assert_eq!(t2["task"]["uid"].as_str().unwrap(), uid2);
        assert_eq!(t2["task"]["key"].as_str().unwrap(), "NEW-2");
        assert_eq!(t2["task"]["parent"]["uid"].as_str().unwrap(), uid1);
        assert_eq!(t2["task"]["parent"]["key"].as_str().unwrap(), "NEW-1");
        assert_eq!(t3["task"]["uid"].as_str().unwrap(), uid3);
        assert_eq!(t3["task"]["depends_on"][0]["uid"].as_str().unwrap(), uid2);
        assert_eq!(
            t3["task"]["depends_on"][0]["key"].as_str().unwrap(),
            "NEW-2"
        );

        let peer_t1 = home.show_json(Some("peer"), "PER-1");
        assert_eq!(
            peer_t1["task"]["depends_on"][0]["uid"].as_str().unwrap(),
            uid1
        );
        assert_eq!(
            peer_t1["task"]["depends_on"][0]["key"].as_str().unwrap(),
            "NEW-1"
        );
        assert_eq!(peer_t1["task"]["parent"]["uid"].as_str().unwrap(), uid1);
        assert_eq!(peer_t1["task"]["parent"]["key"].as_str().unwrap(), "NEW-1");

        home.ok(None, &["project", "use", "peer"]);
        let via_bare = home.show_json(None, "OLD-2");
        assert_eq!(via_bare["task"]["key"].as_str().unwrap(), "NEW-2");
        let via_qualified = home.show_json(None, "demo/OLD-2");
        assert_eq!(via_qualified["task"]["key"].as_str().unwrap(), "NEW-2");

        home.ok(None, &["set", "OLD-2", "priority=high"]);
        home.ok(
            None,
            &[
                "claim", "OLD-2", "--uid", &uid2, "--owner", "alice", "--from", "todo", "--to",
                "doing",
            ],
        );
        home.ok(
            None,
            &[
                "release", "OLD-2", "--uid", &uid2, "--owner", "alice", "--from", "doing", "--to",
                "todo",
            ],
        );
        home.ok(None, &["mv", "OLD-2", "doing"]);
        let note_file = home.root.path().join(format!("{backend}-note.txt"));
        std::fs::write(&note_file, "appended via old key").unwrap();
        home.ok(
            None,
            &[
                "edit",
                "OLD-2",
                "--append-body-file",
                note_file.to_str().unwrap(),
            ],
        );
        home.ok(None, &["done", "OLD-2"]);
        let after_edit = home.show_json(Some("demo"), "NEW-2");
        assert_eq!(after_edit["task"]["state"].as_str().unwrap(), "done");
        assert_eq!(after_edit["task"]["priority"].as_str().unwrap(), "high");
        assert!(
            after_edit["task"]["body"]
                .as_str()
                .unwrap()
                .contains("appended via old key")
        );

        home.ok(None, &["project", "use", "demo"]);
        home.fail(Some("demo"), &["show", "old-1"], "did you mean NEW-1?");
        home.ok(Some("demo"), &["set", "NEW-3", "title=OLD-1: follow up"]);
        home.fail(
            Some("demo"),
            &["show", "OLD-1:"],
            "starts like a key but is not one",
        );

        home.ok(Some("peer"), &["depends", "remove", "PER-1", "OLD-1"]);
        home.ok(Some("peer"), &["depends", "add", "PER-1", "OLD-1"]);
        home.ok(Some("peer"), &["parent", "remove", "PER-1"]);
        home.ok(Some("peer"), &["parent", "set", "PER-1", "OLD-1"]);

        let undone = home.ok(None, &["project", "prefix", "undo", "demo"]);
        assert!(undone.contains("NEW -> OLD"), "{undone}");
        let restored = home.show_json(Some("demo"), "OLD-2");
        assert_eq!(restored["task"]["uid"].as_str().unwrap(), uid2);
        assert_eq!(restored["task"]["state"].as_str().unwrap(), "done");
        assert_eq!(restored["task"]["priority"].as_str().unwrap(), "high");
        assert_eq!(restored["task"]["parent"]["key"].as_str().unwrap(), "OLD-1");
        let peer_after_undo = home.show_json(Some("peer"), "PER-1");
        assert_eq!(
            peer_after_undo["task"]["depends_on"][0]["key"]
                .as_str()
                .unwrap(),
            "OLD-1"
        );
        assert_eq!(
            peer_after_undo["task"]["parent"]["key"].as_str().unwrap(),
            "OLD-1"
        );
    }
}

#[test]
fn markdown_git_undo_reverts_prefix_rename_atomically() {
    let home = Home::new();
    home.add_markdown("demo", "OLD");
    home.ok(Some("demo"), &["add", "Task one"]);
    home.ok(Some("demo"), &["add", "Task two"]);
    home.ok(None, &["project", "prefix", "rename", "NEW", "demo"]);

    let probe = home.run(Some("demo"), &["undo"]);
    let op = last_change(&probe);
    let reverted = home.ok(Some("demo"), &["undo", "--op", &op]);
    assert!(reverted.contains("reverted"), "{reverted}");

    let shown = home.ok(None, &["project", "prefix", "show", "demo"]);
    assert_eq!(shown.trim(), "prefix: OLD");
    assert_eq!(
        home.show_json(Some("demo"), "OLD-1")["task"]["key"]
            .as_str()
            .unwrap(),
        "OLD-1"
    );
    home.fail(
        None,
        &["project", "prefix", "undo", "demo"],
        "no prefix rename to undo",
    );
}

#[test]
fn cross_project_collisions_transfer_forwarding_and_index_rebuild() {
    let home = Home::new();
    home.add_markdown("alpha", "ALP");
    home.add_markdown("beta", "BET");

    home.ok(Some("alpha"), &["add", "Alpha one"]);
    home.ok(Some("alpha"), &["add", "Alpha two"]);
    home.ok(Some("alpha"), &["add", "Alpha three"]);

    home.ok(None, &["transfer", "ALP-2", "--to", "beta"]);
    home.ok(Some("alpha"), &["rm", "ALP-3"]);

    home.fail(
        None,
        &["project", "prefix", "rename", "BET", "alpha"],
        "already used by project `beta`",
    );

    home.ok(None, &["project", "prefix", "rename", "NEW", "alpha"]);

    let gamma_path = home.root.path().join("gamma");
    home.fail(
        None,
        &[
            "project",
            "add",
            "gamma",
            "--backend",
            "markdown",
            "--path",
            gamma_path.to_str().unwrap(),
            "--prefix",
            "ALP",
        ],
        "already used by project `alpha`",
    );
    home.fail(
        None,
        &["project", "prefix", "rename", "ALP", "beta"],
        "already used by project `alpha`",
    );

    let shown_moved = home.ok(None, &["show", "ALP-2"]);
    assert!(shown_moved.contains("BET-1"), "{shown_moved}");
    home.fail(
        None,
        &["set", "ALP-2", "priority=high"],
        "moved to beta/BET-1",
    );

    home.ok(None, &["transfer", "ALP-1", "--to", "beta"]);
    let shown_post = home.ok(None, &["show", "ALP-1"]);
    assert!(shown_post.contains("BET-2"), "{shown_post}");
    home.fail(
        None,
        &["set", "ALP-1", "priority=high"],
        "moved to beta/BET-2",
    );

    let index_db = home.dir.path().join("index.db");
    assert!(index_db.exists());
    std::fs::remove_file(&index_db).unwrap();

    let added = home.ok(Some("alpha"), &["add", "After rebuild"]);
    assert!(added.contains("NEW-4"), "{added}");
    assert_eq!(
        home.show_json(Some("alpha"), "ALP-4")["task"]["key"]
            .as_str()
            .unwrap(),
        "NEW-4"
    );
}

#[test]
fn doctor_reports_interrupted_rename_and_blocks_writes_until_resolved() {
    let home = Home::new();
    let demo_dir = home.add_markdown("demo", "OLD");
    home.ok(Some("demo"), &["add", "First task"]);
    home.ok(Some("demo"), &["add", "Second task"]);

    let uid1 = home.show_json(Some("demo"), "OLD-1")["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();
    let uid2 = home.show_json(Some("demo"), "OLD-2")["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();

    let old_cfg = std::fs::read_to_string(demo_dir.join("project.toml")).unwrap();
    let new_cfg = cadet_app::render_prefix_config_toml(&old_cfg, "NEW", &["OLD".into()]).unwrap();
    let f1 = demo_dir.join("first-task.md");
    let raw1 = std::fs::read_to_string(&f1).unwrap();
    std::fs::write(&f1, raw1.replace("key: OLD-1", "key: NEW-1")).unwrap();

    let journal = cadet_app::ProjectPrefixJournal {
        version: 1,
        project: "demo".into(),
        active: Some(cadet_app::OpenPrefixMigration {
            version: 1,
            project: "demo".into(),
            from_prefix: "OLD".into(),
            to_prefix: "NEW".into(),
            old_aliases: vec![],
            new_aliases: vec!["OLD".into()],
            targets: vec![
                cadet_app::MigratedTaskRef {
                    uid: uid1,
                    number: 1,
                },
                cadet_app::MigratedTaskRef {
                    uid: uid2,
                    number: 2,
                },
            ],
            old_config_toml: old_cfg,
            new_config_toml: new_cfg,
            stage: cadet_app::PrefixMigrationStage::Started,
            is_undo: false,
            rolling_back: false,
            pre_max_number: 2,
            created_at: jiff::Timestamp::now().to_string(),
        }),
        history: vec![],
    };
    cadet_app::save_prefix_journal(&home.dir.path().join("migrations"), &journal).unwrap();

    home.add_markdown("other", "OTH");
    home.ok(Some("other"), &["add", "Other task"]);
    home.fail(
        None,
        &["transfer", "OTH-1", "--to", "demo"],
        "interrupted prefix rename",
    );
    home.fail(
        Some("demo"),
        &["add", "Blocked"],
        "interrupted prefix rename",
    );
    home.fail(Some("demo"), &["adopt"], "interrupted prefix rename");
    home.fail(
        None,
        &["project", "rm", "demo"],
        "interrupted prefix rename",
    );
    home.fail(
        None,
        &["project", "state", "rename", "todo", "open", "demo"],
        "interrupted prefix rename",
    );
    let doc = home.ok(Some("demo"), &["doctor"]);
    assert!(doc.contains("open prefix rename: OLD -> NEW"), "{doc}");
    assert!(
        doc.contains("cadet project prefix rename NEW demo"),
        "{doc}"
    );
    assert!(doc.contains("cadet project prefix undo demo"), "{doc}");
    let shown = home.ok(None, &["project", "prefix", "show", "demo"]);
    assert!(
        shown.contains("interrupted prefix rename: OLD -> NEW"),
        "{shown}"
    );

    let resumed = home.ok(None, &["project", "prefix", "rename", "NEW", "demo"]);
    assert!(resumed.contains("resumed prefix rename"), "{resumed}");
    let added = home.ok(Some("demo"), &["add", "Third task"]);
    assert!(added.contains("NEW-3"), "{added}");
}

#[test]
fn unsupported_remote_and_source_projects_stay_distinct_from_source_rename() {
    let server_home = Home::new();
    let served_dir = server_home.add_markdown("work", "OLD");
    server_home.ok(Some("work"), &["add", "Server task"]);

    let sqlite_server =
        LiveServer::start(Arc::new(SqliteStorage::open_in_memory(2_592_000).unwrap()));

    std::fs::write(
        server_home.dir.path().join("server.toml"),
        "projects = [\"work\"]\n",
    )
    .unwrap();
    let configured_storage = ConfiguredStorage::open(
        server_home.dir.path().to_path_buf(),
        Some(&["work".to_string()]),
    )
    .unwrap();
    let source_server = LiveServer::start(Arc::new(configured_storage));

    let client = Home::new();
    client.ok(
        None,
        &[
            "project",
            "add",
            "rem",
            "--backend",
            "remote",
            "--url",
            &sqlite_server.base_url,
            "--token",
            TEST_TOKEN,
            "--prefix",
            "REM",
        ],
    );
    client.ok(
        None,
        &[
            "source",
            "add",
            "studio",
            "--url",
            &source_server.base_url,
            "--token-env",
            "PREFIX_TEST_TOKEN",
        ],
    );

    client.fail(
        None,
        &["project", "prefix", "rename", "NEW", "rem"],
        "cannot rename the prefix of remote project `rem`",
    );
    client.fail(
        None,
        &["project", "prefix", "undo", "rem"],
        "cannot undo a prefix rename on remote project `rem`",
    );

    let err = client.fail(
        None,
        &["project", "prefix", "rename", "NEW", "studio/work"],
        "cadet source rename studio/work --prefix",
    );
    assert!(err.contains("on the machine that hosts it"), "{err}");
    client.fail(
        None,
        &["project", "prefix", "undo", "studio/work"],
        "on the machine that hosts it",
    );

    server_home.ok(None, &["project", "prefix", "rename", "SRV", "work"]);
    let synced = client.show_json(Some("studio/work"), "SRV-1");
    assert_eq!(synced["task"]["key"].as_str().unwrap(), "SRV-1");
    let srv_uid = synced["task"]["uid"].as_str().unwrap().to_string();
    let via_old = client.show_json(Some("studio/work"), "OLD-1");
    assert_eq!(via_old["task"]["key"].as_str().unwrap(), "SRV-1");

    client.add_markdown("loc", "LOC");
    client.ok(Some("loc"), &["add", "Local dependent"]);
    client.ok(None, &["project", "prefix", "rename", "NLOC", "loc"]);
    client.ok(Some("loc"), &["depends", "add", "LOC-1", "OLD-1"]);
    let linked = client.show_json(Some("loc"), "NLOC-1");
    assert_eq!(
        linked["task"]["depends_on"][0]["uid"].as_str().unwrap(),
        srv_uid
    );
    client.ok(Some("loc"), &["depends", "remove", "LOC-1", &srv_uid]);
    let cleared = client.show_json(Some("loc"), "NLOC-1");
    assert!(
        cleared["task"]["depends_on"].as_array().unwrap().is_empty(),
        "{cleared}"
    );
    client.ok(
        Some("loc"),
        &["depends", "add", "LOC-1", "studio/work/OLD-1"],
    );
    let relinked = client.show_json(Some("loc"), "NLOC-1");
    assert_eq!(
        relinked["task"]["depends_on"][0]["uid"].as_str().unwrap(),
        srv_uid
    );
    client.ok(Some("loc"), &["depends", "remove", "LOC-1", "OLD-1"]);
    let recleared = client.show_json(Some("loc"), "NLOC-1");
    assert!(
        recleared["task"]["depends_on"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{recleared}"
    );

    client.ok(
        None,
        &["source", "rename", "studio/work", "--prefix", "LOCAL"],
    );
    let shown = client.ok(None, &["project", "prefix", "show", "studio/work"]);
    assert!(shown.contains("prefix: SRV"), "{shown}");
    assert!(shown.contains("aliases: OLD"), "{shown}");
    assert!(
        shown.contains("display prefix (local override): LOCAL"),
        "{shown}"
    );
    let display = client.show_json(None, "LOCAL-1");
    assert_eq!(display["task"]["key"].as_str().unwrap(), "LOCAL-1");
    assert_eq!(display["task"]["server_key"].as_str().unwrap(), "SRV-1");

    let server_toml = std::fs::read_to_string(served_dir.join("project.toml")).unwrap();
    assert!(server_toml.contains("prefix = \"SRV\""), "{server_toml}");
    assert!(!server_toml.contains("LOCAL"), "{server_toml}");
}

#[test]
fn avoids_partial_migration_on_ambiguous_frontmatter() {
    let home = Home::new();
    let demo_dir = home.add_markdown("demo", "OLD");
    home.ok(Some("demo"), &["add", "Clean task"]);
    home.ok(Some("demo"), &["add", "Duplicate key line task"]);

    let clean_path = demo_dir.join("clean-task.md");
    let bad_path = demo_dir.join("duplicate-key-line-task.md");
    let clean_before = std::fs::read_to_string(&clean_path).unwrap();
    let cfg_before = std::fs::read_to_string(demo_dir.join("project.toml")).unwrap();

    let bad_raw = std::fs::read_to_string(&bad_path).unwrap();
    let bad_mutated = bad_raw.replace("key: OLD-2\n", "key: OLD-2\nkey: OLD-2\n");
    std::fs::write(&bad_path, &bad_mutated).unwrap();

    home.fail(
        None,
        &["project", "prefix", "rename", "NEW", "demo"],
        "duplicate or quoted",
    );

    assert_eq!(std::fs::read_to_string(&clean_path).unwrap(), clean_before);
    assert_eq!(
        std::fs::read_to_string(demo_dir.join("project.toml")).unwrap(),
        cfg_before
    );
}

#[cfg(unix)]
#[test]
fn refuses_readonly_project_toml_before_touching_any_task() {
    use std::os::unix::fs::PermissionsExt;

    let home = Home::new();
    let demo_dir = home.add_markdown("demo", "OLD");
    home.ok(Some("demo"), &["add", "Untouched task"]);

    let task_path = demo_dir.join("untouched-task.md");
    let cfg_path = demo_dir.join("project.toml");
    let task_before = std::fs::read_to_string(&task_path).unwrap();
    let cfg_before = std::fs::read_to_string(&cfg_path).unwrap();

    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    let res = home.run(None, &["project", "prefix", "rename", "NEW", "demo"]);
    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert!(
        !res.status.success(),
        "expected readonly project.toml to refuse rename"
    );
    assert_eq!(std::fs::read_to_string(&task_path).unwrap(), task_before);
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), cfg_before);
}

#[test]
fn prefix_rename_then_index_delete_preserves_tasks_and_durable_high_water() {
    for backend in ["markdown", "local-db"] {
        let home = Home::new();
        let _proj_path = match backend {
            "markdown" => home.add_markdown("proj", "OLD"),
            "local-db" => home.add_local_db("proj", "OLD"),
            _ => unreachable!(),
        };
        home.add_markdown("other", "OTH");

        home.ok(Some("proj"), &["add", "Surviving task"]);
        home.ok(Some("proj"), &["add", "Transferred task"]);
        home.ok(Some("proj"), &["add", "Deleted task"]);
        let uid1 = home.show_json(Some("proj"), "OLD-1")["task"]["uid"]
            .as_str()
            .unwrap()
            .to_string();

        home.ok(None, &["transfer", "OLD-2", "--to", "other"]);
        home.ok(Some("proj"), &["rm", "OLD-3"]);

        home.ok(None, &["project", "prefix", "rename", "NEW", "proj"]);

        for suffix in ["index.db", "index.db-wal", "index.db-shm"] {
            let _ = std::fs::remove_file(home.dir.path().join(suffix));
        }

        let ls: Value = serde_json::from_str(&home.ok(Some("proj"), &["ls", "--json"])).unwrap();
        let tasks = ls["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1, "{backend}: {ls}");
        assert_eq!(tasks[0]["key"].as_str().unwrap(), "NEW-1");
        assert_eq!(tasks[0]["uid"].as_str().unwrap(), uid1);
        assert_eq!(tasks[0]["title"].as_str().unwrap(), "Surviving task");

        let by_alias = home.show_json(Some("proj"), "OLD-1");
        assert_eq!(by_alias["task"]["key"].as_str().unwrap(), "NEW-1");
        assert_eq!(by_alias["task"]["uid"].as_str().unwrap(), uid1);

        let moved = home.show_json(None, "OLD-2");
        assert_eq!(moved["task"]["key"].as_str().unwrap(), "OTH-1");

        home.ok(Some("proj"), &["add", "After index delete"]);
        let added = home.show_json(Some("proj"), "NEW-4");
        assert_eq!(
            added["task"]["title"].as_str().unwrap(),
            "After index delete"
        );

        home.fail(Some("proj"), &["show", "OLD-3"], "no task");
        home.fail(Some("proj"), &["show", "NEW-3"], "no task");

        home.ok(Some("proj"), &["rm", "NEW-4"]);
        home.ok(None, &["project", "prefix", "undo", "proj"]);

        for suffix in ["index.db", "index.db-wal", "index.db-shm"] {
            let _ = std::fs::remove_file(home.dir.path().join(suffix));
        }

        let restored = home.show_json(Some("proj"), "OLD-1");
        assert_eq!(restored["task"]["uid"].as_str().unwrap(), uid1);
        home.ok(Some("proj"), &["add", "After undo and index delete"]);
        let after_undo = home.show_json(Some("proj"), "OLD-5");
        assert_eq!(
            after_undo["task"]["title"].as_str().unwrap(),
            "After undo and index delete"
        );
        home.fail(Some("proj"), &["show", "OLD-3"], "no task");
        home.fail(Some("proj"), &["show", "OLD-4"], "no task");
        home.fail(Some("proj"), &["show", "NEW-4"], "no task");
    }

    let legacy_home = Home::new();
    let legacy_db = legacy_home.add_local_db("leg", "OLD");
    legacy_home.add_markdown("dest", "DST");
    legacy_home.ok(Some("leg"), &["add", "Keep me"]);
    legacy_home.ok(Some("leg"), &["add", "Move me"]);
    legacy_home.ok(None, &["transfer", "OLD-2", "--to", "dest"]);
    {
        let conn = rusqlite::Connection::open(&legacy_db).unwrap();
        conn.execute("DELETE FROM meta WHERE k = 'high_water'", [])
            .unwrap();
    }
    legacy_home.ok(None, &["project", "prefix", "rename", "NEW", "leg"]);
    {
        let conn = rusqlite::Connection::open(&legacy_db).unwrap();
        conn.execute("DELETE FROM meta WHERE k = 'high_water'", [])
            .unwrap();
    }
    for suffix in ["index.db", "index.db-wal", "index.db-shm"] {
        let _ = std::fs::remove_file(legacy_home.dir.path().join(suffix));
    }
    legacy_home.ok(Some("leg"), &["add", "After legacy rename"]);
    let minted = legacy_home.show_json(Some("leg"), "NEW-3");
    assert_eq!(
        minted["task"]["title"].as_str().unwrap(),
        "After legacy rename"
    );
}

#[test]
fn markdown_filters_git_undo_project_toml_and_excluded_files_on_rename_and_unhide() {
    let home = Home::new();
    let proj_dir = home.add_markdown("filt", "OLD");
    let cfg_path = proj_dir.join("project.toml");

    home.ok(Some("filt"), &["add", "Visible task"]);
    let visible_uid = home.show_json(Some("filt"), "OLD-1")["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();
    home.ok(Some("filt"), &["add", "Child task", "--parent", "OLD-1"]);
    let child_uid = home.show_json(Some("filt"), "OLD-2")["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();

    let hidden_dir = proj_dir.join("archive");
    std::fs::create_dir_all(&hidden_dir).unwrap();
    let hidden_path = hidden_dir.join("hidden-task.md");
    let hidden_uid = cadet_core::TaskUid::generate();
    let hidden_bytes = format!(
        "---\nuid: {}\nkey: OLD-3\ntitle: Hidden task\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\nStill hidden.\n",
        hidden_uid.as_str()
    );
    std::fs::write(&hidden_path, &hidden_bytes).unwrap();

    let base_cfg = std::fs::read_to_string(&cfg_path).unwrap();
    std::fs::write(
        &cfg_path,
        format!("{base_cfg}\n[tasks]\ninclude = [\"*.md\"]\n"),
    )
    .unwrap();

    home.ok(None, &["project", "prefix", "rename", "NEW", "filt"]);
    assert_eq!(std::fs::read_to_string(&hidden_path).unwrap(), hidden_bytes);
    assert_eq!(
        home.show_json(Some("filt"), "OLD-1")["task"]["key"]
            .as_str()
            .unwrap(),
        "NEW-1"
    );
    assert_eq!(
        home.show_json(Some("filt"), "OLD-2")["task"]["key"]
            .as_str()
            .unwrap(),
        "NEW-2"
    );
    let ls_filtered: Value =
        serde_json::from_str(&home.ok(Some("filt"), &["ls", "--json"])).unwrap();
    assert_eq!(ls_filtered["tasks"].as_array().unwrap().len(), 2);

    let op_id = last_change(&home.run(Some("filt"), &["undo"]));
    home.ok(Some("filt"), &["undo", "--op", &op_id]);
    assert_eq!(std::fs::read_to_string(&hidden_path).unwrap(), hidden_bytes);
    assert_eq!(
        home.show_json(Some("filt"), "OLD-1")["task"]["uid"]
            .as_str()
            .unwrap(),
        visible_uid
    );
    assert_eq!(
        home.show_json(Some("filt"), "OLD-2")["task"]["uid"]
            .as_str()
            .unwrap(),
        child_uid
    );
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("prefix = \"OLD\"")
    );

    home.ok(None, &["project", "prefix", "rename", "NEW", "filt"]);
    let child_path = proj_dir.join("child-task.md");
    let child_raw = std::fs::read_to_string(&child_path).unwrap();
    let child_no_parent: String = child_raw
        .lines()
        .filter(|line| !line.starts_with("parent:"))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&child_path, child_no_parent).unwrap();
    let force_op = last_change(&home.run(Some("filt"), &["undo", "--force"]));
    home.ok(Some("filt"), &["undo", "--force", "--op", &force_op]);
    assert_eq!(
        home.show_json(Some("filt"), "OLD-2")["task"]["parent"]["uid"]
            .as_str()
            .unwrap(),
        visible_uid
    );

    let sub_dir = proj_dir.join("sub");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let sub_path = sub_dir.join("scoped-task.md");
    let sub_uid = cadet_core::TaskUid::generate();
    let sub_bytes = format!(
        "---\nuid: {}\nkey: OLD-4\ntitle: Scoped task\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\nIn scope.\n",
        sub_uid.as_str()
    );
    std::fs::write(&sub_path, &sub_bytes).unwrap();
    std::fs::write(
        &cfg_path,
        format!("{base_cfg}\n[tasks]\ninclude = [\"*.md\", \"sub/*.md\"]\n"),
    )
    .unwrap();
    home.ok(Some("filt"), &["ls"]);

    home.ok(None, &["project", "prefix", "rename", "NEW", "filt"]);
    assert_eq!(std::fs::read_to_string(&hidden_path).unwrap(), hidden_bytes);
    assert_eq!(
        home.show_json(Some("filt"), "NEW-4")["task"]["uid"]
            .as_str()
            .unwrap(),
        sub_uid.as_str()
    );

    let op_id2 = last_change(&home.run(Some("filt"), &["undo"]));
    let renamed_cfg = std::fs::read_to_string(&cfg_path).unwrap();
    std::fs::write(
        &cfg_path,
        renamed_cfg.replace("include = [\"*.md\", \"sub/*.md\"]", "include = [\"*.md\"]"),
    )
    .unwrap();
    home.fail(Some("filt"), &["undo", "--op", &op_id2], "excluded");

    let unhide_cfg = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("[tasks]\ninclude = [\"*.md\"]\n", "");
    std::fs::write(&cfg_path, unhide_cfg).unwrap();

    assert_eq!(std::fs::read_to_string(&hidden_path).unwrap(), hidden_bytes);
    let ls_all: Value = serde_json::from_str(&home.ok(Some("filt"), &["ls", "--json"])).unwrap();
    let keys: Vec<&str> = ls_all["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert!(keys.contains(&"NEW-1"), "{keys:?}");
    assert!(keys.contains(&"NEW-2"), "{keys:?}");
    assert!(keys.contains(&"OLD-3"), "{keys:?}");
    assert!(keys.contains(&"NEW-4"), "{keys:?}");

    assert_eq!(
        home.show_json(Some("filt"), "OLD-1")["task"]["key"]
            .as_str()
            .unwrap(),
        "NEW-1"
    );
    assert_eq!(
        home.show_json(Some("filt"), "OLD-3")["task"]["uid"]
            .as_str()
            .unwrap(),
        hidden_uid.as_str()
    );
    assert_eq!(
        home.show_json(Some("filt"), "OLD-4")["task"]["key"]
            .as_str()
            .unwrap(),
        "NEW-4"
    );

    home.ok(Some("filt"), &["add", "After unhide"]);
    let minted = home.show_json(Some("filt"), "NEW-5");
    assert_eq!(minted["task"]["title"].as_str().unwrap(), "After unhide");
}
