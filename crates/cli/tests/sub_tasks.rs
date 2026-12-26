use assert_cmd::Command;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use cadet_backend_remote::RemoteBackend;
use cadet_core::{Backend, Priority, Task, TaskKey, TaskUid, revision_without_parent};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::Storage;
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_server::storage::sqlite::SqliteStorage;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::time::Instant;
use tempfile::TempDir;
use tokio::sync::oneshot;

const TOKEN: &str = "sub-tasks-test-token";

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

fn run(home: &Path, args: &[&str]) -> (bool, String, String) {
    let out = cadet(home).args(args).output().unwrap();
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn ok(home: &Path, args: &[&str]) -> String {
    let (success, stdout, stderr) = run(home, args);
    assert!(
        success,
        "cadet {:?} failed:\nstdout: {stdout}\nstderr: {stderr}",
        args
    );
    stdout
}

fn ok_both(home: &Path, args: &[&str]) -> (String, String) {
    let (success, stdout, stderr) = run(home, args);
    assert!(
        success,
        "cadet {:?} failed:\nstdout: {stdout}\nstderr: {stderr}",
        args
    );
    (stdout, stderr)
}

fn fail(home: &Path, args: &[&str]) -> String {
    let (success, stdout, stderr) = run(home, args);
    assert!(
        !success,
        "cadet {:?} unexpectedly succeeded:\nstdout: {stdout}\nstderr: {stderr}",
        args
    );
    stderr
}

fn ok_stdin(home: &Path, args: &[&str], stdin: &str) -> String {
    let out = cadet(home).args(args).write_stdin(stdin).output().unwrap();
    assert!(
        out.status.success(),
        "cadet {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8(out.stdout).unwrap()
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
fn three_levels_across_two_projects_close_rules_non_prereq_and_undo() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let alpha_dir = dir.path().join("alpha");
    let beta_db = dir.path().join("beta.db");
    setup_local(&home, "alpha", "ALF", "markdown", &alpha_dir);
    setup_local(&home, "beta", "BET", "local-db", &beta_db);

    // Add owner field to alpha so we can prove parent never affects claim/eligibility.
    let alpha_toml = alpha_dir.join("project.toml");
    let mut cfg = std::fs::read_to_string(&alpha_toml).unwrap();
    cfg.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n");
    std::fs::write(&alpha_toml, cfg).unwrap();

    // Level 1: ALF-1 (markdown)
    ok(&home, &["--project", "alpha", "add", "Release 2.0"]);
    // Level 2: BET-1 (local-db, cross-project child of ALF-1)
    ok(
        &home,
        &[
            "--project",
            "beta",
            "add",
            "Backend API",
            "--parent",
            "ALF-1",
        ],
    );
    // Level 3: ALF-2 (markdown, cross-project grandchild under BET-1)
    ok(
        &home,
        &[
            "--project",
            "alpha",
            "add",
            "Write migration",
            "--parent",
            "BET-1",
        ],
    );
    // Level 2 sibling in alpha: ALF-3, attached via `parent set`
    ok(&home, &["--project", "alpha", "add", "Release notes"]);
    ok(&home, &["parent", "set", "ALF-3", "ALF-1"]);

    // Parent is NOT a prerequisite: child and parent are both eligible and claimable.
    let eligible_alf: Value = serde_json::from_str(&ok(
        &home,
        &["--project", "alpha", "ls", "--eligible", "--json"],
    ))
    .unwrap();
    let eligible_keys: Vec<&str> = eligible_alf["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert!(eligible_keys.contains(&"ALF-1"), "{eligible_alf}");
    assert!(eligible_keys.contains(&"ALF-2"), "{eligible_alf}");
    assert!(eligible_keys.contains(&"ALF-3"), "{eligible_alf}");
    let alf2_show: Value = serde_json::from_str(&ok(&home, &["show", "ALF-2", "--json"])).unwrap();
    assert!(alf2_show["task"]["waits"].as_array().unwrap().is_empty());
    let alf2_uid = alf2_show["task"]["uid"].as_str().unwrap().to_string();
    ok(
        &home,
        &[
            "claim", "ALF-2", "--uid", &alf2_uid, "--owner", "alice", "--from", "todo", "--to",
            "doing",
        ],
    );

    // Counts cover all 3 levels across both projects.
    let ls_alf = ok(&home, &["--project", "alpha", "ls"]);
    assert!(
        ls_alf.contains("ALF-1") && ls_alf.contains("[0/3]"),
        "{ls_alf}"
    );
    // ALF-2 and ALF-3 have no sub-tasks -> no count shown.
    for line in ls_alf.lines() {
        if line.contains("ALF-2") || line.contains("ALF-3") {
            assert!(!line.contains("[0/"), "leaf must not show count: {line}");
        }
    }
    let show_alf1 = ok(&home, &["show", "ALF-1"]);
    assert!(show_alf1.contains("sub-tasks: 0/3"), "{show_alf1}");
    assert!(show_alf1.contains("beta/BET-1"), "{show_alf1}");
    assert!(show_alf1.contains("ALF-3"), "{show_alf1}");

    let show_alf2 = ok(&home, &["show", "ALF-2"]);
    assert!(show_alf2.contains("parent: beta/BET-1"), "{show_alf2}");

    // Tree view from root and JSON.
    let tree_txt = ok(&home, &["tree", "ALF-1"]);
    assert!(
        tree_txt.contains("ALF-1")
            && tree_txt.contains("beta/BET-1")
            && tree_txt.contains("ALF-2")
            && tree_txt.contains("ALF-3"),
        "{tree_txt}"
    );
    let tree_json: Value = serde_json::from_str(&ok(&home, &["tree", "ALF-1", "--json"])).unwrap();
    assert_eq!(tree_json["schema_version"], 1);
    assert_eq!(tree_json["roots"][0]["key"], "ALF-1");
    assert_eq!(tree_json["roots"][0]["sub_tasks"]["done"], 0);
    assert_eq!(tree_json["roots"][0]["sub_tasks"]["total"], 3);
    assert_eq!(tree_json["roots"][0]["sub_tasks"]["incomplete"], false);

    // Closing ALF-1 is refused via BOTH `done` and `mv done`, listing open descendants at all levels.
    let close_err = fail(&home, &["done", "ALF-1"]);
    assert!(
        close_err.contains("ALF-1")
            && close_err.contains("BET-1")
            && close_err.contains("ALF-2")
            && close_err.contains("ALF-3")
            && close_err.contains("--force"),
        "{close_err}"
    );
    let mv_err = fail(&home, &["mv", "ALF-1", "done"]);
    assert!(
        mv_err.contains("ALF-1") && mv_err.contains("BET-1") && mv_err.contains("--force"),
        "{mv_err}"
    );

    // Deleting a parent with sub-tasks is refused.
    let rm_err = fail(&home, &["rm", "ALF-1"]);
    assert!(rm_err.contains("sub-task"), "{rm_err}");

    // Closing ALF-2 (the only child of BET-1) notes that all sub-tasks of BET-1 are done without closing BET-1.
    let (done_alf2_out, _) = ok_both(&home, &["done", "ALF-2"]);
    assert!(
        done_alf2_out.contains("all sub-tasks of beta/BET-1"),
        "{done_alf2_out}"
    );
    let bet1_after: Value = serde_json::from_str(&ok(&home, &["show", "BET-1", "--json"])).unwrap();
    assert_eq!(bet1_after["task"]["state"], "todo");

    // Now BET-1 has 1/1 done, so closing BET-1 succeeds.
    let ls_bet = ok(&home, &["--project", "beta", "ls"]);
    assert!(
        ls_bet.contains("BET-1") && ls_bet.contains("[1/1]"),
        "{ls_bet}"
    );
    ok(&home, &["done", "BET-1"]);

    // ALF-1 still has ALF-3 open; `--force` closes ALF-1 anyway.
    let done_force_out = ok(&home, &["done", "ALF-1", "--force"]);
    assert!(done_force_out.contains("ALF-1"), "{done_force_out}");

    // Adding a sub-task to a finished parent is allowed, keeps parent done, and prints a note.
    let (add_finished_out, add_finished_err) = ok_both(
        &home,
        &[
            "--project",
            "alpha",
            "add",
            "Late follow-up",
            "--parent",
            "ALF-1",
        ],
    );
    assert!(add_finished_out.contains("ALF-4"), "{add_finished_out}");
    assert!(
        add_finished_err.contains("already done"),
        "expected finished-parent note on stderr: {add_finished_err}"
    );
    let alf1_still_done: Value =
        serde_json::from_str(&ok(&home, &["show", "ALF-1", "--json"])).unwrap();
    assert_eq!(alf1_still_done["task"]["state"], "done");

    // Reopen ALF-1 and test `mv --force` too.
    ok(&home, &["mv", "ALF-1", "todo"]);
    ok(&home, &["mv", "ALF-1", "done", "--force"]);

    // `parent remove` (and alias `rm`) clears parent, and `undo` reverts parent changes!
    ok(&home, &["parent", "rm", "ALF-4"]);
    let alf4_no_parent: Value =
        serde_json::from_str(&ok(&home, &["show", "ALF-4", "--json"])).unwrap();
    assert!(
        alf4_no_parent["task"].get("parent").is_none(),
        "{alf4_no_parent}"
    );

    // Undo removing ALF-4's parent restores ALF-1 as parent.
    let undo_preview = fail(&home, &["--project", "alpha", "undo"]);
    let op_id = undo_preview
        .split("--op ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .trim_end_matches('`')
        .to_string();
    ok(&home, &["--project", "alpha", "undo", "--op", &op_id]);
    let alf4_restored: Value =
        serde_json::from_str(&ok(&home, &["show", "ALF-4", "--json"])).unwrap();
    assert_eq!(alf4_restored["task"]["parent"]["key"], "ALF-1");

    // Cross-project cycle on undo: reverting alpha's removal would recreate ALF-4 <-> BET-1.
    ok(&home, &["parent", "set", "ALF-4", "BET-1"]);
    ok(&home, &["parent", "remove", "ALF-4"]);
    ok(&home, &["parent", "set", "BET-1", "ALF-4"]);
    let undo_cycle_err = fail(&home, &["--project", "alpha", "undo"]);
    assert!(
        undo_cycle_err.contains("parent cycle"),
        "undo creating a loop must be refused: {undo_cycle_err}"
    );
}

#[test]
fn missing_parent_user_parent_line_and_legacy_parent_field() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let store = dir.path().join("work");
    setup_local(&home, "work", "WRK", "markdown", &store);

    ok(&home, &["add", "Parent to delete by hand"]);
    ok(&home, &["add", "Child of missing", "--parent", "WRK-1"]);

    // Delete parent file by hand and clear disposable index so deletion is immediate (no 60s grace wait).
    let parent_file = store.join("parent-to-delete-by-hand.md");
    std::fs::remove_file(&parent_file).unwrap();
    let _ = std::fs::remove_file(home.join("index.db"));
    let _ = std::fs::remove_file(home.join("index.db-wal"));
    let _ = std::fs::remove_file(home.join("index.db-shm"));

    // Missing parent blocks nothing, `show` reports (missing), `parent remove` works.
    let show_out = ok(&home, &["show", "WRK-2"]);
    assert!(show_out.contains("(missing)"), "{show_out}");
    let show_json: Value = serde_json::from_str(&ok(&home, &["show", "WRK-2", "--json"])).unwrap();
    assert_eq!(show_json["task"]["parent"]["reason"], "missing");
    ok(&home, &["set", "WRK-2", "title=Still editable"]);
    ok(&home, &["parent", "remove", "WRK-2"]);
    let after_rm: Value = serde_json::from_str(&ok(&home, &["show", "WRK-2", "--json"])).unwrap();
    assert!(after_rm["task"].get("parent").is_none());

    // User's own non-ULID `parent:` line stays untouched and blocks nothing.
    ok(&home, &["add", "Own parent note"]);
    let note_file = store.join("own-parent-note.md");
    let raw = std::fs::read_to_string(&note_file).unwrap();
    let with_user_parent = raw.replacen("\n---\n", "\nparent: [[Quarterly Plan]]\n---\n", 1);
    std::fs::write(&note_file, with_user_parent).unwrap();

    let note_show: Value = serde_json::from_str(&ok(&home, &["show", "WRK-3", "--json"])).unwrap();
    assert!(note_show["task"].get("parent").is_none());
    ok(&home, &["set", "WRK-3", "title=Own parent edited"]);
    let raw_after = std::fs::read_to_string(&note_file).unwrap();
    assert!(
        raw_after.contains("parent: [[Quarterly Plan]]"),
        "{raw_after}"
    );
    let set_parent_err = fail(&home, &["parent", "set", "WRK-3", "WRK-2"]);
    assert!(
        set_parent_err.contains("parent") && set_parent_err.contains("non-task"),
        "{set_parent_err}"
    );
    ok(&home, &["done", "WRK-3"]);

    // Project declaring `[[fields]] name = "parent"` gets a clear message.
    let legacy_store = dir.path().join("legacy");
    setup_local(&home, "legacy", "LEG", "markdown", &legacy_store);
    let legacy_toml = legacy_store.join("project.toml");
    let mut legacy_cfg = std::fs::read_to_string(&legacy_toml).unwrap();
    legacy_cfg.push_str("\n[[fields]]\nname = \"parent\"\ntype = \"string\"\n");
    std::fs::write(&legacy_toml, legacy_cfg).unwrap();
    let legacy_err = fail(&home, &["--project", "legacy", "ls"]);
    assert!(
        legacy_err.contains("parent") && legacy_err.contains("reserved"),
        "{legacy_err}"
    );
}

#[test]
fn loops_refused_across_projects_concurrently_and_hand_edited_loops_do_not_hang() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let a_dir = dir.path().join("a");
    let b_dir = dir.path().join("b");
    setup_local(&home, "a", "AAA", "markdown", &a_dir);
    setup_local(&home, "b", "BBB", "markdown", &b_dir);

    ok(&home, &["--project", "a", "add", "Task A"]);
    ok(&home, &["--project", "b", "add", "Task B"]);
    ok(&home, &["--project", "a", "add", "Task C"]);

    // Self-loop refused.
    let self_err = fail(&home, &["parent", "set", "AAA-1", "AAA-1"]);
    assert!(self_err.contains("own parent"), "{self_err}");

    // Cross-project 3-node loop refused.
    ok(&home, &["parent", "set", "BBB-1", "AAA-1"]);
    ok(&home, &["parent", "set", "AAA-2", "BBB-1"]);
    let loop_err = fail(&home, &["parent", "set", "AAA-1", "AAA-2"]);
    assert!(loop_err.contains("parent cycle"), "{loop_err}");

    // Clean links and test concurrent opposing `parent set` commands.
    ok(&home, &["parent", "remove", "AAA-2"]);
    ok(&home, &["parent", "remove", "BBB-1"]);
    let barrier = Arc::new(Barrier::new(2));
    let home1 = home.clone();
    let b1 = barrier.clone();
    let t1 = std::thread::spawn(move || {
        b1.wait();
        run(&home1, &["parent", "set", "AAA-1", "BBB-1"])
    });
    let home2 = home.clone();
    let b2 = barrier.clone();
    let t2 = std::thread::spawn(move || {
        b2.wait();
        run(&home2, &["parent", "set", "BBB-1", "AAA-1"])
    });
    let (ok1, _, err1) = t1.join().unwrap();
    let (ok2, _, err2) = t2.join().unwrap();
    assert!(
        !(ok1 && ok2),
        "concurrent opposing parent set must NEVER both succeed!"
    );
    assert!(
        ok1 || ok2,
        "at least one concurrent parent set should succeed: err1={err1} err2={err2}"
    );

    // Hand-edit a loop directly in Markdown files: no command hangs or crashes.
    let a_show: Value = serde_json::from_str(&ok(&home, &["show", "AAA-1", "--json"])).unwrap();
    let b_show: Value = serde_json::from_str(&ok(&home, &["show", "BBB-1", "--json"])).unwrap();
    let a_uid = a_show["task"]["uid"].as_str().unwrap();
    let b_uid = b_show["task"]["uid"].as_str().unwrap();
    for (file, target_parent) in [
        (a_dir.join("task-a.md"), b_uid),
        (b_dir.join("task-b.md"), a_uid),
    ] {
        let text = std::fs::read_to_string(&file).unwrap();
        let cleaned: String = text
            .lines()
            .filter(|l| !l.starts_with("parent:"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let looped = cleaned.replacen("\n---\n", &format!("\nparent: {target_parent}\n---\n"), 1);
        std::fs::write(&file, looped).unwrap();
    }

    // All read/write commands terminate cleanly without hanging or panicking.
    let show_loop = ok(&home, &["show", "AAA-1"]);
    assert!(show_loop.contains("AAA-1"), "{show_loop}");
    let ls_loop = ok(&home, &["--project", "a", "ls"]);
    assert!(ls_loop.contains("AAA-1"), "{ls_loop}");
    let tree_all_loop = ok(&home, &["tree", "--all-projects"]);
    assert!(
        tree_all_loop.contains("AAA-1") && tree_all_loop.contains("BBB-1"),
        "{tree_all_loop}"
    );
    let tree_one_loop = ok(&home, &["tree", "AAA-1"]);
    assert!(
        tree_one_loop.contains("AAA-1") && tree_one_loop.contains("BBB-1"),
        "{tree_one_loop}"
    );
    let done_loop_err = fail(&home, &["done", "AAA-1"]);
    assert!(done_loop_err.contains("BBB-1"), "{done_loop_err}");
    let rm_loop_err = fail(&home, &["rm", "AAA-1"]);
    assert!(rm_loop_err.contains("BBB-1"), "{rm_loop_err}");
}

#[test]
fn unreadable_and_unshared_projects_scope_incomplete_and_hide_names() {
    let dir = TempDir::new().unwrap();
    let studio = dir.path().join("studio");
    let shared_dir = dir.path().join("shared");
    let secret_dir = dir.path().join("secret");
    setup_local(&studio, "shared", "SHR", "markdown", &shared_dir);
    setup_local(&studio, "secret", "SEC", "markdown", &secret_dir);

    ok(&studio, &["--project", "shared", "add", "Shared epic"]);
    ok(
        &studio,
        &[
            "--project",
            "shared",
            "add",
            "Shared child",
            "--parent",
            "SHR-1",
        ],
    );
    ok(&studio, &["--project", "shared", "add", "Unrelated leaf"]);
    // Secret project has a sub-task of SHR-1!
    ok(
        &studio,
        &[
            "--project",
            "secret",
            "add",
            "Hidden child",
            "--parent",
            "SHR-1",
        ],
    );

    // 1) Local unreadable project check: break secret/project.toml.
    let saved_secret_toml = std::fs::read_to_string(secret_dir.join("project.toml")).unwrap();
    std::fs::write(secret_dir.join("project.toml"), "broken [[[").unwrap();

    let (ls_out, ls_err) = ok_both(&studio, &["--project", "shared", "ls"]);
    // SHR-1 has known sub-task SHR-2 -> shows [0/1+]
    assert!(
        ls_out.contains("SHR-1") && ls_out.contains("[0/1+]"),
        "{ls_out}"
    );
    // SHR-3 is childless -> must NOT show any count!
    for line in ls_out.lines() {
        if line.contains("SHR-3") {
            assert!(
                !line.contains('['),
                "childless task must not show count: {line}"
            );
        }
    }
    assert!(
        ls_err.contains("sub-task counts may be incomplete")
            && ls_err.contains("could not be read"),
        "expected one listing notice on stderr: {ls_err}"
    );
    let ls_json: Value =
        serde_json::from_str(&ok(&studio, &["--project", "shared", "ls", "--json"])).unwrap();
    let tasks = ls_json["tasks"].as_array().unwrap();
    let shr1 = tasks.iter().find(|t| t["key"] == "SHR-1").unwrap();
    let shr3 = tasks.iter().find(|t| t["key"] == "SHR-3").unwrap();
    assert_eq!(shr1["sub_tasks"]["total"], 1);
    assert_eq!(shr1["sub_tasks"]["incomplete"], true);
    assert!(
        shr3.get("sub_tasks").is_none(),
        "childless JSON task must omit sub_tasks: {shr3}"
    );

    // Restore secret/project.toml and start configured server serving ONLY `shared`.
    std::fs::write(secret_dir.join("project.toml"), saved_secret_toml).unwrap();
    let storage =
        Arc::new(ConfiguredStorage::open(studio.clone(), Some(&["shared".into()])).unwrap());
    let server = TestServer::start_storage(storage);

    let client = dir.path().join("client");
    ok_stdin(
        &client,
        &[
            "source",
            "add",
            "studio",
            "--url",
            &server.url,
            "--token-stdin",
        ],
        &format!("{TOKEN}\n"),
    );

    let (rem_ls_out, rem_ls_err) = ok_both(&client, &["--project", "studio/shared", "ls"]);
    assert!(
        rem_ls_out.contains("SHR-1") && rem_ls_out.contains("[0/1+]"),
        "{rem_ls_out}"
    );
    assert!(
        !rem_ls_out.contains("secret") && !rem_ls_err.contains("secret"),
        "must never leak unshared project name:\nout={rem_ls_out}\nerr={rem_ls_err}"
    );
    for line in rem_ls_out.lines() {
        if line.contains("SHR-3") {
            assert!(
                !line.contains('['),
                "childless remote task must not show count: {line}"
            );
        }
    }
    assert!(
        rem_ls_err.contains("sub-task counts may be incomplete")
            && rem_ls_err.contains("not shared"),
        "expected incomplete notice on remote ls stderr: {rem_ls_err}"
    );

    // Close SHR-2 so only the unshared SEC-1 remains open; closing SHR-1 via remote client must refuse WITHOUT naming `secret` or `SEC-1`!
    ok(&client, &["done", "studio/shared/SHR-2"]);
    let close_hidden_err = fail(&client, &["done", "studio/shared/SHR-1"]);
    assert!(
        close_hidden_err.contains("open sub-task(s) in another project not shared by this server")
            && close_hidden_err.contains("cadet done SHR-1 --force"),
        "{close_hidden_err}"
    );
    assert!(
        !close_hidden_err.contains("secret") && !close_hidden_err.contains("SEC-1"),
        "must not leak unshared project name or key: {close_hidden_err}"
    );

    // Deleting SHR-1 after removing its visible child SHR-2 still refuses because of the unshared child, without naming `secret`!
    ok(&client, &["rm", "studio/shared/SHR-2"]);
    let rm_hidden_err = fail(&client, &["rm", "studio/shared/SHR-1"]);
    assert!(
        rm_hidden_err.contains("cannot delete SHR-1")
            && rm_hidden_err.contains("not shared by this server"),
        "expected neutral delete refusal: {rm_hidden_err}"
    );
    assert!(
        !rm_hidden_err.contains("secret") && !rm_hidden_err.contains("SEC-1"),
        "delete refusal must not leak unshared project name: {rm_hidden_err}"
    );
}

#[test]
fn transfer_with_sub_tasks_dry_run_resume_cancel_undo_and_cross_machine() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let src_dir = dir.path().join("src");
    let dst_dir = dir.path().join("dst");
    let other_dir = dir.path().join("other");
    setup_local(&home, "src", "SRC", "markdown", &src_dir);
    setup_local(&home, "dst", "DST", "markdown", &dst_dir);
    setup_local(&home, "other", "OTH", "markdown", &other_dir);

    ok(&home, &["--project", "src", "add", "Epic"]);
    ok(
        &home,
        &["--project", "src", "add", "Child 1", "--parent", "SRC-1"],
    );
    ok(
        &home,
        &[
            "--project",
            "src",
            "add",
            "Grandchild 1",
            "--parent",
            "SRC-2",
        ],
    );
    ok(
        &home,
        &[
            "--project",
            "other",
            "add",
            "Other-project child",
            "--parent",
            "SRC-1",
        ],
    );

    // Dry-run lists all 3 same-project tasks, leaving OTH-1 in `other`.
    let dry = ok(
        &home,
        &[
            "transfer",
            "SRC-1",
            "--with-sub-tasks",
            "--to",
            "dst",
            "--dry-run",
        ],
    );
    assert!(
        dry.contains("SRC-1") && dry.contains("SRC-2") && dry.contains("SRC-3"),
        "{dry}"
    );
    assert!(!dry.contains("OTH-1"), "{dry}");

    // Execute `transfer --with-sub-tasks`.
    let moved = ok(
        &home,
        &["transfer", "SRC-1", "--with-sub-tasks", "--to", "dst"],
    );
    assert!(
        moved.contains("DST-1") && moved.contains("DST-2") && moved.contains("DST-3"),
        "{moved}"
    );

    // Tree in `dst` preserves all 3 levels AND `other/OTH-1` still points to moved `DST-1`!
    let tree = ok(&home, &["tree", "DST-1"]);
    assert!(
        tree.contains("DST-1")
            && tree.contains("DST-2")
            && tree.contains("DST-3")
            && tree.contains("other/OTH-1"),
        "{tree}"
    );

    // Undo refuses to revert the transfer commit.
    let undo_dst = fail(&home, &["--project", "dst", "undo"]);
    assert!(
        undo_dst.contains("transferred") && undo_dst.contains("cannot be undone"),
        "{undo_dst}"
    );

    // Unfinished `--with-sub-tasks` transfer intent: resume remembers `--with-sub-tasks`, conflicting resume refuses, `--cancel` cleans up.
    ok(&home, &["--project", "src", "add", "Resume parent"]);
    ok(
        &home,
        &[
            "--project",
            "src",
            "add",
            "Resume child",
            "--parent",
            "SRC-4",
        ],
    );
    let p_show: Value = serde_json::from_str(&ok(&home, &["show", "SRC-4", "--json"])).unwrap();
    let c_show: Value = serde_json::from_str(&ok(&home, &["show", "SRC-5", "--json"])).unwrap();
    let p_uid = p_show["task"]["uid"].as_str().unwrap().to_string();
    let c_uid = c_show["task"]["uid"].as_str().unwrap().to_string();
    let intent_dir = home.join("transfers");
    std::fs::create_dir_all(&intent_dir).unwrap();
    let batch = vec![p_uid.clone(), c_uid.clone()];
    for (uid, key) in [(&p_uid, "SRC-4"), (&c_uid, "SRC-5")] {
        let intent = cadet_app::OpenTransfer {
            version: 1,
            uid: uid.clone(),
            source_project: "src".into(),
            source_key: key.into(),
            source_revision: "rev".into(),
            target_project: "dst".into(),
            target_is_remote: false,
            reserved_key: None,
            target_key: None,
            target_written_revision: None,
            target_written_text_hash: None,
            target_committed: false,
            with_sub_tasks: true,
            source_path: None,
            source_text_hash: None,
            source_text: None,
            dropped_frontmatter_keys: Vec::new(),
            stage: cadet_app::TransferStage::Started,
            state_override: None,
            priority_override: None,
            drop_fields: false,
            dropped_fields: Vec::new(),
            state_mapped_from: None,
            priority_mapped_from: None,
            batch_uids: batch.clone(),
            target_task: None,
            created_at: "2026-12-26T00:00:00Z".into(),
        };
        cadet_app::save_open_transfer(&intent_dir, &intent).unwrap();
    }
    let mismatch = fail(&home, &["transfer", "SRC-4", "--to", "dst"]);
    assert!(mismatch.contains("--with-sub-tasks"), "{mismatch}");
    ok(&home, &["transfer", "--cancel", "SRC-4", "SRC-5"]);
    assert!(
        cadet_app::load_open_transfer(&intent_dir, &TaskUid::parse(&p_uid).unwrap())
            .unwrap()
            .is_none()
    );

    // Cross-machine transfer (local -> standalone server): refuses splitting parent & child in EITHER direction, succeeds together.
    let db = dir.path().join("server.db");
    let storage = Arc::new(SqliteStorage::open(&db, 86_400).unwrap());
    let server = TestServer::start_storage(storage);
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
    let child_alone_err = fail(&home, &["transfer", "SRC-5", "--to", "rem"]);
    assert!(
        child_alone_err.contains("parent") && child_alone_err.contains("SRC-4"),
        "{child_alone_err}"
    );
    let parent_alone_err = fail(&home, &["transfer", "SRC-4", "--to", "rem"]);
    assert!(
        parent_alone_err.contains("sub-task") && parent_alone_err.contains("SRC-5"),
        "{parent_alone_err}"
    );
    ok(
        &home,
        &["transfer", "SRC-4", "--with-sub-tasks", "--to", "rem"],
    );
    let rem_tree = ok(&home, &["--project", "rem", "tree"]);
    assert!(
        rem_tree.contains("REM-1") && rem_tree.contains("REM-2"),
        "{rem_tree}"
    );
}

#[test]
fn old_and_new_wire_compatibility_both_directions_and_sqlite_rollback() {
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
    ok(&home, &["add", "Remote parent"]);
    ok(&home, &["add", "Remote child", "--parent", "REM-1"]);

    let parent_show: Value =
        serde_json::from_str(&ok(&home, &["show", "REM-1", "--json"])).unwrap();
    let child_show: Value = serde_json::from_str(&ok(&home, &["show", "REM-2", "--json"])).unwrap();
    let p_uid = parent_show["task"]["uid"].as_str().unwrap().to_string();
    let c_uid = child_show["task"]["uid"].as_str().unwrap().to_string();

    // 1) Old client wire JSON (no parent field, no parent_aware, revision computed WITHOUT parent) edits & moves child -> preserves parent!
    let child_task = Task {
        uid: TaskUid::parse(&c_uid).unwrap(),
        key: TaskKey::parse("REM-2").unwrap(),
        title: "Remote child".into(),
        state: "todo".into(),
        created: child_show["task"]["created"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        updated: child_show["task"]["updated"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        due: None,
        priority: Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: Some(TaskUid::parse(&p_uid).unwrap()),
        fields: Default::default(),
        body: String::new(),
    };
    let old_child_rev = revision_without_parent(&child_task);
    let old_put_child = json!({
        "task": {
            "uid": c_uid,
            "key": "REM-2",
            "title": "Edited by old client",
            "state": "doing",
            "created": child_show["task"]["created"].as_str().unwrap(),
            "updated": "2026-12-26T12:00:00Z",
            "due": null,
            "priority": "normal",
            "tags": [],
            "renumbered_from": null,
            "possible_duplicate_of": null,
            "depends_on": [],
            "fields": {},
            "body": ""
        },
        "expected_revision": old_child_rev.as_str(),
        "operation": "edit"
    });
    let put_resp = ureq::put(&format!("{}/v1/projects/rem/tasks/{c_uid}", server.url))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .send_json(old_put_child)
        .unwrap();
    assert_eq!(put_resp.status(), 200);
    let child_after: Value =
        serde_json::from_str(&ok(&home, &["show", "REM-2", "--json"])).unwrap();
    assert_eq!(child_after["task"]["title"], "Edited by old client");
    assert_eq!(child_after["task"]["state"], "doing");
    assert_eq!(
        child_after["task"]["parent"]["key"], "REM-1",
        "old client edit MUST preserve parent"
    );

    // 2) Old client wire JSON trying to close REM-1 (with open child REM-2) gets HTTP 409 Conflict with clear message!
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let parent_get: Value = agent
        .get(&format!("{}/v1/projects/rem/tasks/{p_uid}", server.url))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .call()
        .unwrap()
        .into_body()
        .read_json()
        .unwrap();
    let old_close_parent = json!({
        "task": {
            "uid": p_uid,
            "key": "REM-1",
            "title": "Remote parent",
            "state": "done",
            "created": parent_show["task"]["created"].as_str().unwrap(),
            "updated": "2026-12-26T12:05:00Z",
            "due": null,
            "priority": "normal",
            "tags": [],
            "renumbered_from": null,
            "possible_duplicate_of": null,
            "depends_on": [],
            "fields": {},
            "body": ""
        },
        "expected_revision": parent_get["revision"].as_str().unwrap(),
        "operation": "move_unchecked"
    });
    let close_resp = agent
        .put(&format!("{}/v1/projects/rem/tasks/{p_uid}", server.url))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .send_json(old_close_parent)
        .unwrap();
    assert_eq!(close_resp.status(), 409);
    let close_body: Value = close_resp.into_body().read_json().unwrap();
    assert_eq!(close_body["code"], "conflict");
    assert!(
        close_body["message"].as_str().unwrap().contains("REM-2"),
        "{close_body}"
    );

    // 3) Old client DELETE on parent with sub-task is refused with 409 Conflict.
    let del_resp = agent
        .delete(&format!("{}/v1/projects/rem/tasks/{p_uid}", server.url))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .call()
        .unwrap();
    assert_eq!(del_resp.status(), 409);

    // 4) Standalone SQLite rollback compat: older server editing `tasks` directly keeps `task_parents` intact.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE tasks SET title = 'Rollback edit' WHERE project_id = 'rem' AND uid = ?1",
            [&c_uid],
        )
        .unwrap();
    }
    let child_after_rollback: Value =
        serde_json::from_str(&ok(&home, &["show", "REM-2", "--json"])).unwrap();
    assert_eq!(child_after_rollback["task"]["title"], "Rollback edit");
    assert_eq!(child_after_rollback["task"]["parent"]["key"], "REM-1");

    // 5) New client against OLD server (`supports_parent` omitted / false): refuses parent BEFORE allocating key or writing!
    #[derive(Clone, Default)]
    struct OldCounters {
        next_key_calls: Arc<AtomicUsize>,
        put_task_calls: Arc<AtomicUsize>,
    }
    let counters = OldCounters::default();
    let old_cfg = "[project]\nid = \"old\"\nname = \"Old\"\nprefix = \"OLD\"\n\
                   [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n";
    let existing_uid = TaskUid::generate();
    let existing_json = json!({
        "uid": existing_uid.as_str(),
        "key": "OLD-1",
        "title": "Existing on old server",
        "state": "todo",
        "created": "2026-01-01T00:00:00Z",
        "updated": "2026-01-01T00:00:00Z",
        "due": null,
        "priority": "normal",
        "tags": [],
        "renumbered_from": null,
        "possible_duplicate_of": null,
        "depends_on": [],
        "fields": {},
        "body": ""
    });
    let old_router = Router::new()
        .route(
            "/v1/projects/old/config",
            get(move || async move {
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    json!({
                        "version": 1,
                        "config_toml": old_cfg,
                        "supports_transfer": true
                    })
                    .to_string(),
                )
            }),
        )
        .route(
            "/v1/projects/old/scan",
            get({
                let t = existing_json.clone();
                move || {
                    let t = t.clone();
                    async move {
                        (
                            StatusCode::OK,
                            [("content-type", "application/json")],
                            json!({
                                "kind": "snapshot",
                                "complete": true,
                                "cursor": "ep:1",
                                "tasks": [t]
                            })
                            .to_string(),
                        )
                    }
                }
            }),
        )
        .route(
            "/v1/projects/old/next-key",
            post(|State(c): State<OldCounters>| async move {
                c.next_key_calls.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }),
        )
        .route(
            "/v1/projects/old/tasks/{uid}",
            get({
                let t = existing_json.clone();
                move || {
                    let t = t.clone();
                    async move {
                        (
                            StatusCode::OK,
                            [("content-type", "application/json")],
                            json!({
                                "revision": "rev-old-1",
                                "task": t
                            })
                            .to_string(),
                        )
                    }
                }
            })
            .put(|State(c): State<OldCounters>| async move {
                c.put_task_calls.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }),
        )
        .with_state(counters.clone());
    let old_server = TestServer::start(old_router);
    ok(
        &home,
        &[
            "project",
            "add",
            "old",
            "--backend",
            "remote",
            "--url",
            &old_server.url,
            "--token",
            TOKEN,
        ],
    );
    let add_err = fail(
        &home,
        &[
            "--project",
            "old",
            "add",
            "Child on old",
            "--parent",
            "OLD-1",
        ],
    );
    assert!(
        add_err.contains("update `cadet-server`"),
        "new client against old server must ask to update server: {add_err}"
    );
    assert_eq!(counters.next_key_calls.load(Ordering::SeqCst), 0);
    assert_eq!(counters.put_task_calls.load(Ordering::SeqCst), 0);

    // Direct RemoteBackend::put with a parent also refuses cold without touching server writes.
    let cold = RemoteBackend::new(&old_server.url, "old", TOKEN).unwrap();
    let mut t_with_parent = child_task.clone();
    t_with_parent.uid = TaskUid::generate();
    t_with_parent.key = TaskKey::new("OLD", 2);
    t_with_parent.parent = Some(existing_uid);
    let cold_err = cold
        .put(t_with_parent, None, Default::default())
        .unwrap_err()
        .to_string();
    assert!(cold_err.contains("update `cadet-server`"), "{cold_err}");
    assert_eq!(counters.put_task_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn thousand_tasks_across_three_projects_lists_and_trees_fast() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let p1 = dir.path().join("p1.db");
    let p2 = dir.path().join("p2.db");
    let p3 = dir.path().join("p3.db");
    setup_local(&home, "p1", "ONE", "local-db", &p1);
    setup_local(&home, "p2", "TWO", "local-db", &p2);
    setup_local(&home, "p3", "THR", "local-db", &p3);

    // Populate 1000 tasks across 3 local-db projects (10 epics -> 90 mid-level -> 900 leaves).
    let b1 = cadet_backend_local_db::LocalDbBackend::open(&p1).unwrap();
    let b2 = cadet_backend_local_db::LocalDbBackend::open(&p2).unwrap();
    let b3 = cadet_backend_local_db::LocalDbBackend::open(&p3).unwrap();
    let now = jiff::Timestamp::now();
    let make = |prefix: &str, num: u32, title: &str, state: &str, parent: Option<TaskUid>| Task {
        uid: TaskUid::generate(),
        key: TaskKey::new(prefix, num),
        title: title.into(),
        state: state.into(),
        created: now,
        updated: now,
        due: None,
        priority: Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent,
        fields: Default::default(),
        body: String::new(),
    };
    let mut epics = Vec::new();
    for i in 1..=10 {
        let t = make("ONE", i, &format!("Epic {i}"), "todo", None);
        b1.put(t.clone(), None, Default::default()).unwrap();
        epics.push(t.uid);
    }
    let mut mids = Vec::new();
    for i in 0..90 {
        let parent = epics[i % 10].clone();
        let t = make(
            "TWO",
            (i + 1) as u32,
            &format!("Mid {}", i + 1),
            "todo",
            Some(parent),
        );
        b2.put(t.clone(), None, Default::default()).unwrap();
        mids.push(t.uid);
    }
    for i in 0..900 {
        let parent = mids[i % 90].clone();
        let state = if i % 3 == 0 { "done" } else { "todo" };
        let t = make(
            "THR",
            (i + 1) as u32,
            &format!("Leaf {}", i + 1),
            state,
            Some(parent),
        );
        b3.put(t, None, Default::default()).unwrap();
    }
    drop((b1, b2, b3));

    // Warm reconcile once, then time `tree --all-projects` and `ls`.
    ok(&home, &["ls", "--all-projects"]);

    let start_tree = Instant::now();
    let tree_json: Value =
        serde_json::from_str(&ok(&home, &["tree", "--all-projects", "--all", "--json"])).unwrap();
    let tree_elapsed = start_tree.elapsed();

    let start_ls = Instant::now();
    let ls_out = ok(&home, &["--project", "p1", "ls"]);
    let ls_elapsed = start_ls.elapsed();

    assert_eq!(tree_json["roots"].as_array().unwrap().len(), 10);
    assert_eq!(tree_json["roots"][0]["sub_tasks"]["total"], 99);
    assert_eq!(tree_json["roots"][0]["sub_tasks"]["done"], 30);
    assert!(
        ls_out.contains("ONE-1") && ls_out.contains("[30/99]"),
        "{ls_out}"
    );
    assert!(
        tree_elapsed.as_secs_f64() < 5.0,
        "1000-task tree took too long: {tree_elapsed:?}"
    );
    assert!(
        ls_elapsed.as_secs_f64() < 5.0,
        "1000-task ls took too long: {ls_elapsed:?}"
    );
}

#[test]
fn configured_server_three_levels_across_two_projects_and_old_client_preserves_parent() {
    let dir = TempDir::new().unwrap();
    let studio = dir.path().join("studio");
    let p1_dir = dir.path().join("p1");
    let p2_dir = dir.path().join("p2");
    setup_local(&studio, "p1", "ONE", "markdown", &p1_dir);
    setup_local(&studio, "p2", "TWO", "local-db", &p2_dir.join("p2.db"));

    let storage = Arc::new(
        ConfiguredStorage::open(studio.clone(), Some(&["p1".into(), "p2".into()])).unwrap(),
    );
    let server = TestServer::start_storage(storage);

    let client = dir.path().join("client");
    ok_stdin(
        &client,
        &[
            "source",
            "add",
            "studio",
            "--url",
            &server.url,
            "--token-stdin",
        ],
        &format!("{TOKEN}\n"),
    );

    // 3 levels across 2 projects through the configured server!
    ok(&client, &["--project", "studio/p1", "add", "Server Epic"]);
    ok(
        &client,
        &[
            "--project",
            "studio/p2",
            "add",
            "Server Child",
            "--parent",
            "studio/p1/ONE-1",
        ],
    );
    ok(
        &client,
        &[
            "--project",
            "studio/p1",
            "add",
            "Server Grandchild",
            "--parent",
            "studio/p2/TWO-1",
        ],
    );

    let ls_p1 = ok(&client, &["--project", "studio/p1", "ls"]);
    assert!(
        ls_p1.contains("ONE-1") && ls_p1.contains("[0/2]"),
        "{ls_p1}"
    );
    let tree = ok(&client, &["tree", "studio/p1/ONE-1"]);
    assert!(
        tree.contains("ONE-1") && tree.contains("TWO-1") && tree.contains("ONE-2"),
        "{tree}"
    );

    // Closing parent through server refuses listing open descendants across both projects.
    let close_err = fail(&client, &["done", "studio/p1/ONE-1"]);
    assert!(
        close_err.contains("TWO-1") && close_err.contains("ONE-2"),
        "{close_err}"
    );
    ok(&client, &["done", "studio/p1/ONE-1", "--force"]);

    // Literal old client edit on configured server (no parent_aware, revision without parent) preserves ONE-2's parent!
    let grand_show: Value =
        serde_json::from_str(&ok(&client, &["show", "studio/p1/ONE-2", "--json"])).unwrap();
    let grand_uid = grand_show["task"]["uid"].as_str().unwrap().to_string();
    let child_show: Value =
        serde_json::from_str(&ok(&client, &["show", "studio/p2/TWO-1", "--json"])).unwrap();
    let child_uid = child_show["task"]["uid"].as_str().unwrap().to_string();
    let grand_task = Task {
        uid: TaskUid::parse(&grand_uid).unwrap(),
        key: TaskKey::parse("ONE-2").unwrap(),
        title: "Server Grandchild".into(),
        state: "todo".into(),
        created: grand_show["task"]["created"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        updated: grand_show["task"]["updated"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        due: None,
        priority: Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: Some(TaskUid::parse(&child_uid).unwrap()),
        fields: Default::default(),
        body: String::new(),
    };
    let old_rev = revision_without_parent(&grand_task);
    let old_put = json!({
        "task": {
            "uid": grand_uid,
            "key": "ONE-2",
            "title": "Old client configured edit",
            "state": "todo",
            "created": grand_show["task"]["created"].as_str().unwrap(),
            "updated": "2026-12-26T13:00:00Z",
            "due": null,
            "priority": "normal",
            "tags": [],
            "renumbered_from": null,
            "possible_duplicate_of": null,
            "depends_on": [],
            "fields": {},
            "body": ""
        },
        "expected_revision": old_rev.as_str(),
        "operation": "edit",
        "set": ["title"]
    });
    let resp = ureq::put(&format!("{}/v1/projects/p1/tasks/{grand_uid}", server.url))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .send_json(old_put)
        .unwrap();
    assert_eq!(resp.status(), 200);
    let after: Value =
        serde_json::from_str(&ok(&client, &["show", "studio/p1/ONE-2", "--json"])).unwrap();
    assert_eq!(after["task"]["title"], "Old client configured edit");
    assert_eq!(
        after["task"]["parent"]["key"], "TWO-1",
        "old client edit on configured server MUST preserve parent"
    );
}

#[test]
fn review_fixes_tree_filtering_json_show_undo_delete_and_state_migration() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let main_dir = dir.path().join("main");
    let other_dir = dir.path().join("other");
    setup_local(&home, "main", "MN", "markdown", &main_dir);
    setup_local(&home, "other", "OT", "markdown", &other_dir);

    // Declare a custom field on `main` to verify `show` keeps sub-tasks grouped under `sub-tasks:`.
    let main_toml_path = main_dir.join("project.toml");
    let main_toml = std::fs::read_to_string(&main_toml_path).unwrap();
    std::fs::write(
        &main_toml_path,
        format!("{main_toml}\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n"),
    )
    .unwrap();

    ok(
        &home,
        &["--project", "main", "add", "Epic", "--set", "owner=alice"],
    );
    ok(
        &home,
        &["--project", "main", "add", "Open child", "--parent", "MN-1"],
    );
    ok(
        &home,
        &["--project", "main", "add", "Done child", "--parent", "MN-1"],
    );
    ok(&home, &["done", "MN-3"]);

    // 1) `tree <key>` respects `--all`: hides completed MN-3 by default, shows it with `--all`.
    let tree_open = ok(&home, &["tree", "MN-1"]);
    assert!(
        tree_open.contains("MN-1") && tree_open.contains("MN-2") && !tree_open.contains("MN-3"),
        "tree without --all should hide completed sub-tree:\n{tree_open}"
    );
    let tree_all = ok(&home, &["tree", "MN-1", "--all"]);
    assert!(
        tree_all.contains("MN-1") && tree_all.contains("MN-2") && tree_all.contains("MN-3"),
        "tree --all should include completed sub-tree:\n{tree_all}"
    );

    // 2) `tree --json` populates `project` on local nodes and nests `children`.
    let tree_json: Value =
        serde_json::from_str(&ok(&home, &["tree", "MN-1", "--all", "--json"])).unwrap();
    let root = &tree_json["roots"][0];
    assert_eq!(root["project"], "main");
    assert_eq!(root["key"], "MN-1");
    let children = root["children"].as_array().unwrap();
    assert_eq!(children.len(), 2);
    assert_eq!(children[0]["project"], "main");

    // 3) `show` puts `sub-tasks:` after custom fields so indented children stay right under `sub-tasks:`.
    let show_out = ok(&home, &["show", "MN-1"]);
    let owner_pos = show_out.find("owner:").expect("owner line missing");
    let sub_pos = show_out.find("sub-tasks:").expect("sub-tasks line missing");
    assert!(
        owner_pos < sub_pos,
        "custom fields must appear before sub-tasks block:\n{show_out}"
    );

    // 3b) `claim --json` includes parent/sub_tasks hierarchy fields.
    let mn2_show: Value = serde_json::from_str(&ok(&home, &["show", "MN-2", "--json"])).unwrap();
    let mn2_uid = mn2_show["task"]["uid"].as_str().unwrap();
    let claim_json: Value = serde_json::from_str(&ok(
        &home,
        &[
            "claim", "MN-2", "--uid", mn2_uid, "--owner", "bob", "--from", "todo", "--to", "doing",
            "--json",
        ],
    ))
    .unwrap();
    assert_eq!(claim_json["task"]["parent"]["key"], "MN-1");
    ok(
        &home,
        &[
            "release", "MN-2", "--uid", mn2_uid, "--owner", "bob", "--from", "doing", "--to",
            "todo",
        ],
    );

    // 4) Unrelated project with internal sub-tasks broken on disk:
    //    - undoing a title edit on MN-2 (parent unchanged) still succeeds,
    //    - closing a childless task MN-4 still succeeds,
    //    - deleting MN-4 refuses because `other` has cached parents and cannot be read.
    ok(&home, &["--project", "other", "add", "Other root"]);
    ok(
        &home,
        &[
            "--project",
            "other",
            "add",
            "Other child",
            "--parent",
            "OT-1",
        ],
    );
    ok(&home, &["--project", "main", "add", "Childless task"]);
    ok(&home, &["set", "MN-2", "title=Open child edited"]);
    let saved_other_toml = std::fs::read_to_string(other_dir.join("project.toml")).unwrap();
    std::fs::write(other_dir.join("project.toml"), "broken [[[").unwrap();

    let undo_preview = fail(&home, &["--project", "main", "undo"]);
    let op_id = undo_preview
        .split("--op ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .trim_end_matches('`')
        .to_string();
    ok(&home, &["--project", "main", "undo", "--op", &op_id]);
    let after_undo: Value = serde_json::from_str(&ok(&home, &["show", "MN-2", "--json"])).unwrap();
    assert_eq!(after_undo["task"]["title"], "Open child");
    assert_eq!(after_undo["task"]["parent"]["key"], "MN-1");

    ok(&home, &["done", "MN-4"]);

    let rm_unreadable_err = fail(&home, &["rm", "MN-4"]);
    assert!(
        rm_unreadable_err.contains("other") && rm_unreadable_err.contains("cannot check"),
        "rm must fail closed when peer with parents is unreadable: {rm_unreadable_err}"
    );
    std::fs::write(other_dir.join("project.toml"), saved_other_toml).unwrap();

    // 5) `parent remove` on a non-ULID user `parent:` line refuses cleanly and leaves the line intact.
    ok(&home, &["--project", "main", "add", "Note task"]);
    let note_file = std::fs::read_dir(&main_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.extension().and_then(|e| e.to_str()) == Some("md")
                && std::fs::read_to_string(p)
                    .map(|s| s.contains("key: MN-5"))
                    .unwrap_or(false)
        })
        .expect("MN-5 file");
    let raw = std::fs::read_to_string(&note_file).unwrap();
    let with_note = raw.replacen("\n---\n", "\nparent: \"[[Quarterly Plan]]\"\n---\n", 1);
    std::fs::write(&note_file, with_note).unwrap();
    let rm_parent_err = fail(&home, &["parent", "remove", "MN-5"]);
    assert!(
        rm_parent_err.contains("non-task `parent` line"),
        "{rm_parent_err}"
    );
    let still_raw = std::fs::read_to_string(&note_file).unwrap();
    assert!(still_raw.contains("parent: \"[[Quarterly Plan]]\""));

    // 6) Remote standalone server:
    //    - `rm REM-1 REM-2` (parent listed before child) deletes child first and succeeds,
    //    - `project state rm doing --move-to done` migrates a parent with open sub-tasks,
    //    - `transfer_from` with a nonexistent parent UID is refused with HTTP 409.
    let db_path = dir.path().join("srv.db");
    let storage = Arc::new(SqliteStorage::open(&db_path, 3600).unwrap());
    let server = TestServer::start_storage(storage);
    let rhome = dir.path().join("rhome");
    ok(
        &rhome,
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
    ok(&rhome, &["--project", "rem", "add", "Del parent"]);
    ok(
        &rhome,
        &["--project", "rem", "add", "Del child", "--parent", "REM-1"],
    );
    ok(&rhome, &["rm", "REM-1", "REM-2"]);

    ok(
        &rhome,
        &[
            "--project",
            "rem",
            "add",
            "State parent",
            "--state",
            "doing",
        ],
    );
    ok(
        &rhome,
        &[
            "--project",
            "rem",
            "add",
            "State child",
            "--parent",
            "REM-3",
        ],
    );
    ok(
        &rhome,
        &[
            "--project",
            "rem",
            "project",
            "state",
            "rm",
            "doing",
            "--move-to",
            "done",
        ],
    );
    let migrated: Value = serde_json::from_str(&ok(&rhome, &["show", "REM-3", "--json"])).unwrap();
    assert_eq!(migrated["task"]["state"], "done");

    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let bad_uid = TaskUid::generate();
    let missing_parent_uid = TaskUid::generate();
    let bad_transfer = json!({
        "task": {
            "uid": bad_uid.as_str(),
            "key": "REM-99",
            "title": "Transferred bad parent",
            "state": "todo",
            "created": "2026-12-26T12:00:00Z",
            "updated": "2026-12-26T12:00:00Z",
            "due": null,
            "priority": "normal",
            "tags": [],
            "renumbered_from": null,
            "possible_duplicate_of": null,
            "depends_on": [],
            "parent": missing_parent_uid.as_str(),
            "fields": {},
            "body": ""
        },
        "transfer_from": "other/OTH-1",
        "parent_aware": true
    });
    let resp = agent
        .put(&format!(
            "{}/v1/projects/rem/tasks/{}",
            server.url,
            bad_uid.as_str()
        ))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .send_json(bad_transfer)
        .unwrap();
    assert_eq!(resp.status(), 409);
    let bad_body: Value = resp.into_body().read_json().unwrap();
    assert!(
        bad_body["message"]
            .as_str()
            .unwrap()
            .contains("does not exist"),
        "{bad_body}"
    );
}

#[test]
fn interrupted_transfer_with_sub_tasks_resumes_all_remaining_and_supports_dry_run_and_cancel() {
    let dir = TempDir::new().unwrap();
    let srv_db = dir.path().join("srv.db");
    let storage = Arc::new(SqliteStorage::open(&srv_db, 3600).unwrap());

    let put_count = Arc::new(AtomicUsize::new(0));
    let kill_at_put = Arc::new(AtomicUsize::new(0));
    let target_pid = Arc::new(AtomicU32::new(0));

    let pc = put_count.clone();
    let kap = kill_at_put.clone();
    let tpid = target_pid.clone();

    let inner = build_router(AppState::new(storage, TOKEN.into(), 2 * 1024 * 1024));
    let router = inner.layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let pc = pc.clone();
            let kap = kap.clone();
            let tpid = tpid.clone();
            async move {
                if req.method() == axum::http::Method::PUT && req.uri().path().contains("/tasks/") {
                    let n = pc.fetch_add(1, Ordering::SeqCst) + 1;
                    let target = kap.load(Ordering::SeqCst);
                    if target > 0 && n == target {
                        let pid = tpid.swap(0, Ordering::SeqCst);
                        if pid > 0 {
                            let _ = std::process::Command::new("kill")
                                .args(["-9", &pid.to_string()])
                                .status();
                        }
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                }
                next.run(req).await
            }
        },
    ));
    let server = TestServer::start(router);

    let home = dir.path().join("home");
    let loc_dir = dir.path().join("loc");
    setup_local(&home, "loc", "LOC", "markdown", &loc_dir);
    ok(
        &home,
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
            "--prefix",
            "WRK",
        ],
    );

    // Create LOC-1 with 6 sub-tasks across 2 levels (3 direct + 3 grandchildren).
    ok(&home, &["--project", "loc", "add", "Root epic"]);
    ok(
        &home,
        &["--project", "loc", "add", "Child A", "--parent", "LOC-1"],
    );
    ok(
        &home,
        &["--project", "loc", "add", "Child B", "--parent", "LOC-1"],
    );
    ok(
        &home,
        &["--project", "loc", "add", "Child C", "--parent", "LOC-1"],
    );
    ok(
        &home,
        &["--project", "loc", "add", "Grand 1", "--parent", "LOC-2"],
    );
    ok(
        &home,
        &["--project", "loc", "add", "Grand 2", "--parent", "LOC-2"],
    );
    ok(
        &home,
        &["--project", "loc", "add", "Grand 3", "--parent", "LOC-3"],
    );

    // Kill the real `cadet transfer` child process right when the 2nd PUT arrives (after LOC-1 finished moving!).
    put_count.store(0, Ordering::SeqCst);
    kill_at_put.store(2, Ordering::SeqCst);
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin!("cadet"))
        .env("CADET_HOME", &home)
        .env_remove("CADET_PROJECT")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "--project",
            "loc",
            "transfer",
            "LOC-1",
            "--with-sub-tasks",
            "--to",
            "work",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    target_pid.store(child.id(), Ordering::SeqCst);
    let killed_out = child.wait_with_output().unwrap();
    assert!(
        !killed_out.status.success(),
        "first transfer run should have been SIGKILLed after item 1"
    );
    kill_at_put.store(0, Ordering::SeqCst);

    // Verify LOC-1 already moved to `work` while all 6 sub-tasks remain in `loc`.
    let loc_ls_mid = ok(&home, &["--project", "loc", "ls"]);
    assert!(!loc_ls_mid.contains("LOC-1"), "{loc_ls_mid}");
    for k in ["LOC-2", "LOC-3", "LOC-4", "LOC-5", "LOC-6", "LOC-7"] {
        assert!(
            loc_ls_mid.contains(k),
            "expected {k} still in loc:\n{loc_ls_mid}"
        );
    }

    // Resuming without `--with-sub-tasks` refuses clearly.
    let no_flag_err = fail(
        &home,
        &["--project", "loc", "transfer", "LOC-1", "--to", "work"],
    );
    assert!(no_flag_err.contains("--with-sub-tasks"), "{no_flag_err}");

    // `--dry-run` on resume shows LOC-1 already moved AND all 6 remaining sub-tasks.
    let dry = ok(
        &home,
        &[
            "--project",
            "loc",
            "transfer",
            "LOC-1",
            "--with-sub-tasks",
            "--to",
            "work",
            "--dry-run",
        ],
    );
    assert!(
        dry.contains("LOC-1") && dry.contains("already moved"),
        "{dry}"
    );
    for k in ["LOC-2", "LOC-3", "LOC-4", "LOC-5", "LOC-6", "LOC-7"] {
        assert!(dry.contains(k), "dry-run must include {k}:\n{dry}");
    }

    // Re-running the exact same command finishes ALL 6 remaining sub-tasks and exits 0!
    let resumed = ok(
        &home,
        &[
            "--project",
            "loc",
            "transfer",
            "LOC-1",
            "--with-sub-tasks",
            "--to",
            "work",
        ],
    );
    assert!(
        resumed.contains("LOC-1") && resumed.contains("already moved"),
        "{resumed}"
    );
    for k in ["LOC-2", "LOC-3", "LOC-4", "LOC-5", "LOC-6", "LOC-7"] {
        assert!(resumed.contains(k), "resume must transfer {k}:\n{resumed}");
    }

    // Nothing remains in `loc`, and all 7 tasks are intact in `work` with full 3-level hierarchy.
    let loc_after = ok(&home, &["--project", "loc", "ls"]);
    assert_eq!(loc_after.trim(), "no tasks");
    let work_tree: Value =
        serde_json::from_str(&ok(&home, &["--project", "work", "tree", "--json"])).unwrap();
    assert_eq!(work_tree["roots"].as_array().unwrap().len(), 1);
    assert_eq!(work_tree["roots"][0]["sub_tasks"]["total"], 6);

    // Second interrupted batch: test `--cancel` after item 1 moved cleanly between items.
    ok(&home, &["--project", "loc", "add", "Cancel root"]);
    ok(
        &home,
        &[
            "--project",
            "loc",
            "add",
            "Cancel child",
            "--parent",
            "LOC-8",
        ],
    );
    ok(
        &home,
        &[
            "--project",
            "loc",
            "add",
            "Cancel grand",
            "--parent",
            "LOC-9",
        ],
    );
    put_count.store(0, Ordering::SeqCst);
    kill_at_put.store(2, Ordering::SeqCst);
    let child2 = std::process::Command::new(assert_cmd::cargo::cargo_bin!("cadet"))
        .env("CADET_HOME", &home)
        .env_remove("CADET_PROJECT")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "--project",
            "loc",
            "transfer",
            "LOC-8",
            "--with-sub-tasks",
            "--to",
            "work",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    target_pid.store(child2.id(), Ordering::SeqCst);
    let killed2 = child2.wait_with_output().unwrap();
    assert!(!killed2.status.success());
    kill_at_put.store(0, Ordering::SeqCst);

    // While batch is unfinished, editing LOC-9 is blocked; `--cancel LOC-8` closes the unfinished batch.
    let blocked_edit = fail(&home, &["set", "LOC-9", "title=Should block"]);
    assert!(
        blocked_edit.contains("unfinished transfer"),
        "{blocked_edit}"
    );
    let cancel_out = ok(
        &home,
        &["--project", "loc", "transfer", "--cancel", "LOC-8"],
    );
    assert!(cancel_out.contains("cancelled"), "{cancel_out}");
    ok(&home, &["set", "LOC-9", "title=Now editable"]);
}

#[test]
fn held_project_lock_does_not_delay_other_project_locally_or_through_server() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let alpha_dir = dir.path().join("alpha");
    let beta_dir = dir.path().join("beta");
    setup_local(&home, "alpha", "ALF", "markdown", &alpha_dir);
    setup_local(&home, "beta", "BET", "markdown", &beta_dir);

    for pdir in [&alpha_dir, &beta_dir] {
        let p = pdir.join("project.toml");
        let raw = std::fs::read_to_string(&p).unwrap();
        std::fs::write(
            &p,
            format!("{raw}\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n"),
        )
        .unwrap();
    }

    ok(&home, &["--project", "alpha", "add", "Alpha task 1"]);
    ok(&home, &["--project", "alpha", "add", "Alpha task 2"]);
    ok(&home, &["--project", "beta", "add", "Beta task 1"]);
    ok(&home, &["--project", "beta", "add", "Beta child 1"]);
    let bet_show: Value = serde_json::from_str(&ok(&home, &["show", "BET-1", "--json"])).unwrap();
    let bet_uid = bet_show["task"]["uid"].as_str().unwrap().to_string();

    let alpha_lock = cadet_registry::lock_project(&home, "alpha", |_| {}).unwrap();
    let local_waiter_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let local_waiter_done_bg = Arc::clone(&local_waiter_done);
    let home_bg = home.clone();
    let waiter = std::thread::spawn(move || {
        let out = ok(&home_bg, &["done", "ALF-1"]);
        local_waiter_done_bg.store(true, std::sync::atomic::Ordering::SeqCst);
        out
    });
    std::thread::sleep(std::time::Duration::from_millis(150));

    let t0 = Instant::now();
    ok(&home, &["set", "BET-1", "title=Fast local"]);
    ok(&home, &["parent", "set", "BET-2", "BET-1"]);
    ok(&home, &["done", "BET-2"]);
    ok(
        &home,
        &[
            "claim", "BET-1", "--uid", &bet_uid, "--owner", "alice", "--from", "todo", "--to",
            "doing",
        ],
    );
    ok(&home, &["done", "BET-1"]);
    let elapsed_local = t0.elapsed();
    assert!(
        !local_waiter_done.load(std::sync::atomic::Ordering::SeqCst),
        "alpha waiter must remain blocked while alpha_lock is held"
    );
    drop(alpha_lock);
    waiter.join().unwrap();
    assert!(
        elapsed_local.as_secs_f64() < 10.0,
        "local beta operations were delayed by alpha lock: {elapsed_local:?}"
    );

    // 2) Configured server: hold `alpha` lock while a client `done studio/alpha/ALF-2` waits on it; `beta` through server must run fast!
    ok(&home, &["--project", "beta", "add", "Beta server task"]);
    ok(&home, &["--project", "beta", "add", "Beta server child"]);
    let bet3_show: Value = serde_json::from_str(&ok(&home, &["show", "BET-3", "--json"])).unwrap();
    let bet3_uid = bet3_show["task"]["uid"].as_str().unwrap().to_string();

    let storage = Arc::new(
        ConfiguredStorage::open(home.clone(), Some(&["alpha".into(), "beta".into()])).unwrap(),
    );
    let server = TestServer::start_storage(storage);
    let client = dir.path().join("client");
    ok_stdin(
        &client,
        &[
            "source",
            "add",
            "studio",
            "--url",
            &server.url,
            "--token-stdin",
        ],
        &format!("{TOKEN}\n"),
    );

    let alpha_lock = cadet_registry::lock_project(&home, "alpha", |_| {}).unwrap();
    let srv_waiter_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let srv_waiter_done_bg = Arc::clone(&srv_waiter_done);
    let client_bg = client.clone();
    let srv_waiter = std::thread::spawn(move || {
        let out = ok(&client_bg, &["done", "studio/alpha/ALF-2"]);
        srv_waiter_done_bg.store(true, std::sync::atomic::Ordering::SeqCst);
        out
    });
    std::thread::sleep(std::time::Duration::from_millis(150));

    let t1 = Instant::now();
    ok(&client, &["set", "studio/beta/BET-3", "title=Fast server"]);
    ok(
        &client,
        &["parent", "set", "studio/beta/BET-4", "studio/beta/BET-3"],
    );
    ok(&client, &["done", "studio/beta/BET-4"]);
    ok(
        &client,
        &[
            "claim",
            "studio/beta/BET-3",
            "--uid",
            &bet3_uid,
            "--owner",
            "alice",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
    );
    ok(&client, &["done", "studio/beta/BET-3"]);
    let elapsed_server = t1.elapsed();
    assert!(
        !srv_waiter_done.load(std::sync::atomic::Ordering::SeqCst),
        "server alpha waiter must remain blocked while alpha_lock is held"
    );
    drop(alpha_lock);
    srv_waiter.join().unwrap();
    assert!(
        elapsed_server.as_secs_f64() < 10.0,
        "server beta operations were delayed by alpha lock: {elapsed_server:?}"
    );
}

#[test]
fn unreadable_unshared_project_with_no_links_does_not_block_close_through_server() {
    let dir = TempDir::new().unwrap();
    let studio = dir.path().join("studio");
    let shared_dir = dir.path().join("shared");
    let missing_dir = dir.path().join("missing_unshared");
    setup_local(&studio, "shared", "SHR", "markdown", &shared_dir);
    setup_local(&studio, "unshared", "UNS", "markdown", &missing_dir);

    ok(&studio, &["--project", "shared", "add", "First task"]);
    ok(&studio, &["--project", "shared", "add", "Second task"]);
    ok(&studio, &["--project", "shared", "add", "Third task"]);

    // Case A: unshared project folder missing, never indexed, zero parent links anywhere.
    std::fs::remove_dir_all(&missing_dir).unwrap();

    let storage =
        Arc::new(ConfiguredStorage::open(studio.clone(), Some(&["shared".into()])).unwrap());
    let server = TestServer::start_storage(storage);
    let client = dir.path().join("client");
    ok_stdin(
        &client,
        &[
            "source",
            "add",
            "studio",
            "--url",
            &server.url,
            "--token-stdin",
        ],
        &format!("{TOKEN}\n"),
    );

    // New client closes SHR-1 cleanly without --force.
    ok(&client, &["done", "studio/shared/SHR-1"]);

    // Old wire client (no parent_aware, no allow_open_sub_tasks) closes SHR-2 cleanly too!
    let shr2_show: Value =
        serde_json::from_str(&ok(&client, &["show", "studio/shared/SHR-2", "--json"])).unwrap();
    let shr2_uid = shr2_show["task"]["uid"].as_str().unwrap();
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let got: Value = agent
        .get(&format!(
            "{}/v1/projects/shared/tasks/{shr2_uid}",
            server.url
        ))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .call()
        .unwrap()
        .into_body()
        .read_json()
        .unwrap();
    let old_close = json!({
        "task": {
            "uid": shr2_uid,
            "key": "SHR-2",
            "title": "Second task",
            "state": "done",
            "created": shr2_show["task"]["created"].as_str().unwrap(),
            "updated": "2026-12-26T12:05:00Z",
            "due": null,
            "priority": "normal",
            "tags": [],
            "renumbered_from": null,
            "possible_duplicate_of": null,
            "depends_on": [],
            "fields": {},
            "body": ""
        },
        "expected_revision": got["revision"].as_str().unwrap(),
        "operation": "edit",
        "set": ["state"]
    });
    let resp = agent
        .put(&format!(
            "{}/v1/projects/shared/tasks/{shr2_uid}",
            server.url
        ))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .send_json(old_close)
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Case B: a second unshared project HAS its own internal parent link (cached in index.db,
    // unrelated to `shared`), and then its folder becomes unreadable. Closing SHR-3 still succeeds.
    let unshared2_dir = dir.path().join("unshared2");
    setup_local(&studio, "unshared2", "U2", "markdown", &unshared2_dir);
    ok(&studio, &["--project", "unshared2", "add", "U2 parent"]);
    ok(
        &studio,
        &[
            "--project",
            "unshared2",
            "add",
            "U2 child",
            "--parent",
            "U2-1",
        ],
    );
    std::fs::remove_dir_all(&unshared2_dir).unwrap();
    ok(&client, &["done", "studio/shared/SHR-3"]);
}

#[test]
fn edit_guards_notice_scoping_sqlite_unrelated_config_cross_project_transfer_and_undo_guards() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let alpha_dir = dir.path().join("alpha");
    let beta_dir = dir.path().join("beta");
    let gamma_dir = dir.path().join("gamma");
    setup_local(&home, "alpha", "ALF", "markdown", &alpha_dir);
    setup_local(&home, "beta", "BET", "markdown", &beta_dir);
    setup_local(&home, "gamma", "GAM", "markdown", &gamma_dir);

    ok(&home, &["--project", "alpha", "add", "Epic"]);
    ok(
        &home,
        &["--project", "alpha", "add", "Child", "--parent", "ALF-1"],
    );
    ok(&home, &["--project", "alpha", "add", "Other epic"]);
    let child_show: Value = serde_json::from_str(&ok(&home, &["show", "ALF-2", "--json"])).unwrap();
    let child_uid = child_show["task"]["uid"].as_str().unwrap().to_string();

    let close_editor = dir.path().join("close_editor.sh");
    std::fs::write(
        &close_editor,
        "#!/bin/sh\nsed 's/^state: todo$/state: done/' \"$1\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&close_editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let edit_close = Command::new(assert_cmd::cargo::cargo_bin!("cadet"))
        .env("CADET_HOME", &home)
        .env_remove("CADET_PROJECT")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("EDITOR", &close_editor)
        .args(["edit", "ALF-1"])
        .output()
        .unwrap();
    assert!(!edit_close.status.success());
    let edit_close_err = String::from_utf8_lossy(&edit_close.stderr);
    assert!(
        edit_close_err.contains("cannot close ALF-1")
            && edit_close_err.contains("cadet done ALF-1 --force"),
        "{edit_close_err}"
    );

    let loop_editor = dir.path().join("loop_editor.sh");
    std::fs::write(
        &loop_editor,
        format!(
            "#!/bin/sh\nawk 'BEGIN{{done=0}} /^---$/ && NR>1 && !done {{print \"parent: {child_uid}\"; done=1}} {{print}}' \"$1\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&loop_editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let edit_loop = Command::new(assert_cmd::cargo::cargo_bin!("cadet"))
        .env("CADET_HOME", &home)
        .env_remove("CADET_PROJECT")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("EDITOR", &loop_editor)
        .args(["edit", "ALF-1"])
        .output()
        .unwrap();
    assert!(!edit_loop.status.success());
    let edit_loop_err = String::from_utf8_lossy(&edit_loop.stderr);
    assert!(edit_loop_err.contains("parent cycle"), "{edit_loop_err}");

    ok(&home, &["--project", "gamma", "add", "Lonely task"]);
    let saved_beta_toml = std::fs::read_to_string(beta_dir.join("project.toml")).unwrap();
    std::fs::write(beta_dir.join("project.toml"), "broken [[[").unwrap();
    let (gam_ls_out, gam_ls_err) = ok_both(&home, &["--project", "gamma", "ls"]);
    assert!(gam_ls_out.contains("GAM-1"), "{gam_ls_out}");
    assert!(
        !gam_ls_err.contains("sub-task counts may be incomplete"),
        "must not print incomplete-count notice when no listed task has sub-tasks: {gam_ls_err}"
    );
    let (_, gam_show_err) = ok_both(&home, &["show", "GAM-1"]);
    assert!(
        !gam_show_err.contains("sub-task counts may be incomplete"),
        "must not print incomplete-count notice on childless show: {gam_show_err}"
    );
    let (_, gam_tree_err) = ok_both(&home, &["--project", "gamma", "tree"]);
    assert!(
        !gam_tree_err.contains("sub-task counts may be incomplete"),
        "must not print incomplete-count notice on childless tree: {gam_tree_err}"
    );
    std::fs::write(beta_dir.join("project.toml"), saved_beta_toml).unwrap();

    ok(
        &home,
        &[
            "--project",
            "beta",
            "add",
            "Middle foreign",
            "--parent",
            "ALF-1",
        ],
    );
    ok(
        &home,
        &[
            "--project",
            "alpha",
            "add",
            "Local grandchild",
            "--parent",
            "BET-1",
        ],
    );
    let all_ls = ok(&home, &["ls", "--all-projects"]);
    assert!(
        all_ls.contains("ALF-1") && all_ls.contains("[0/3]"),
        "{all_ls}"
    );
    let xfer = ok(
        &home,
        &[
            "--project",
            "alpha",
            "transfer",
            "ALF-1",
            "--with-sub-tasks",
            "--to",
            "gamma",
        ],
    );
    assert!(
        xfer.contains("ALF-1") && xfer.contains("ALF-2") && xfer.contains("ALF-4"),
        "transfer --with-sub-tasks must include local grandchild ALF-4 below foreign BET-1:\n{xfer}"
    );

    let undo_last = |project: &str| {
        let preview = fail(&home, &["--project", project, "undo"]);
        let op_id = preview
            .split("--op ")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .trim_end_matches('`')
            .to_string();
        ok(&home, &["--project", project, "undo", "--op", &op_id]);
    };

    ok(&home, &["--project", "alpha", "add", "Undo Parent 1"]); // ALF-5
    ok(&home, &["--project", "alpha", "add", "Undo Parent 2"]); // ALF-6
    ok(&home, &["--project", "alpha", "add", "Undo Child"]); // ALF-7

    // Undo of `parent set` removes parent.
    ok(&home, &["parent", "set", "ALF-7", "ALF-5"]);
    undo_last("alpha");
    let after_undo_set: Value =
        serde_json::from_str(&ok(&home, &["show", "ALF-7", "--json"])).unwrap();
    assert!(
        after_undo_set["task"].get("parent").is_none(),
        "undo of parent set should clear parent: {after_undo_set}"
    );

    // Undo of changing parent from ALF-5 to ALF-6 restores ALF-5.
    ok(&home, &["parent", "set", "ALF-7", "ALF-5"]);
    ok(&home, &["parent", "set", "ALF-7", "ALF-6"]);
    undo_last("alpha");
    let after_undo_change: Value =
        serde_json::from_str(&ok(&home, &["show", "ALF-7", "--json"])).unwrap();
    assert_eq!(after_undo_change["task"]["parent"]["key"], "ALF-5");

    // Undo of reopen (done --force -> mv todo -> undo) is refused while ALF-7 is open!
    ok(&home, &["done", "ALF-5", "--force"]);
    ok(&home, &["mv", "ALF-5", "todo"]);
    let undo_reopen_err = fail(&home, &["--project", "alpha", "undo"]);
    assert!(
        undo_reopen_err.contains("cannot close ALF-5") && undo_reopen_err.contains("ALF-7"),
        "undo of reopen must refuse closing parent with open sub-task: {undo_reopen_err}"
    );

    // Undo of `add` is refused when another project added a sub-task pointing to it since!
    ok(&home, &["--project", "alpha", "add", "Fresh parent"]); // ALF-8
    ok(
        &home,
        &[
            "--project",
            "beta",
            "add",
            "Child of fresh",
            "--parent",
            "ALF-8",
        ],
    );
    let undo_add_err = fail(&home, &["--project", "alpha", "undo"]);
    assert!(
        undo_add_err.contains("cannot delete ALF-8") && undo_add_err.contains("BET-2"),
        "undo of add must refuse deleting task that now has sub-task: {undo_add_err}"
    );

    let db_path = dir.path().join("legacy_unrelated.db");
    let storage = Arc::new(SqliteStorage::open(&db_path, 3600).unwrap());
    let server = TestServer::start_storage(storage);
    let rhome = dir.path().join("rhome");
    ok(
        &rhome,
        &[
            "project",
            "add",
            "good",
            "--backend",
            "remote",
            "--url",
            &server.url,
            "--token",
            TOKEN,
            "--prefix",
            "GD",
        ],
    );
    ok(&rhome, &["--project", "good", "add", "Good parent"]);
    ok(
        &rhome,
        &["--project", "good", "add", "Good child", "--parent", "GD-1"],
    );
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let legacy_toml = "[project]\nid = \"legacy\"\nprefix = \"LEG\"\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n[[fields]]\nname = \"parent\"\ntype = \"str\"\n";
        conn.execute(
            "INSERT INTO projects (id, config_toml, config_version, epoch, change_seq, prune_floor, high_water, created_at, updated_at)
             VALUES ('legacy', ?1, 1, '01ARZ3NDEKTSV4RRFFQ69G5FAV', 0, 0, 0, '2026-12-26T00:00:00Z', '2026-12-26T00:00:00Z')",
            [legacy_toml],
        )
        .unwrap();
    }
    let close_open_err = fail(&rhome, &["done", "GD-1"]);
    assert!(
        close_open_err.contains("cannot close GD-1")
            && close_open_err.contains("GD-2")
            && close_open_err.contains("cadet done GD-1 --force"),
        "unrelated legacy project must not turn close into internal error: {close_open_err}"
    );
    ok(&rhome, &["done", "GD-2"]);
    ok(&rhome, &["done", "GD-1"]);
}

#[test]
fn undo_add_succeeds_with_missing_sibling_or_unreadable_file_when_no_sub_tasks() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let one_dir = dir.path().join("one");
    let gone_dir = dir.path().join("gone");
    let linked_dir = dir.path().join("linked");
    setup_local(&home, "one", "ONE", "markdown", &one_dir);
    setup_local(&home, "gone", "GON", "markdown", &gone_dir);

    let undo_last = |project: &str| {
        let preview = fail(&home, &["--project", project, "undo"]);
        let op_id = preview
            .split("--op ")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .trim_end_matches('`')
            .to_string();
        ok(&home, &["--project", project, "undo", "--op", &op_id])
    };

    // Case A: sibling project folder is missing (never indexed, no parent links).
    std::fs::remove_dir_all(&gone_dir).unwrap();
    ok(&home, &["--project", "one", "add", "First task"]);
    ok(&home, &["--project", "one", "add", "Second task"]);
    let undone_a = undo_last("one");
    assert!(undone_a.contains("reverted"), "{undone_a}");
    let ls_a = ok(&home, &["--project", "one", "ls"]);
    assert!(ls_a.contains("ONE-1") && !ls_a.contains("ONE-2"), "{ls_a}");

    // Case B: one unreadable file in the same project (no parents anywhere).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ok(&home, &["--project", "one", "add", "Third task"]);
        assert!(one_dir.join("third-task.md").exists());
        let unreadable = one_dir.join("locked.md");
        std::fs::write(&unreadable, "---\ntitle: Locked\nstate: todo\n---\n").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        let undone_b = undo_last("one");
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&unreadable).unwrap();
        assert!(undone_b.contains("reverted"), "{undone_b}");
        assert!(
            !one_dir.join("third-task.md").exists(),
            "undone task file must be removed even with unreadable sibling file"
        );
    }

    // Case C: an unreadable peer WITH a known cached link to the undone task still refuses.
    setup_local(&home, "linked", "LNK", "markdown", &linked_dir);
    ok(&home, &["--project", "one", "add", "Linked parent"]);
    ok(
        &home,
        &[
            "--project",
            "linked",
            "add",
            "Linked child",
            "--parent",
            "ONE-4",
        ],
    );
    std::fs::remove_dir_all(&linked_dir).unwrap();
    let linked_err = fail(&home, &["--project", "one", "undo"]);
    assert!(
        linked_err.contains("cannot undo") && linked_err.contains("linked"),
        "{linked_err}"
    );
}

#[test]
fn leftover_batch_recovery_never_indexed_unshared_incomplete_and_quoted_mv_hint() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let src_dir = dir.path().join("src");
    let dst_dir = dir.path().join("dst");
    let other_dir = dir.path().join("other");
    setup_local(&home, "src", "SRC", "markdown", &src_dir);
    setup_local(&home, "dst", "DST", "markdown", &dst_dir);
    setup_local(&home, "other", "OTH", "markdown", &other_dir);

    // Give `other` a terminal state with spaces to verify quoted `cadet mv` hint.
    ok(
        &home,
        &["project", "state", "add", "won't do", "other", "--terminal"],
    );
    ok(&home, &["--project", "other", "add", "Spaced parent"]);
    ok(
        &home,
        &[
            "--project",
            "other",
            "add",
            "Spaced child",
            "--parent",
            "OTH-1",
        ],
    );
    let spaced_err = fail(&home, &["mv", "OTH-1", "won't do"]);
    assert!(
        spaced_err.contains("cadet mv OTH-1 \"won't do\" --force"),
        "{spaced_err}"
    );

    // Damaged batch file targeting `src -> dst` does not block `other`, and tells `src` it can be deleted.
    let batches_dir = home.join("transfers").join("batches");
    std::fs::create_dir_all(&batches_dir).unwrap();
    let bad_uid = TaskUid::generate();
    let bad_path = batches_dir.join(format!("{}.json", bad_uid.as_str()));
    std::fs::write(
        &bad_path,
        format!(
            "{{\"version\": 99, \"id\": \"{}\", \"source_project\": \"src\", \"target_project\": \"dst\", \"with_sub_tasks\": true, \"root_keys\": [\"SRC-1\"], \"items\": [], \"drop_fields\": false, \"created_at\": \"2026-12-26T00:00:00Z\"}}",
            bad_uid.as_str()
        ),
    )
    .unwrap();
    // Unrelated project `other` can still undo and transfer cleanly.
    ok(&home, &["--project", "other", "add", "Temp other"]);
    let preview = fail(&home, &["--project", "other", "undo"]);
    let op_id = preview
        .split("--op ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .trim_end_matches('`')
        .to_string();
    ok(&home, &["--project", "other", "undo", "--op", &op_id]);
    // Concerned project `src` refuses with explicit delete instructions.
    ok(&home, &["--project", "src", "add", "Src root"]);
    let bad_undo_err = fail(&home, &["--project", "src", "undo"]);
    assert!(
        bad_undo_err.contains("delete") && bad_undo_err.contains(&bad_path.display().to_string()),
        "{bad_undo_err}"
    );
    std::fs::remove_file(&bad_path).unwrap();

    // Resume skips a batch sub-task deleted meanwhile with a warning and finishes the batch.
    ok(
        &home,
        &[
            "--project",
            "src",
            "add",
            "Src child keep",
            "--parent",
            "SRC-1",
        ],
    );
    ok(
        &home,
        &[
            "--project",
            "src",
            "add",
            "Src child delete",
            "--parent",
            "SRC-1",
        ],
    );
    let src1_uid = serde_json::from_str::<Value>(&ok(&home, &["show", "SRC-1", "--json"])).unwrap()
        ["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();
    let src2_uid = serde_json::from_str::<Value>(&ok(&home, &["show", "SRC-2", "--json"])).unwrap()
        ["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();
    let src3_uid = serde_json::from_str::<Value>(&ok(&home, &["show", "SRC-3", "--json"])).unwrap()
        ["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();
    // Delete SRC-3 directly on disk, then simulate an open batch listing SRC-1, SRC-2, SRC-3.
    for entry in std::fs::read_dir(&src_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "md")
            && std::fs::read_to_string(&p)
                .unwrap_or_default()
                .contains(&src3_uid)
        {
            std::fs::remove_file(&p).unwrap();
        }
    }
    let batch_id = TaskUid::generate();
    let batch_file = batches_dir.join(format!("{}.json", batch_id.as_str()));
    let batch_json = json!({
        "version": 1,
        "id": batch_id.as_str(),
        "source_project": "src",
        "target_project": "dst",
        "with_sub_tasks": true,
        "root_keys": ["SRC-1"],
        "items": [
            {"uid": src1_uid, "source_key": "SRC-1"},
            {"uid": src2_uid, "source_key": "SRC-2"},
            {"uid": src3_uid, "source_key": "SRC-3"}
        ],
        "state_override": null,
        "priority_override": null,
        "drop_fields": false,
        "created_at": "2026-12-26T00:00:00Z"
    });
    std::fs::write(&batch_file, serde_json::to_vec_pretty(&batch_json).unwrap()).unwrap();
    let (resumed_out, resumed_err) = ok_both(
        &home,
        &[
            "--project",
            "src",
            "transfer",
            "SRC-1",
            "--with-sub-tasks",
            "--to",
            "dst",
        ],
    );
    assert!(
        resumed_err.contains("skipping SRC-3"),
        "expected deleted batch item warning: {resumed_err}"
    );
    assert!(
        resumed_out.contains("SRC-1") && resumed_out.contains("SRC-2"),
        "{resumed_out}"
    );
    assert!(!batch_file.exists(), "batch file should be cleared");

    // Cancel JSON excludes already-moved tasks, and cancel succeeds when the source folder is gone.
    ok(&home, &["--project", "src", "add", "Cancel keep"]);
    let src4_uid = serde_json::from_str::<Value>(&ok(&home, &["show", "SRC-4", "--json"])).unwrap()
        ["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();
    let cancel_batch_id = TaskUid::generate();
    let cancel_batch_file = batches_dir.join(format!("{}.json", cancel_batch_id.as_str()));
    let cancel_batch = json!({
        "version": 1,
        "id": cancel_batch_id.as_str(),
        "source_project": "src",
        "target_project": "dst",
        "with_sub_tasks": true,
        "root_keys": ["SRC-1"],
        "items": [
            {"uid": src1_uid, "source_key": "SRC-1"},
            {"uid": src4_uid, "source_key": "SRC-4"}
        ],
        "state_override": null,
        "priority_override": null,
        "drop_fields": false,
        "created_at": "2026-12-26T00:00:00Z"
    });
    std::fs::write(
        &cancel_batch_file,
        serde_json::to_vec_pretty(&cancel_batch).unwrap(),
    )
    .unwrap();
    let cancel_json: Value = serde_json::from_str(&ok(
        &home,
        &[
            "--project",
            "src",
            "transfer",
            "SRC-1",
            "--cancel",
            "--json",
        ],
    ))
    .unwrap();
    let cancelled = cancel_json["cancelled"].as_array().unwrap();
    assert_eq!(
        cancelled.len(),
        1,
        "already-moved SRC-1 must be omitted: {cancel_json}"
    );
    assert_eq!(cancelled[0]["source_key"], "SRC-4");

    // Delete the source folder and cancel the batch without opening the source.
    std::fs::write(
        &cancel_batch_file,
        serde_json::to_vec_pretty(&cancel_batch).unwrap(),
    )
    .unwrap();
    std::fs::remove_dir_all(&src_dir).unwrap();
    let gone_cancel = ok(
        &home,
        &["--project", "src", "transfer", "SRC-1", "--cancel"],
    );
    assert!(
        gone_cancel.contains("cancelled unfinished transfer batch"),
        "{gone_cancel}"
    );
    assert!(!cancel_batch_file.exists());

    // Never-indexed unshared project marks counts incomplete without reading it and still blocks close.
    let studio = dir.path().join("studio_unidx");
    let shared_dir = dir.path().join("shared_unidx");
    let unshared_dir = dir.path().join("unshared_unidx");
    setup_local(&studio, "shared", "SHR", "markdown", &shared_dir);
    setup_local(&studio, "unshared", "UNS", "markdown", &unshared_dir);
    ok(&studio, &["--project", "shared", "add", "Shared parent"]);
    ok(
        &studio,
        &[
            "--project",
            "shared",
            "add",
            "Visible child",
            "--parent",
            "SHR-1",
        ],
    );
    let shr1_uid = serde_json::from_str::<Value>(&ok(&studio, &["show", "SHR-1", "--json"]))
        .unwrap()["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();
    // Write a task file directly into `unshared` WITHOUT ever indexing `unshared` in studio/index.db!
    let uns_uid = TaskUid::generate();
    std::fs::write(
        unshared_dir.join("hidden-child.md"),
        format!(
            "---\nuid: {}\nkey: UNS-1\ntitle: Hidden unindexed child\nstate: todo\ncreated: 2026-12-26T00:00:00Z\nupdated: 2026-12-26T00:00:00Z\nparent: {shr1_uid}\n---\n",
            uns_uid.as_str()
        ),
    )
    .unwrap();
    let storage =
        Arc::new(ConfiguredStorage::open(studio.clone(), Some(&["shared".into()])).unwrap());
    let server = TestServer::start_storage(storage);
    let client = dir.path().join("client_unidx");
    ok_stdin(
        &client,
        &[
            "source",
            "add",
            "studio",
            "--url",
            &server.url,
            "--token-stdin",
        ],
        &format!("{TOKEN}\n"),
    );
    let (ls_out, ls_err) = ok_both(&client, &["--project", "studio/shared", "ls"]);
    assert!(
        ls_out.contains("[0/1+]"),
        "count must be marked incomplete for never-indexed unshared project:\n{ls_out}\n{ls_err}"
    );
    assert!(
        ls_err.contains("not shared") && !ls_err.contains("unshared"),
        "{ls_err}"
    );
    ok(&client, &["done", "studio/shared/SHR-2"]);
    let close_err = fail(&client, &["done", "studio/shared/SHR-1"]);
    assert!(
        close_err.contains("not shared") && !close_err.contains("unshared"),
        "close must still refuse because of hidden open sub-task: {close_err}"
    );
}
