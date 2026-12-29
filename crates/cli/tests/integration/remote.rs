use crate::shared;

use assert_cmd::Command;
use cadet_backend_remote::RemoteBackend;
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::sqlite::SqliteStorage;
use cadet_store_sqlite::SqliteIndex;
use predicates::prelude::*;
use serde_json::Value;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const TEST_TOKEN: &str = "cli-remote-secret-token";

struct LiveServer {
    base_url: String,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LiveServer {
    fn start() -> Self {
        Self::start_with_token(TEST_TOKEN)
    }

    fn start_with_token(token: &str) -> Self {
        Self::start_with_listener(token, None)
    }

    fn start_with_listener(token: &str, listener: Option<std::net::TcpListener>) -> Self {
        Self::start_with_storage(
            token,
            listener,
            Arc::new(SqliteStorage::open_in_memory(2_592_000).unwrap()),
        )
    }

    fn start_with_db(token: &str, listener: std::net::TcpListener, db_path: &Path) -> Self {
        Self::start_with_storage(
            token,
            Some(listener),
            Arc::new(SqliteStorage::open(db_path, 2_592_000).unwrap()),
        )
    }

    fn start_with_storage(
        token: &str,
        listener: Option<std::net::TcpListener>,
        storage: Arc<SqliteStorage>,
    ) -> Self {
        let token = token.to_string();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let state = AppState::new(storage, token, 2 * 1024 * 1024);
                let router = build_router(state);
                let listener = match listener {
                    Some(listener) => TcpListener::from_std(listener).unwrap(),
                    None => TcpListener::bind("127.0.0.1:0").await.unwrap(),
                };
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

    fn stop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn cadet(home: &Path) -> Command {
    Command::from_std(shared::cadet(home))
}

fn add_custom_fields(base_url: &str, remote_id: &str) {
    let remote = RemoteBackend::new(base_url, remote_id, TEST_TOKEN).unwrap();
    let (raw, version) = remote.load_project_toml().unwrap();
    let updated = format!(
        "{raw}\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n\n[[fields]]\nname = \"team\"\ntype = \"str\"\n"
    );
    remote.save_project_toml(&updated, Some(version)).unwrap();
}

#[test]
fn remote_create_attach_workflow_and_state_edits() {
    let server = LiveServer::start();
    let home1 = tempfile::tempdir().unwrap();
    let home2 = tempfile::tempdir().unwrap();

    cadet(home1.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &format!("{}/", server.base_url),
            "--prefix",
            "WRK",
            "--name",
            "Work",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("created remote project `work`"));

    let config_raw = std::fs::read_to_string(home1.path().join("config.toml")).unwrap();
    assert!(!config_raw.contains(TEST_TOKEN), "{config_raw}");
    assert!(!config_raw.contains("path ="), "{config_raw}");
    assert!(config_raw.contains("backend = \"remote\""), "{config_raw}");

    #[cfg(unix)]
    {
        let mode = std::fs::metadata(home1.path().join("credentials.toml"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "unexpected mode {:o}", mode & 0o777);
    }

    cadet(home1.path())
        .args(["project", "ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("remote"))
        .stdout(predicate::str::contains(&server.base_url));

    cadet(home2.path())
        .args([
            "project",
            "add",
            "alias",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--remote-project",
            "work",
            "--prefix",
            "NOPE",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--force"));

    cadet(home2.path())
        .args([
            "project",
            "add",
            "alias",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--remote-project",
            "work",
            "--name",
            "Team Work",
            "--force",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "attached remote project `alias` (work)",
        ));

    let remote = RemoteBackend::new(&server.base_url, "work", TEST_TOKEN).unwrap();
    let (cfg_toml, _) = remote.load_project_toml().unwrap();
    assert!(cfg_toml.contains("prefix = \"WRK\""), "{cfg_toml}");
    assert!(cfg_toml.contains("name = \"Team Work\""), "{cfg_toml}");

    add_custom_fields(&server.base_url, "work");

    cadet(home1.path())
        .args(["add", "Build server | Details here", "--set", "team=infra"])
        .assert()
        .success()
        .stdout(predicate::str::contains("WRK-1"));

    cadet(home2.path())
        .args(["add", "Deploy client"])
        .assert()
        .success()
        .stdout(predicate::str::contains("WRK-2"));

    cadet(home1.path())
        .args(["depends", "add", "WRK-2", "WRK-1"])
        .assert()
        .success();

    let show_out = cadet(home1.path())
        .args(["show", "WRK-1", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let shown: Value = serde_json::from_slice(&show_out).unwrap();
    let uid1 = shown["task"]["uid"].as_str().unwrap().to_string();
    assert_eq!(shown["task"]["fields"]["team"], "infra");
    assert_eq!(shown["task"]["body"], "\nDetails here\n");

    cadet(home1.path())
        .args([
            "claim", "WRK-1", "--uid", &uid1, "--owner", "alice", "--from", "todo", "--to", "doing",
        ])
        .assert()
        .success();

    cadet(home2.path())
        .args([
            "release", "WRK-1", "--uid", &uid1, "--owner", "alice", "--from", "doing", "--to",
            "todo",
        ])
        .assert()
        .success();

    cadet(home1.path())
        .args(["set", "WRK-1", "priority=high"])
        .assert()
        .success();

    cadet(home1.path())
        .args(["mv", "WRK-1", "doing"])
        .assert()
        .success();

    cadet(home1.path())
        .args(["project", "state", "add", "review", "--after", "doing"])
        .assert()
        .success();

    cadet(home1.path())
        .args(["mv", "WRK-1", "review"])
        .assert()
        .success();

    cadet(home1.path())
        .args(["project", "state", "rename", "review", "in-review"])
        .assert()
        .success();

    cadet(home2.path())
        .args(["show", "WRK-1"])
        .assert()
        .success()
        .stdout(predicate::str::contains("in-review"))
        .stdout(predicate::str::contains("priority: high"));

    cadet(home1.path())
        .args(["project", "state", "rm", "in-review", "--move-to", "todo"])
        .assert()
        .success();

    cadet(home1.path())
        .args(["done", "WRK-1"])
        .assert()
        .success();

    let ls_after_done = cadet(home2.path())
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("WRK-2"))
        .get_output()
        .stdout
        .clone();
    let ls_after_done_str = String::from_utf8(ls_after_done).unwrap();
    assert!(
        !ls_after_done_str
            .lines()
            .any(|line| line.starts_with("WRK-1")),
        "{ls_after_done_str}"
    );
    assert!(
        ls_after_done_str.contains("depends on WRK-1 Build server (done)"),
        "{ls_after_done_str}"
    );

    cadet(home1.path()).args(["rm", "WRK-2"]).assert().success();

    cadet(home2.path())
        .args(["ls", "--all"])
        .assert()
        .success()
        .stdout(predicate::str::contains("WRK-1"))
        .stdout(predicate::str::contains("WRK-2").not());
}

#[test]
fn registering_a_remote_project_again_keeps_its_settings() {
    let server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();
    let registry = || std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    let add = |args: &[&str]| {
        let mut cmd = cadet(home.path());
        cmd.args(["project", "add", "alias", "--backend", "remote", "--url"])
            .arg(&server.base_url)
            .args(args)
            .env("CADET_TEST_TOKEN", TEST_TOKEN);
        cmd
    };
    add(&[
        "--remote-project",
        "team",
        "--token-env",
        "CADET_TEST_TOKEN",
    ])
    .args(["--dir", "/code/team"])
    .assert()
    .success();
    let before = registry();
    let remote = RemoteBackend::new(&server.base_url, "team", TEST_TOKEN).unwrap();
    let (_, version) = remote.load_project_toml().unwrap();

    add(&["--force"]).assert().success();
    assert_eq!(registry(), before);
    assert_eq!(remote.load_project_toml().unwrap().1, version);

    add(&["--force", "--name", "Renamed"]).assert().success();
    assert_eq!(registry(), before);
    let (config, _) = remote.load_project_toml().unwrap();
    assert!(config.contains("name = \"Renamed\""), "{config}");
}

#[test]
fn registering_a_remote_project_again_needs_only_its_id() {
    let server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();
    cadet(home.path())
        .args(["project", "add", "mine", "--backend", "remote", "--url"])
        .args([&server.base_url, "--token", TEST_TOKEN])
        .args(["--remote-project", "work"])
        .assert()
        .success();
    let before = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    cadet(home.path())
        .args(["project", "add", "mine", "--force", "--name", "New"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "attached remote project `mine` (work) at {}",
            server.base_url
        )));
    assert_eq!(
        std::fs::read_to_string(home.path().join("config.toml")).unwrap(),
        before
    );
}

#[test]
fn a_remote_id_in_use_is_pointed_elsewhere_only_with_force() {
    let [first, second] = [LiveServer::start(), LiveServer::start()];
    let home = tempfile::tempdir().unwrap();
    let registry = || std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    let add = |url: &str, args: &[&str]| {
        let mut cmd = cadet(home.path());
        cmd.args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            url,
        ])
        .args(["--token", TEST_TOKEN])
        .args(args);
        cmd
    };
    add(&first.base_url, &[]).assert().success();
    let before = registry();
    let old = format!("{} (remote)", first.base_url);
    for (url, args) in [
        (&second.base_url, &[][..]),
        (&first.base_url, &["--remote-project", "team"]),
    ] {
        add(url, args)
            .assert()
            .failure()
            .stderr(predicate::str::contains(&old))
            .stderr(predicate::str::contains("--force"));
        assert_eq!(registry(), before);
    }
    add(&first.base_url, &[]).assert().success();
    add(&second.base_url, &["--force"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!("it was at {old}")));
    assert!(registry().contains(&second.base_url), "{}", registry());
}

#[test]
fn concurrent_clients_allocate_distinct_keys() {
    let server = LiveServer::start();
    let home1 = tempfile::tempdir().unwrap();
    let home2 = tempfile::tempdir().unwrap();

    cadet(home1.path())
        .args([
            "project",
            "add",
            "sync",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--prefix",
            "SYN",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home2.path())
        .args([
            "project",
            "add",
            "sync",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    let h1 = home1.path().to_path_buf();
    let h2 = home2.path().to_path_buf();
    let t1 = std::thread::spawn(move || {
        let mut keys = Vec::new();
        for i in 0..5 {
            let out = cadet(&h1)
                .args(["add", &format!("client1-{i}")])
                .assert()
                .success()
                .get_output()
                .stdout
                .clone();
            let line = String::from_utf8(out).unwrap();
            keys.push(line.split_whitespace().next().unwrap().to_string());
        }
        keys
    });
    let t2 = std::thread::spawn(move || {
        let mut keys = Vec::new();
        for i in 0..5 {
            let out = cadet(&h2)
                .args(["add", &format!("client2-{i}")])
                .assert()
                .success()
                .get_output()
                .stdout
                .clone();
            let line = String::from_utf8(out).unwrap();
            keys.push(line.split_whitespace().next().unwrap().to_string());
        }
        keys
    });

    let mut all_keys = t1.join().unwrap();
    all_keys.extend(t2.join().unwrap());
    all_keys.sort();
    all_keys.dedup();
    assert_eq!(all_keys.len(), 10, "duplicate keys: {all_keys:?}");
}

#[test]
fn offline_reads_fall_back_and_writes_fail_fast() {
    let mut server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();
    let local_vault = tempfile::tempdir().unwrap();

    cadet(home.path())
        .args([
            "project",
            "add",
            "local",
            "--path",
            local_vault.path().to_str().unwrap(),
            "--prefix",
            "LOC",
        ])
        .assert()
        .success();

    cadet(home.path())
        .args([
            "project",
            "add",
            "remote",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--prefix",
            "REM",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    add_custom_fields(&server.base_url, "remote");

    cadet(home.path())
        .args(["--project", "local", "add", "Local task"])
        .assert()
        .success();

    cadet(home.path())
        .args([
            "--project",
            "remote",
            "add",
            "Alpha body task | Full cached body",
            "--set",
            "team=core",
        ])
        .assert()
        .success();

    cadet(home.path())
        .args([
            "--project",
            "remote",
            "add",
            "Beta dependent",
            "--state",
            "doing",
        ])
        .assert()
        .success();

    cadet(home.path())
        .args(["--project", "remote", "depends", "add", "REM-2", "REM-1"])
        .assert()
        .success();

    let online_ls_json = cadet(home.path())
        .args(["--project", "remote", "ls", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let online_ls_val: Value = serde_json::from_slice(&online_ls_json).unwrap();
    assert!(online_ls_val.get("cached").is_none(), "{online_ls_val}");
    assert!(online_ls_val.get("as_of").is_none(), "{online_ls_val}");
    assert!(online_ls_val.get("warnings").is_none(), "{online_ls_val}");

    let online_show_json = cadet(home.path())
        .args(["--project", "remote", "show", "REM-1", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let online_show_val: Value = serde_json::from_slice(&online_show_json).unwrap();
    assert!(online_show_val.get("cached").is_none(), "{online_show_val}");
    assert!(online_show_val.get("as_of").is_none(), "{online_show_val}");
    assert!(
        online_show_val.get("warnings").is_none(),
        "{online_show_val}"
    );

    server.stop();

    cadet(home.path())
        .args(["--project", "remote", "ls"])
        .assert()
        .success()
        .stderr(predicate::str::contains("remote server unreachable"))
        .stderr(predicate::str::contains("showing cached data"))
        .stdout(predicate::str::contains("REM-1"))
        .stdout(predicate::str::contains("REM-2"));

    let state_doing = cadet(home.path())
        .args(["--project", "remote", "ls", "--state", "doing"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .stdout(predicate::str::contains("REM-2"))
        .get_output()
        .stdout
        .clone();
    let state_doing_str = String::from_utf8(state_doing).unwrap();
    assert!(
        !state_doing_str
            .lines()
            .any(|line| line.starts_with("REM-1")),
        "{state_doing_str}"
    );
    assert!(
        state_doing_str.contains("waiting for REM-1"),
        "{state_doing_str}"
    );

    cadet(home.path())
        .args(["--project", "remote", "ls", "--field", "team=core"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .stdout(predicate::str::contains("REM-1"))
        .stdout(predicate::str::contains("REM-2").not());

    let ls_json = cadet(home.path())
        .args(["--project", "remote", "ls", "--json"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .stderr(predicate::str::contains("as of "))
        .get_output()
        .stdout
        .clone();
    let ls_val: Value = serde_json::from_slice(&ls_json).unwrap();
    assert_eq!(ls_val["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(ls_val["cached"], true);
    let as_of = ls_val["as_of"].as_str().expect("as_of should be present");
    assert!(as_of.parse::<jiff::Timestamp>().is_ok(), "{as_of}");

    let show_json = cadet(home.path())
        .args(["--project", "remote", "show", "REM-1", "--json"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .stderr(predicate::str::contains("as of "))
        .get_output()
        .stdout
        .clone();
    let show_val: Value = serde_json::from_slice(&show_json).unwrap();
    assert_eq!(show_val["task"]["key"], "REM-1");
    assert_eq!(show_val["cached"], true);
    let show_as_of = show_val["as_of"].as_str().expect("as_of should be present");
    assert!(
        show_as_of.parse::<jiff::Timestamp>().is_ok(),
        "{show_as_of}"
    );

    for args in [
        &["--project", "remote", "show", "REM-999"][..],
        &["--project", "remote", "show", "REM-999", "--json"][..],
        &["--project", "remote", "tree", "REM-999"][..],
    ] {
        cadet(home.path())
            .args(args)
            .assert()
            .code(1)
            .stderr(predicate::str::contains("showing cached data"))
            .stderr(predicate::str::contains("as of "))
            .stderr(predicate::str::contains("no task with key REM-999"));
    }

    cadet(home.path())
        .args(["ls", "--all-projects"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .stdout(predicate::str::contains("LOC-1"))
        .stdout(predicate::str::contains("REM-1"));

    let shown = cadet(home.path())
        .env("CADET_PROJECT", "remote")
        .args(["show", "LOC-1"])
        .assert()
        .success()
        .get_output()
        .clone();
    let shown_out = String::from_utf8(shown.stdout.clone()).unwrap();
    let shown_err = String::from_utf8_lossy(&shown.stderr).to_string();
    assert!(shown_out.contains("Local task"), "{shown_out}");
    assert!(
        shown_err.contains("⚠ project `remote`: remote server unreachable"),
        "{shown_err}"
    );

    let all_doing = cadet(home.path())
        .args(["ls", "--all-projects", "--state", "doing"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .stdout(predicate::str::contains("REM-2"))
        .get_output()
        .stdout
        .clone();
    let all_doing_str = String::from_utf8(all_doing).unwrap();
    assert!(
        !all_doing_str.lines().any(|line| line.starts_with("REM-1")),
        "{all_doing_str}"
    );

    cadet(home.path())
        .args(["--project", "remote", "show", "REM-1"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .stdout(predicate::str::contains("Full cached body"))
        .stdout(predicate::str::contains("team:  core"));

    cadet(home.path())
        .args(["--project", "remote", "show", "1"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .stdout(predicate::str::contains("REM-1"));

    for (named, message) in [
        ("", "a task argument is empty"),
        ("7", "no task with key REM-7"),
        ("REM-1:", "starts like a key but is not one"),
        ("rem-1", "did you mean REM-1?"),
    ] {
        cadet(home.path())
            .args(["--project", "remote", "show", named])
            .assert()
            .code(1)
            .stderr(predicate::str::contains(message));
    }

    cadet(home.path())
        .args(["--project", "remote", "show", "Beta"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .stdout(predicate::str::contains("REM-2"));

    let show_rem1_json = cadet(home.path())
        .args(["--project", "remote", "show", "REM-1", "--json"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .get_output()
        .stdout
        .clone();
    let show_rem1_val: Value = serde_json::from_slice(&show_rem1_json).unwrap();
    assert_eq!(show_rem1_val["task"]["body"], "\nFull cached body\n");
    assert_eq!(show_rem1_val["task"]["fields"]["team"], "core");

    let show_json = cadet(home.path())
        .args(["--project", "remote", "show", "REM-2", "--json"])
        .assert()
        .success()
        .stderr(predicate::str::contains("showing cached data"))
        .get_output()
        .stdout
        .clone();
    let show_val: Value = serde_json::from_slice(&show_json).unwrap();
    assert_eq!(show_val["task"]["key"], "REM-2");
    assert_eq!(show_val["task"]["depends_on"][0]["key"], "REM-1");

    for fail_args in [
        vec!["--project", "remote", "ls", "--unowned"],
        vec!["--project", "remote", "ls", "--eligible"],
        vec!["ls", "--all-projects", "--unowned"],
        vec!["--project", "remote", "add", "Should fail"],
        vec!["--project", "remote", "mv", "REM-1", "done"],
        vec!["--project", "remote", "set", "REM-1", "priority=high"],
        vec!["--project", "remote", "done", "REM-1"],
        vec!["--project", "remote", "rm", "REM-1"],
    ] {
        cadet(home.path())
            .args(&fail_args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("showing cached data").not());
    }

    for (cmd_args, msg) in [
        (vec!["--project", "remote", "adopt"], "adopt"),
        (vec!["--project", "remote", "edit", "REM-1"], "--body-file"),
        (vec!["--project", "remote", "undo"], "undo"),
    ] {
        cadet(home.path())
            .args(&cmd_args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("does not support"))
            .stderr(predicate::str::contains(msg));
    }
}

#[test]
fn never_synced_remote_project_fails_clearly_offline() {
    let mut server = LiveServer::start();
    let home1 = tempfile::tempdir().unwrap();
    let home2 = tempfile::tempdir().unwrap();

    cadet(home1.path())
        .args([
            "project",
            "add",
            "fresh",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    cadet(home2.path())
        .args([
            "project",
            "add",
            "fresh",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    server.stop();

    cadet(home2.path())
        .args(["ls"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no cached project data"));

    cadet(home2.path())
        .args(["show", "FRES-1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no cached project data"));
}

#[test]
fn auth_failure_never_falls_back_to_cache() {
    let server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();

    cadet(home.path())
        .args([
            "project",
            "add",
            "authp",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["add", "Cached task"])
        .assert()
        .success();
    cadet(home.path()).args(["ls"]).assert().success();

    std::fs::write(
        home.path().join("credentials.toml"),
        "[projects.authp]\ntoken = \"wrong-token\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        home.path().join("credentials.toml"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();

    cadet(home.path())
        .args(["ls"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("authentication failed"))
        .stderr(predicate::str::contains("showing cached data").not());
}

#[test]
fn token_env_and_credentials_lifecycle() {
    let server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();
    let local_vault = tempfile::tempdir().unwrap();

    cadet(home.path())
        .env("MY_CUSTOM_TOKEN", TEST_TOKEN)
        .args([
            "project",
            "add",
            "envproj",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token-env",
            "MY_CUSTOM_TOKEN",
        ])
        .assert()
        .success();

    assert!(!home.path().join("credentials.toml").exists());
    let cfg = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    assert!(!cfg.contains(TEST_TOKEN), "{cfg}");
    assert!(cfg.contains("token_env = \"MY_CUSTOM_TOKEN\""), "{cfg}");

    cadet(home.path())
        .env("CADET_REMOTE_TOKEN", TEST_TOKEN)
        .env_remove("MY_CUSTOM_TOKEN")
        .args(["ls"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("MY_CUSTOM_TOKEN"));

    cadet(home.path())
        .env("MY_CUSTOM_TOKEN", TEST_TOKEN)
        .args(["add", "Env task"])
        .assert()
        .success();

    cadet(home.path())
        .args([
            "project",
            "add",
            "local",
            "--path",
            local_vault.path().to_str().unwrap(),
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["project", "rm", "local"])
        .assert()
        .success();
    assert!(!home.path().join("credentials.toml").exists());

    cadet(home.path())
        .args([
            "project",
            "add",
            "credproj",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    let creds_path = home.path().join("credentials.toml");
    let mut creds = std::fs::read_to_string(&creds_path).unwrap();
    creds.push_str(&format!(
        "\n[servers.\"{}\"]\ntoken = \"{TEST_TOKEN}\"\n",
        server.base_url
    ));
    std::fs::write(&creds_path, creds).unwrap();

    cadet(home.path())
        .args(["--project", "credproj", "add", "Cred task"])
        .assert()
        .success();

    cadet(home.path())
        .args(["project", "rm", "credproj"])
        .assert()
        .success();

    let creds_after = std::fs::read_to_string(&creds_path).unwrap();
    assert!(
        !creds_after.contains("[projects.credproj]"),
        "{creds_after}"
    );
    assert!(
        creds_after.contains(&format!("[servers.\"{}\"]", server.base_url)),
        "{creds_after}"
    );

    let index = SqliteIndex::open(&home.path().join("index.db")).unwrap();
    assert_eq!(index.cached_project_config("credproj").unwrap(), None);
    assert!(index.list_cached_tasks("credproj").unwrap().is_empty());
}

#[test]
fn rejects_mismatched_backend_flags_and_missing_token_env() {
    let home = tempfile::tempdir().unwrap();
    let vault = tempfile::tempdir().unwrap();

    cadet(home.path())
        .args([
            "project",
            "add",
            "bad1",
            "--backend",
            "remote",
            "--url",
            "http://127.0.0.1:1",
            "--path",
            vault.path().to_str().unwrap(),
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--path"));

    cadet(home.path())
        .args([
            "project",
            "add",
            "bad2",
            "--path",
            vault.path().to_str().unwrap(),
            "--url",
            "http://127.0.0.1:1",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--url"));

    cadet(home.path())
        .args([
            "project",
            "add",
            "bad3",
            "--backend",
            "remote",
            "--url",
            "http://127.0.0.1:1",
            "--token",
            TEST_TOKEN,
            "--token-env",
            "SOME_VAR",
        ])
        .assert()
        .failure();

    cadet(home.path())
        .args([
            "project",
            "add",
            "bad4",
            "--backend",
            "remote",
            "--url",
            "http://127.0.0.1:1",
            "--remote-project",
            "bad/id",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .failure();

    cadet(home.path())
        .env_remove("CADET_TEST_UNSET_ADD_TOKEN")
        .args([
            "project",
            "add",
            "bad5",
            "--backend",
            "remote",
            "--url",
            "http://127.0.0.1:1",
            "--token-env",
            "CADET_TEST_UNSET_ADD_TOKEN",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--token-env is not set or empty"));
}

#[test]
fn readding_remote_project_against_new_url_does_not_leak_old_token_and_purges_cache() {
    let server_a = LiveServer::start_with_token("token-server-a");
    let mut server_b = LiveServer::start_with_token("token-server-b");
    let home = tempfile::tempdir().unwrap();

    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server_a.base_url,
            "--token",
            "token-server-a",
        ])
        .assert()
        .success();

    cadet(home.path())
        .args(["add", "Task on server A"])
        .assert()
        .success();
    cadet(home.path())
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Task on server A"));

    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server_b.base_url,
            "--force",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("a token is required"));

    let creds_path = home.path().join("credentials.toml");
    let mut creds = std::fs::read_to_string(&creds_path).unwrap();
    creds.push_str(&format!(
        "\n[servers.\"{}\"]\ntoken = \"token-server-b\"\n",
        server_b.base_url
    ));
    std::fs::write(&creds_path, creds).unwrap();

    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server_b.base_url,
            "--force",
        ])
        .assert()
        .success();

    let creds_after = std::fs::read_to_string(&creds_path).unwrap();
    assert!(!creds_after.contains("[projects.work]"), "{creds_after}");

    server_b.stop();

    cadet(home.path())
        .args(["ls"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no cached project data"))
        .stderr(predicate::str::contains("showing cached data").not());
}

#[cfg(unix)]
#[test]
fn loose_credentials_mode_and_non_loopback_http_warn_once() {
    let server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();

    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    let creds_path = home.path().join("credentials.toml");
    std::fs::set_permissions(&creds_path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let add_out = cadet(home.path())
        .args(["add", "Warn once task"])
        .output()
        .unwrap();
    assert!(add_out.status.success());
    let add_err = String::from_utf8_lossy(&add_out.stderr);
    assert_eq!(
        add_err.matches("has permissive mode 644").count(),
        1,
        "{add_err}"
    );

    let ls_out = cadet(home.path())
        .args(["ls", "--state", "todo"])
        .output()
        .unwrap();
    assert!(ls_out.status.success());
    let ls_err = String::from_utf8_lossy(&ls_out.stderr);
    assert_eq!(
        ls_err.matches("has permissive mode 644").count(),
        1,
        "{ls_err}"
    );

    let state_out = cadet(home.path())
        .args(["project", "state", "rm", "blocked"])
        .output()
        .unwrap();
    assert!(state_out.status.success());
    let state_err = String::from_utf8_lossy(&state_out.stderr);
    assert_eq!(
        state_err.matches("has permissive mode 644").count(),
        1,
        "{state_err}"
    );

    cadet(home.path())
        .args([
            "project",
            "add",
            "insecure",
            "--backend",
            "remote",
            "--url",
            "http://example.invalid:1",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("plain HTTP"));
}

#[test]
fn offline_all_projects_eligible_fails_fast_and_offline_errors_omit_cached_warning() {
    let mut server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();

    cadet(home.path())
        .args([
            "project",
            "add",
            "synced",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["--project", "synced", "add", "Synced task"])
        .assert()
        .success();
    cadet(home.path())
        .args(["--project", "synced", "ls"])
        .assert()
        .success();

    cadet(home.path())
        .args([
            "project",
            "add",
            "never",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    server.stop();

    cadet(home.path())
        .args(["ls", "--all-projects", "--eligible"])
        .assert()
        .failure();

    cadet(home.path())
        .args(["--project", "synced", "ls", "--state", "nonexistent"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unknown state"))
        .stderr(predicate::str::contains("showing cached data").not());

    cadet(home.path())
        .args(["--project", "never", "show", "NEV-1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no cached project data"))
        .stderr(predicate::str::contains("showing cached data").not());
}

#[test]
fn remote_project_state_ls_set_default_and_conflict() {
    let server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();

    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    cadet(home.path())
        .args(["project", "state", "ls", "work"])
        .assert()
        .success()
        .stdout(predicate::str::contains("todo  (initial)"))
        .stdout(predicate::str::contains("done  (terminal)"));

    cadet(home.path())
        .args([
            "project", "state", "add", "review", "--after", "doing", "work",
        ])
        .assert()
        .success();

    cadet(home.path())
        .args(["project", "state", "set-default", "work"])
        .assert()
        .success()
        .stdout(predicate::str::contains("review"));

    let config_raw = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    assert!(config_raw.contains("review"), "{config_raw}");

    let (ready_tx, ready_rx) = mpsc::channel();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let conflict_thread = std::thread::spawn(move || {
        use axum::http::StatusCode;
        use axum::routing::get;
        use axum::{Json, Router};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let app = Router::new().route(
                "/v1/projects/conflict/config",
                get(|| async {
                    Json(serde_json::json!({
                        "version": 1,
                        "config_toml": "[project]\nid = \"conflict\"\nname = \"Conflict\"\nprefix = \"CNF\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
                    }))
                })
                .put(|| async {
                    (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({
                            "code": "revision_mismatch",
                            "message": "config version mismatch"
                        })),
                    )
                }),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            ready_tx.send(addr).unwrap();
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });
    });
    let conflict_addr = ready_rx.recv().unwrap();
    let conflict_url = format!("http://{conflict_addr}");

    let conflict_home = tempfile::tempdir().unwrap();
    std::fs::write(
        conflict_home.path().join("config.toml"),
        format!(
            "default = \"conflict\"\n\n[projects.conflict]\nbackend = \"remote\"\nurl = \"{conflict_url}\"\n"
        ),
    )
    .unwrap();
    std::fs::write(
        conflict_home.path().join("credentials.toml"),
        format!("[projects.conflict]\ntoken = \"{TEST_TOKEN}\"\n"),
    )
    .unwrap();

    cadet(conflict_home.path())
        .args(["project", "state", "add", "doing", "conflict"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "remote project config changed concurrently",
        ));

    let _ = shutdown_tx.send(());
    let _ = conflict_thread.join();
}

#[test]
fn a_remote_task_is_removed_only_by_its_exact_key_or_number() {
    let server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| cadet(home.path()).args(args).assert();
    run(&[
        "project",
        "add",
        "work",
        "--backend",
        "remote",
        "--url",
        &server.base_url,
        "--prefix",
        "WRK",
        "--token",
        TEST_TOKEN,
    ])
    .success();
    run(&["add", "2 of a kind"]).success();

    for (named, message) in [
        ("", "a task argument is empty"),
        ("2", "no task with key WRK-2"),
        ("2 of", "it is the start of the title of WRK-1"),
        ("WRK-", "starts like a key but is not one"),
        ("wrk-1", "did you mean WRK-1?"),
    ] {
        run(&["rm", named])
            .code(1)
            .stderr(predicate::str::contains(message));
        run(&["ls"])
            .success()
            .stdout(predicate::str::contains("WRK-1"));
    }
    run(&["rm", "1"]).success().stdout("WRK-1 removed\n");
}

#[test]
fn six_concurrent_ls_and_show_on_hanging_server_serve_cache() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut server =
        LiveServer::start_with_listener(TEST_TOKEN, Some(listener.try_clone().unwrap()));
    let home = tempfile::tempdir().unwrap();
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--prefix",
            "WRK",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["add", "Cached across hang"])
        .assert()
        .success();
    cadet(home.path()).args(["ls"]).assert().success();
    server.stop();

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_accept = stop.clone();
    let accept_thread = std::thread::spawn(move || {
        let mut held = Vec::new();
        while !stop_accept.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => held.push(stream),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    });

    let commands: Vec<Vec<&str>> = (0..6)
        .map(|_| vec!["ls", "--json"])
        .chain((0..6).map(|_| vec!["show", "WRK-1", "--json"]))
        .collect();
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = commands
            .iter()
            .map(|args| {
                let home_path = home.path();
                scope.spawn(move || (args.clone(), cadet(home_path).args(args).output().unwrap()))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (args, output) in results {
        assert!(
            output.status.success(),
            "expected exit 0 for {:?}, got {:?}: {}",
            args,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("showing cached data"), "{stderr}");
        assert!(stderr.contains("as of "), "{stderr}");
        let val: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(val["cached"], true, "{val}");
        let as_of = val["as_of"].as_str().expect("as_of should be present");
        assert!(as_of.parse::<jiff::Timestamp>().is_ok(), "{as_of}");
        if args[0] == "ls" {
            assert_eq!(val["tasks"][0]["key"], "WRK-1", "{val}");
        } else {
            assert_eq!(val["task"]["key"], "WRK-1", "{val}");
        }
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = accept_thread.join();
}

#[test]
fn several_concurrent_ls_on_slow_healthy_server_all_return_fresh_list() {
    let server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--prefix",
            "WRK",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["add", "First task"])
        .assert()
        .success();
    cadet(home.path()).args(["ls"]).assert().success();

    // Populate cache at the proxy URL, then add a second task directly on the server.
    let admin = tempfile::tempdir().unwrap();
    cadet(admin.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    let upstream = server.base_url.strip_prefix("http://").unwrap().to_string();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_proxy = stop.clone();
    let proxy_thread = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let mut workers = Vec::new();
        while !stop_proxy.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let upstream = upstream.clone();
                    let stop_worker = stop_proxy.clone();
                    workers.push(std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        let Ok(mut server_stream) = std::net::TcpStream::connect(&upstream) else {
                            return;
                        };
                        let _ = client.set_nonblocking(false);
                        let timeout = Some(std::time::Duration::from_secs(1));
                        let _ = client.set_read_timeout(timeout);
                        let _ = server_stream.set_read_timeout(timeout);
                        let mut c2s = client.try_clone().unwrap();
                        let mut s2c = server_stream.try_clone().unwrap();
                        let server_shut = server_stream.try_clone().unwrap();
                        let client_shut = client.try_clone().unwrap();
                        let stop_c2s = stop_worker.clone();
                        let t1 = std::thread::spawn(move || {
                            let mut buf = [0u8; 4096];
                            while !stop_c2s.load(std::sync::atomic::Ordering::Relaxed) {
                                match c2s.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if server_stream.write_all(&buf[..n]).is_err() {
                                            break;
                                        }
                                    }
                                    Err(err)
                                        if matches!(
                                            err.kind(),
                                            std::io::ErrorKind::WouldBlock
                                                | std::io::ErrorKind::TimedOut
                                        ) => {}
                                    Err(_) => break,
                                }
                            }
                            let _ = server_shut.shutdown(std::net::Shutdown::Both);
                        });
                        let mut buf = [0u8; 4096];
                        while !stop_worker.load(std::sync::atomic::Ordering::Relaxed) {
                            match s2c.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    if client.write_all(&buf[..n]).is_err() {
                                        break;
                                    }
                                }
                                Err(err)
                                    if matches!(
                                        err.kind(),
                                        std::io::ErrorKind::WouldBlock
                                            | std::io::ErrorKind::TimedOut
                                    ) => {}
                                Err(_) => break,
                            }
                        }
                        let _ = client_shut.shutdown(std::net::Shutdown::Both);
                        let _ = t1.join();
                    }));
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let proxy_url = format!("http://{proxy_addr}");
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--force",
            "--backend",
            "remote",
            "--url",
            &proxy_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    // Populate cache at the proxy URL before adding the second task on the server.
    cadet(home.path()).args(["ls"]).assert().success();
    cadet(admin.path())
        .args(["add", "Fresh after cache"])
        .assert()
        .success();

    let outputs: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let home_path = home.path();
                scope.spawn(move || cadet(home_path).args(["ls", "--json"]).output().unwrap())
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for output in outputs {
        assert!(
            output.status.success(),
            "expected exit 0, got {:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let val: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(val.get("cached").is_none(), "{val}");
        assert_eq!(val["tasks"].as_array().unwrap().len(), 2, "{val}");
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = proxy_thread.join();
}

#[test]
fn never_read_remote_project_waits_past_2s_for_busy_lock() {
    let server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--prefix",
            "WRK",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    let lock = cadet_registry::lock_project(home.path(), "work", |_| {}).unwrap();
    let holder = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        drop(lock);
    });

    cadet(home.path())
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no tasks"));
    holder.join().unwrap();
}

#[derive(Clone)]
enum WriteFault {
    DropAfterForward,
    DropWithoutForward,
    Busy503WithoutForward,
    ProxyStatusWithoutForward(u16),
    ProxyStatusAfterForward(u16),
    Truncated200BodyWithoutForward,
    DropPreWriteScan,
    BobClaimsThenForwardAndDrop {
        admin_home: std::path::PathBuf,
        uid: String,
    },
    AppendBeforeForward(std::path::PathBuf),
    AppendAfterForwardAndDrop(std::path::PathBuf),
}

fn competing_append(home: &Path) {
    cadet(home)
        .args(["edit", "WRK-1", "--append-body-file", "-"])
        .write_stdin("Concurrent note")
        .assert()
        .success();
}

struct FaultProxy {
    url: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    task_puts: Arc<AtomicUsize>,
    task_deletes: Arc<AtomicUsize>,
}

impl FaultProxy {
    fn start(
        upstream_url: &str,
        fault: WriteFault,
        remaining: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        use std::io::{BufRead, BufReader, Read, Write};
        let upstream = upstream_url.strip_prefix("http://").unwrap().to_string();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_loop = stop.clone();
        let task_puts = Arc::new(AtomicUsize::new(0));
        let task_puts_loop = task_puts.clone();
        let task_deletes = Arc::new(AtomicUsize::new(0));
        let task_deletes_loop = task_deletes.clone();
        let thread = std::thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_loop.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut client, _)) => {
                        let upstream = upstream.clone();
                        let remaining = remaining.clone();
                        let fault = fault.clone();
                        let task_puts = task_puts_loop.clone();
                        let task_deletes = task_deletes_loop.clone();
                        workers.push(std::thread::spawn(move || {
                            let _ = client.set_nonblocking(false);
                            let _ = client.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                            let mut buf = Vec::new();
                            let mut tmp = [0u8; 4096];
                            let header_end;
                            loop {
                                match client.read(&mut tmp) {
                                    Ok(0) => return,
                                    Ok(n) => {
                                        buf.extend_from_slice(&tmp[..n]);
                                        if let Some(pos) =
                                            buf.windows(4).position(|w| w == b"\r\n\r\n")
                                        {
                                            header_end = pos + 4;
                                            break;
                                        }
                                    }
                                    Err(_) => return,
                                }
                            }
                            let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                            let content_len: usize = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            while buf.len() < header_end + content_len {
                                match client.read(&mut tmp) {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }
                            let forward_buf = if head.to_ascii_lowercase().contains("\r\nconnection:")
                            {
                                buf
                            } else {
                                let mut out = Vec::with_capacity(buf.len() + 19);
                                out.extend_from_slice(&buf[..header_end - 2]);
                                out.extend_from_slice(b"Connection: close\r\n\r\n");
                                out.extend_from_slice(&buf[header_end..]);
                                out
                            };
                            let request_line = head.lines().next().unwrap_or("");
                            if request_line.starts_with("PUT /v1/projects/") && request_line.contains("/tasks/") {
                                task_puts.fetch_add(1, Ordering::Relaxed);
                            }
                            if request_line.starts_with("DELETE /v1/projects/") && request_line.contains("/tasks/") {
                                task_deletes.fetch_add(1, Ordering::Relaxed);
                            }
                            let is_write = request_line.starts_with("PUT /v1/projects/")
                                || request_line.starts_with("DELETE /v1/projects/");
                            let is_scan = request_line.starts_with("GET /v1/projects/")
                                && request_line.contains("/scan");
                            let trigger = match &fault {
                                WriteFault::DropPreWriteScan => is_scan,
                                _ => is_write,
                            };
                            let should_fault = trigger
                                && remaining
                                    .try_update(
                                        std::sync::atomic::Ordering::SeqCst,
                                        std::sync::atomic::Ordering::SeqCst,
                                        |n| n.checked_sub(1),
                                    )
                                    .is_ok();
                            if should_fault {
                                match &fault {
                                    WriteFault::DropWithoutForward | WriteFault::DropPreWriteScan => {
                                        let _ = client.shutdown(std::net::Shutdown::Both);
                                        return;
                                    }
                                    WriteFault::Busy503WithoutForward => {
                                        let body = serde_json::to_string(
                                            &cadet_remote_protocol::ErrorResponse {
                                                code: cadet_remote_protocol::ErrorCode::Internal,
                                                message: "the project is busy — try again".into(),
                                            },
                                        )
                                        .unwrap();
                                        let resp = format!(
                                            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                            body.len()
                                        );
                                        let _ = client.write_all(resp.as_bytes());
                                        let _ = client.shutdown(std::net::Shutdown::Both);
                                        return;
                                    }
                                    WriteFault::ProxyStatusWithoutForward(status) => {
                                        let body = format!(
                                            "<html><body>{status} Proxy Error</body></html>"
                                        );
                                        let resp = format!(
                                            "HTTP/1.1 {status} Proxy Error\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                            body.len()
                                        );
                                        let _ = client.write_all(resp.as_bytes());
                                        let _ = client.shutdown(std::net::Shutdown::Both);
                                        return;
                                    }
                                    WriteFault::ProxyStatusAfterForward(status) => {
                                        if let Ok(mut server_stream) =
                                            std::net::TcpStream::connect(&upstream)
                                        {
                                            let _ = server_stream.write_all(&forward_buf);
                                            let _ = server_stream.flush();
                                            let _ = server_stream.set_read_timeout(Some(
                                                std::time::Duration::from_secs(2),
                                            ));
                                            let mut resp_buf = [0u8; 4096];
                                            let _ = server_stream.read(&mut resp_buf);
                                        }
                                        let body = format!(
                                            "<html><body>{status} Proxy Error</body></html>"
                                        );
                                        let resp = format!(
                                            "HTTP/1.1 {status} Proxy Error\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                            body.len()
                                        );
                                        let _ = client.write_all(resp.as_bytes());
                                        let _ = client.shutdown(std::net::Shutdown::Both);
                                        return;
                                    }
                                    WriteFault::Truncated200BodyWithoutForward => {
                                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 40\r\nConnection: close\r\n\r\n{\"revision\":\"part";
                                        let _ = client.write_all(resp.as_bytes());
                                        let _ = client.shutdown(std::net::Shutdown::Both);
                                        return;
                                    }
                                    WriteFault::BobClaimsThenForwardAndDrop { admin_home, uid } => {
                                        cadet(admin_home)
                                            .args([
                                                "claim", "WRK-1", "--uid", uid, "--owner", "bob",
                                                "--from", "todo", "--to", "doing",
                                            ])
                                            .assert()
                                            .success();
                                        if let Ok(mut server_stream) =
                                            std::net::TcpStream::connect(&upstream)
                                        {
                                            let _ = server_stream.write_all(&forward_buf);
                                            let _ = server_stream.flush();
                                            let _ = server_stream.set_read_timeout(Some(
                                                std::time::Duration::from_secs(2),
                                            ));
                                            let mut resp_buf = [0u8; 4096];
                                            let _ = server_stream.read(&mut resp_buf);
                                        }
                                        let _ = client.shutdown(std::net::Shutdown::Both);
                                        return;
                                    }
                                    WriteFault::AppendBeforeForward(home) => competing_append(home),
                                    WriteFault::DropAfterForward
                                    | WriteFault::AppendAfterForwardAndDrop(_) => {
                                        if let Ok(mut server_stream) =
                                            std::net::TcpStream::connect(&upstream)
                                        {
                                            let _ = server_stream.write_all(&forward_buf);
                                            let _ = server_stream.flush();
                                            let _ = server_stream.set_read_timeout(Some(
                                                std::time::Duration::from_secs(2),
                                            ));
                                            let mut status = String::new();
                                            let read = BufReader::new(server_stream)
                                                .read_line(&mut status);
                                            if let WriteFault::AppendAfterForwardAndDrop(home) = &fault
                                            {
                                                read.unwrap();
                                                assert!(status.starts_with("HTTP/1.1 200"));
                                                competing_append(home);
                                            }
                                        }
                                        let _ = client.shutdown(std::net::Shutdown::Both);
                                        return;
                                    }
                                }
                            }
                            let Ok(mut server_stream) = std::net::TcpStream::connect(&upstream)
                            else {
                                return;
                            };
                            let _ = server_stream.write_all(&forward_buf);
                            let _ = server_stream.flush();
                            let _ = server_stream
                                .set_read_timeout(Some(std::time::Duration::from_secs(2)));
                            let mut resp_buf = [0u8; 4096];
                            loop {
                                match server_stream.read(&mut resp_buf) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if client.write_all(&resp_buf[..n]).is_err() {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            let _ = client.shutdown(std::net::Shutdown::Both);
                        }));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        Self {
            url: format!("http://{addr}"),
            stop,
            thread: Some(thread),
            task_puts,
            task_deletes,
        }
    }
}

impl Drop for FaultProxy {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn task_json(home: &Path, key: &str) -> Value {
    let out = cadet(home)
        .args(["show", key, "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).unwrap()
}

fn task_uid(home: &Path, key: &str) -> String {
    let val = task_json(home, key);
    val["task"]["uid"].as_str().unwrap().to_string()
}

struct BodyEditRace {
    proxy: FaultProxy,
    _server: LiveServer,
    direct: tempfile::TempDir,
    proxied: tempfile::TempDir,
}

impl BodyEditRace {
    fn new(fault: impl FnOnce(std::path::PathBuf) -> WriteFault) -> Self {
        let server = LiveServer::start();
        setup_claimable_remote_project(&server.base_url);
        let direct = tempfile::tempdir().unwrap();
        let proxied = tempfile::tempdir().unwrap();
        let proxy = FaultProxy::start(
            &server.base_url,
            fault(direct.path().to_path_buf()),
            Arc::new(std::sync::atomic::AtomicUsize::new(1)),
        );
        for (home, url) in [
            (direct.path(), &server.base_url),
            (proxied.path(), &proxy.url),
        ] {
            cadet(home)
                .args([
                    "project",
                    "add",
                    "work",
                    "--backend",
                    "remote",
                    "--url",
                    url,
                    "--token",
                    TEST_TOKEN,
                ])
                .assert()
                .success();
        }
        cadet(direct.path())
            .args(["add", "Target task | Original body"])
            .assert()
            .success();
        Self {
            proxy,
            _server: server,
            direct,
            proxied,
        }
    }

    fn append(&self) -> assert_cmd::assert::Assert {
        cadet(self.proxied.path())
            .args(["edit", "WRK-1", "--append-body-file", "-"])
            .write_stdin("My note")
            .assert()
    }

    fn shown(&self) -> Value {
        task_json(self.direct.path(), "WRK-1")
    }
}

#[test]
fn remote_body_replacement_checks_revision_at_the_server_write() {
    let race = BodyEditRace::new(WriteFault::AppendBeforeForward);
    let initial = task_json(race.proxied.path(), "WRK-1");
    let revision = initial["revision"].as_str().unwrap();
    cadet(race.proxied.path())
        .args([
            "edit",
            "WRK-1",
            "--body-file",
            "-",
            "--if-revision",
            revision,
        ])
        .write_stdin("Replacement")
        .assert()
        .failure()
        .stderr(predicate::str::contains("cadet show WRK-1 --json"));

    let current = race.shown();
    assert_eq!(
        current["task"]["body"],
        "\nOriginal body\n\nConcurrent note\n"
    );

    let replacement = "Replacement".repeat(512);
    cadet(race.proxied.path())
        .args([
            "edit",
            "WRK-1",
            "--body-file",
            "-",
            "--if-revision",
            current["revision"].as_str().unwrap(),
        ])
        .write_stdin(replacement.clone())
        .assert()
        .success();
    assert_eq!(race.shown()["task"]["body"], format!("\n{replacement}\n"));
}

#[test]
fn remote_body_append_retries_a_definite_revision_conflict() {
    let race = BodyEditRace::new(WriteFault::AppendBeforeForward);
    race.append().success();
    assert_eq!(
        race.shown()["task"]["body"],
        "\nOriginal body\n\nConcurrent note\n\nMy note\n"
    );
}

#[test]
fn remote_body_append_with_an_uncertain_answer_is_not_replayed() {
    let race = BodyEditRace::new(WriteFault::AppendAfterForwardAndDrop);
    race.append()
        .failure()
        .stderr(predicate::str::contains("the change may have been saved"))
        .stderr(predicate::str::contains("cadet show WRK-1"));
    assert_eq!(race.proxy.task_puts.load(Ordering::Relaxed), 1);
    assert_eq!(
        race.shown()["task"]["body"],
        "\nOriginal body\n\nMy note\n\nConcurrent note\n"
    );
}

fn setup_claimable_remote_project(base_url: &str) {
    let backend = cadet_backend_remote::RemoteBackend::new(base_url, "work", TEST_TOKEN).unwrap();
    backend
        .create_project(
            "[project]\nid = \"work\"\nname = \"Work\"\nprefix = \"WRK\"\n\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\n[[fields]]\nname = \"owner\"\nkind = \"str\"\n",
        )
        .unwrap();
}

#[test]
fn lost_answer_after_server_applied_confirms_claim_add_rm_and_release() {
    let server = LiveServer::start();
    setup_claimable_remote_project(&server.base_url);
    let admin = tempfile::tempdir().unwrap();
    cadet(admin.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(admin.path())
        .args(["add", "Claimable task"])
        .assert()
        .success();
    let uid = task_uid(admin.path(), "WRK-1");

    let remaining = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(4));
    let proxy = FaultProxy::start(&server.base_url, WriteFault::DropAfterForward, remaining);

    let home = tempfile::tempdir().unwrap();
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &proxy.url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    cadet(home.path())
        .args([
            "claim", "WRK-1", "--uid", &uid, "--owner", "alice", "--from", "todo", "--to", "doing",
        ])
        .assert()
        .success();
    cadet(home.path())
        .args([
            "release", "WRK-1", "--uid", &uid, "--owner", "alice", "--from", "doing", "--to",
            "todo",
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["add", "Added with lost answer"])
        .assert()
        .success()
        .stdout(predicate::str::contains("WRK-2"));
    cadet(home.path())
        .args(["rm", "WRK-2"])
        .assert()
        .success()
        .stdout(predicate::str::contains("WRK-2 removed"));
}

#[test]
fn lost_answer_not_applied_and_503_busy_and_pre_write_refresh_failure() {
    let server = LiveServer::start();
    setup_claimable_remote_project(&server.base_url);
    let admin = tempfile::tempdir().unwrap();
    cadet(admin.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(admin.path())
        .args(["add", "Target task"])
        .assert()
        .success();
    let uid = task_uid(admin.path(), "WRK-1");

    let rem1 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2));
    let proxy1 = FaultProxy::start(&server.base_url, WriteFault::DropWithoutForward, rem1);
    let home = tempfile::tempdir().unwrap();
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &proxy1.url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home.path())
        .args([
            "claim", "WRK-1", "--uid", &uid, "--owner", "alice", "--from", "todo", "--to", "doing",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("the change may have been saved"))
        .stderr(predicate::str::contains("cadet show WRK-1"));

    cadet(home.path())
        .args(["rm", "WRK-1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("the deletion may have been saved"))
        .stderr(predicate::str::contains("cadet ls"));

    // 2. 503 with Cadet's own JSON error body -> today's words, not "may have been saved".
    let rem2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let proxy2 = FaultProxy::start(&server.base_url, WriteFault::Busy503WithoutForward, rem2);
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--force",
            "--backend",
            "remote",
            "--url",
            &proxy2.url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["set", "WRK-1", "title=Changed"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("the project is busy"))
        .stderr(predicate::str::contains("may have been saved").not());

    // 3. Pre-write refresh failure (scan dropped before put) -> nothing sent, not "may have been saved".
    let rem3 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let proxy3 = FaultProxy::start(&server.base_url, WriteFault::DropPreWriteScan, rem3);
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--force",
            "--backend",
            "remote",
            "--url",
            &proxy3.url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["set", "WRK-1", "title=Changed"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("backend unavailable"))
        .stderr(predicate::str::contains("nothing was changed"))
        .stderr(predicate::str::contains("may have been saved").not());
}

#[test]
fn claim_with_lost_answer_is_not_confirmed_when_another_caller_holds_it() {
    let server = LiveServer::start();
    setup_claimable_remote_project(&server.base_url);
    let admin = tempfile::tempdir().unwrap();
    cadet(admin.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(admin.path())
        .args(["add", "Contested task"])
        .assert()
        .success();
    let uid = task_uid(admin.path(), "WRK-1");

    let rem = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let proxy = FaultProxy::start(
        &server.base_url,
        WriteFault::BobClaimsThenForwardAndDrop {
            admin_home: admin.path().to_path_buf(),
            uid: uid.clone(),
        },
        rem,
    );
    let alice = tempfile::tempdir().unwrap();
    cadet(alice.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &proxy.url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    // Alice's refresh sees WRK-1 unowned, then Bob claims it right before Alice's PUT.
    cadet(alice.path())
        .args([
            "claim", "WRK-1", "--uid", &uid, "--owner", "alice", "--from", "todo", "--to", "doing",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("the change may have been saved"));

    cadet(admin.path())
        .args(["show", "WRK-1"])
        .assert()
        .success()
        .stdout(predicate::str::contains("owner: bob"));
}

#[test]
fn remote_add_and_edit_body_file_round_trip_and_size_limits() {
    use std::io::Write;
    use std::process::Stdio;

    let server = LiveServer::start();
    let admin = tempfile::tempdir().unwrap();
    cadet(admin.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    let scratch = tempfile::tempdir().unwrap();
    let rich = "---\r\ntitle: fake\r\n---\r\nLine 1 [not-tag] | kept café 🚀\r\n";
    let rich_path = scratch.path().join("rich.md");
    std::fs::write(&rich_path, rich).unwrap();

    let add_out = cadet(admin.path())
        .args([
            "add",
            "[real] Remote task",
            "--body-file",
            rich_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        add_out.status.success(),
        "{}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let add_stdout = String::from_utf8(add_out.stdout).unwrap();
    let key1 = add_stdout.split_whitespace().next().unwrap().to_string();

    let shown: Value = serde_json::from_slice(
        &cadet(admin.path())
            .args(["show", &key1, "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(shown["task"]["tags"], serde_json::json!(["real"]));
    let expected_body = format!("\n{rich}");
    assert_eq!(shown["task"]["body"], expected_body);

    for _ in 0..3 {
        let mut child = shared::cadet(admin.path())
            .args(["edit", &key1, "--body-file", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(expected_body.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&format!("{key1} was not changed")), "{err}");
    }
    let after_noop: Value = serde_json::from_slice(
        &cadet(admin.path())
            .args(["show", &key1, "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(after_noop["task"]["updated"], shown["task"]["updated"]);

    let empty_path = scratch.path().join("empty.md");
    std::fs::write(&empty_path, b"").unwrap();
    cadet(admin.path())
        .args(["edit", &key1, "--body-file", empty_path.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(predicate::str::contains(format!("cadet set {key1} body=")));

    let one_mb = "x".repeat(1024 * 1024);
    let one_mb_path = scratch.path().join("1mb.md");
    std::fs::write(&one_mb_path, one_mb.as_bytes()).unwrap();
    cadet(admin.path())
        .args(["edit", &key1, "--body-file", one_mb_path.to_str().unwrap()])
        .assert()
        .success();

    let too_big = "y".repeat(1024 * 1024 + 1);
    let too_big_path = scratch.path().join("over1mb.md");
    std::fs::write(&too_big_path, too_big.as_bytes()).unwrap();
    cadet(admin.path())
        .args([
            "add",
            "Too big",
            "--body-file",
            too_big_path.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("1 MiB"))
        .stderr(predicate::str::contains(too_big_path.to_str().unwrap()));

    let remaining = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2));
    let proxy = FaultProxy::start(&server.base_url, WriteFault::DropAfterForward, remaining);
    let client = tempfile::tempdir().unwrap();
    cadet(client.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &proxy.url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    let lost_path = scratch.path().join("lost.md");
    std::fs::write(&lost_path, b"Lost answer body\n").unwrap();
    let lost_add = cadet(client.path())
        .args([
            "add",
            "Lost add",
            "--body-file",
            lost_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        lost_add.status.success(),
        "{}",
        String::from_utf8_lossy(&lost_add.stderr)
    );
    let lost_stdout = String::from_utf8(lost_add.stdout).unwrap();
    let key2 = lost_stdout.split_whitespace().next().unwrap().to_string();

    let lost_edit_path = scratch.path().join("lost_edit.md");
    std::fs::write(&lost_edit_path, b"Lost edit body\n").unwrap();
    cadet(client.path())
        .args([
            "edit",
            &key2,
            "--body-file",
            lost_edit_path.to_str().unwrap(),
        ])
        .assert()
        .success();

    let shown_lost: Value = serde_json::from_slice(
        &cadet(admin.path())
            .args(["show", &key2, "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(shown_lost["task"]["body"], "\nLost edit body\n");
}

#[test]
fn remote_project_add_refuses_creating_or_changing_to_taken_prefix_but_attaches_existing() {
    let mut server = LiveServer::start();
    let client = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let local_dir = client.path().join("local");

    cadet(client.path())
        .args([
            "project",
            "add",
            "local",
            "--backend",
            "markdown",
            "--path",
            local_dir.to_str().unwrap(),
            "--prefix",
            "WRK",
        ])
        .assert()
        .success();

    cadet(client.path())
        .args([
            "project",
            "add",
            "rem1",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
            "--prefix",
            "WRK",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("WRK").and(predicate::str::contains("local")));
    assert!(
        !RemoteBackend::new(&server.base_url, "rem1", TEST_TOKEN)
            .unwrap()
            .project_exists()
            .unwrap()
    );

    cadet(other.path())
        .args([
            "project",
            "add",
            "rem2",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
            "--prefix",
            "WRK",
        ])
        .assert()
        .success();

    cadet(client.path())
        .args([
            "project",
            "add",
            "rem2",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success()
        .stderr(
            predicate::str::contains("WRK")
                .and(predicate::str::contains("local"))
                .and(predicate::str::contains("--project rem2")),
        );

    cadet(client.path())
        .args(["--project", "local", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "shared prefix: `WRK` is used by local, rem2",
        ));

    cadet(client.path())
        .args([
            "project",
            "add",
            "rem2",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
            "--force",
            "--prefix",
            "REM",
        ])
        .assert()
        .success();

    cadet(client.path())
        .args([
            "project",
            "add",
            "rem2",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
            "--force",
            "--prefix",
            "WRK",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("WRK").and(predicate::str::contains("local")));
    let (rem2_toml, _) = RemoteBackend::new(&server.base_url, "rem2", TEST_TOKEN)
        .unwrap()
        .load_project_toml()
        .unwrap();
    assert!(rem2_toml.contains("prefix = \"REM\""), "{rem2_toml}");

    cadet(client.path())
        .args([
            "project",
            "add",
            "local2",
            "--backend",
            "local-db",
            "--prefix",
            "REM",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("REM").and(predicate::str::contains("rem2")));

    cadet(client.path())
        .args([
            "project",
            "add",
            "rem2",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
            "--force",
            "--prefix",
            "NEW",
        ])
        .assert()
        .success();

    cadet(client.path())
        .args([
            "project",
            "add",
            "local3",
            "--backend",
            "local-db",
            "--prefix",
            "REM",
        ])
        .assert()
        .success();

    cadet(client.path())
        .args([
            "project",
            "add",
            "local4",
            "--backend",
            "local-db",
            "--prefix",
            "NEW",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("NEW").and(predicate::str::contains("rem2")));

    server.stop();
}

#[test]
fn standalone_remote_allows_edits_on_bad_missing_required_and_odd_bool_fields() {
    let mut server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();

    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--prefix",
            "WRK",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    let remote = RemoteBackend::new(&server.base_url, "work", TEST_TOKEN).unwrap();
    let (base_toml, version) = remote.load_project_toml().unwrap();
    let initial_toml = format!(
        "{base_toml}\n\
[[fields]]\nname = \"owner\"\ntype = \"str\"\n\
[[fields]]\nname = \"estimate\"\ntype = \"str\"\n\
[[fields]]\nname = \"size\"\ntype = \"str\"\n\
[[fields]]\nname = \"flag\"\ntype = \"str\"\n"
    );
    remote
        .save_project_toml(&initial_toml, Some(version))
        .unwrap();

    cadet(home.path())
        .args(["add", "prereq"])
        .assert()
        .success();
    cadet(home.path())
        .args(["mv", "WRK-1", "done"])
        .assert()
        .success();
    cadet(home.path())
        .args([
            "add",
            "target",
            "--set",
            "estimate=3h",
            "--set",
            "size=xxl",
            "--set",
            "flag=True",
        ])
        .assert()
        .success();

    let (_, version2) = remote.load_project_toml().unwrap();
    let strict_toml = format!(
        "{base_toml}\n\
[[fields]]\nname = \"owner\"\ntype = \"str\"\n\
[[fields]]\nname = \"estimate\"\ntype = \"int\"\n\
[[fields]]\nname = \"size\"\ntype = \"enum\"\nvalues = [\"s\", \"m\", \"l\"]\n\
[[fields]]\nname = \"flag\"\ntype = \"bool\"\n\
[[fields]]\nname = \"req\"\ntype = \"str\"\nrequired = true\n"
    );
    remote
        .save_project_toml(&strict_toml, Some(version2))
        .unwrap();

    let shown: Value = serde_json::from_slice(
        &cadet(home.path())
            .args(["show", "WRK-2", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    let uid = shown["task"]["uid"].as_str().unwrap().to_string();
    assert_eq!(shown["task"]["fields"]["flag"], true);
    assert_eq!(shown["task"]["fields"]["estimate"], "3h");

    cadet(home.path())
        .args([
            "claim", "WRK-2", "--uid", &uid, "--owner", "alice", "--from", "todo", "--to", "doing",
        ])
        .assert()
        .success();
    cadet(home.path())
        .args([
            "release", "WRK-2", "--uid", &uid, "--owner", "alice", "--from", "doing", "--to",
            "todo",
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["mv", "WRK-2", "doing"])
        .assert()
        .success();
    cadet(home.path())
        .args(["depends", "add", "WRK-2", "WRK-1"])
        .assert()
        .success();
    cadet(home.path())
        .args(["depends", "remove", "WRK-2", "WRK-1"])
        .assert()
        .success();
    cadet(home.path())
        .args(["set", "WRK-2", "priority=high"])
        .assert()
        .success();

    cadet(home.path())
        .args(["set", "WRK-2", "estimate=4h"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("estimate").and(predicate::str::contains("4h")));

    cadet(home.path())
        .args(["set", "WRK-2", "estimate=5"])
        .assert()
        .success();
    cadet(home.path())
        .args(["set", "WRK-2", "req=filled"])
        .assert()
        .success();
    cadet(home.path())
        .args(["set", "WRK-2", "req="])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("req"));

    cadet(home.path())
        .args(["done", "WRK-2"])
        .assert()
        .success();

    let after: Value = serde_json::from_slice(
        &cadet(home.path())
            .args(["show", "WRK-2", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(after["task"]["state"], "done");
    assert_eq!(after["task"]["priority"], "high");
    assert_eq!(after["task"]["fields"]["estimate"], 5);
    assert_eq!(after["task"]["fields"]["req"], "filled");
    assert_eq!(after["task"]["fields"]["size"], "xxl");
    assert_eq!(after["task"]["fields"]["flag"], true);

    cadet(home.path())
        .args(["add", "bad due", "--set", "req=x", "--due", "10é"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("due"));
    cadet(home.path())
        .args(["set", "WRK-2", "due=10é"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("due"));

    server.stop();
}

#[test]
fn client_converges_after_standalone_backup_change_and_restore() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("cadet.db");
    let backup_path = dir.path().join("backup.db");
    let client_a = dir.path().join("client-a");
    let client_b = dir.path().join("client-b");
    let client_c = dir.path().join("client-c");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut server = LiveServer::start_with_db(TEST_TOKEN, listener.try_clone().unwrap(), &db_path);
    let base_url = server.base_url.clone();

    let register = |home: &Path, create: bool| {
        let mut args = vec![
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &base_url,
            "--token-stdin",
        ];
        if create {
            args.extend(["--prefix", "WRK"]);
        }
        cadet(home)
            .args(args)
            .write_stdin(format!("{TEST_TOKEN}\n"))
            .assert()
            .success();
    };
    let list_snapshot = |home: &Path| -> Vec<(String, String, String, String)> {
        let out = cadet(home)
            .args(["ls", "--all", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        let mut rows: Vec<(String, String, String, String)> = parsed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["key"].as_str().unwrap().to_string(),
                    t["uid"].as_str().unwrap().to_string(),
                    t["title"].as_str().unwrap().to_string(),
                    t["state"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        rows.sort();
        rows
    };

    register(&client_a, true);
    register(&client_b, false);

    cadet(&client_a)
        .args(["add", "keep-alpha"])
        .assert()
        .success();
    cadet(&client_a)
        .args(["add", "restore-me"])
        .assert()
        .success();
    assert_eq!(list_snapshot(&client_b).len(), 2);

    let backup_conn = rusqlite::Connection::open(&db_path).unwrap();
    backup_conn
        .execute("VACUUM INTO ?1", [backup_path.to_str().unwrap()])
        .unwrap();
    drop(backup_conn);

    cadet(&client_a)
        .args(["mv", "WRK-1", "doing"])
        .assert()
        .success();
    cadet(&client_a).args(["rm", "WRK-2"]).assert().success();
    cadet(&client_a)
        .args(["add", "only-after-backup-3"])
        .assert()
        .success();
    cadet(&client_a)
        .args(["add", "only-after-backup-4"])
        .assert()
        .success();

    let client_b_before_restore = list_snapshot(&client_b);
    assert_eq!(client_b_before_restore.len(), 3);
    assert_eq!(client_b_before_restore[0].0, "WRK-1");
    assert_eq!(client_b_before_restore[0].3, "doing");

    let old_cursor = {
        let index = SqliteIndex::open(&client_b.join("index.db")).unwrap();
        String::from_utf8(index.cursor("work").unwrap().unwrap().0).unwrap()
    };
    let (old_epoch, old_seq) = old_cursor.split_once(':').unwrap();
    assert_eq!(old_seq, "6");

    server.stop();
    for suffix in ["", "-wal", "-shm"] {
        let p = std::path::PathBuf::from(format!("{}{suffix}", db_path.display()));
        if p.exists() {
            std::fs::remove_file(&p).unwrap();
        }
    }
    std::fs::copy(&backup_path, &db_path).unwrap();

    let mut server = LiveServer::start_with_db(TEST_TOKEN, listener.try_clone().unwrap(), &db_path);
    assert_eq!(server.base_url, base_url);

    for title in [
        "post-restore-3",
        "post-restore-4",
        "post-restore-5",
        "post-restore-6",
    ] {
        cadet(&client_a).args(["add", title]).assert().success();
    }
    cadet(&client_a)
        .args(["mv", "WRK-2", "done"])
        .assert()
        .success();

    let cursor_right_before_sync = {
        let index = SqliteIndex::open(&client_b.join("index.db")).unwrap();
        String::from_utf8(index.cursor("work").unwrap().unwrap().0).unwrap()
    };
    assert_eq!(cursor_right_before_sync, old_cursor);

    register(&client_c, false);
    let truth = list_snapshot(&client_c);
    let converged_b = list_snapshot(&client_b);
    let converged_a = list_snapshot(&client_a);

    assert_eq!(converged_b, truth);
    assert_eq!(converged_a, truth);
    assert_eq!(
        truth
            .iter()
            .map(|(k, _, t, s)| (k.as_str(), t.as_str(), s.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("WRK-1", "keep-alpha", "todo"),
            ("WRK-2", "restore-me", "done"),
            ("WRK-3", "post-restore-3", "todo"),
            ("WRK-4", "post-restore-4", "todo"),
            ("WRK-5", "post-restore-5", "todo"),
            ("WRK-6", "post-restore-6", "todo"),
        ]
    );
    assert_ne!(
        converged_b[2].1, client_b_before_restore[1].1,
        "reused WRK-3 must carry the post-restore task UID"
    );

    let new_cursor = {
        let index = SqliteIndex::open(&client_b.join("index.db")).unwrap();
        String::from_utf8(index.cursor("work").unwrap().unwrap().0).unwrap()
    };
    let (new_epoch, new_seq) = new_cursor.split_once(':').unwrap();
    assert_ne!(new_epoch, old_epoch);
    assert_eq!(new_seq, "7");

    assert_eq!(list_snapshot(&client_b), truth);

    server.stop();
}

#[test]
fn proxy_520_to_524_and_truncated_body_report_uncertain_writes_without_replay() {
    let server = LiveServer::start();
    setup_claimable_remote_project(&server.base_url);
    let admin = tempfile::tempdir().unwrap();
    cadet(admin.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(admin.path())
        .args(["add", "Proxy target"])
        .assert()
        .success();

    let home = tempfile::tempdir().unwrap();
    for status in 520u16..=524 {
        let rem = Arc::new(AtomicUsize::new(2));
        let proxy = FaultProxy::start(
            &server.base_url,
            WriteFault::ProxyStatusWithoutForward(status),
            rem,
        );
        cadet(home.path())
            .args([
                "project",
                "add",
                "work",
                "--force",
                "--backend",
                "remote",
                "--url",
                &proxy.url,
                "--token",
                TEST_TOKEN,
            ])
            .assert()
            .success();

        cadet(home.path())
            .args(["set", "WRK-1", &format!("title=Unconfirmed {status}")])
            .assert()
            .failure()
            .stderr(predicate::str::contains(format!("HTTP {status}")))
            .stderr(predicate::str::contains("the change may have been saved"))
            .stderr(predicate::str::contains("cadet show WRK-1"));
        assert_eq!(
            proxy.task_puts.load(Ordering::Relaxed),
            1,
            "HTTP {status} must not automatically replay PUT"
        );

        cadet(home.path())
            .args(["rm", "WRK-1"])
            .assert()
            .failure()
            .stderr(predicate::str::contains(format!("HTTP {status}")))
            .stderr(predicate::str::contains("the deletion may have been saved"))
            .stderr(predicate::str::contains("cadet ls"));
        assert_eq!(
            proxy.task_deletes.load(Ordering::Relaxed),
            1,
            "HTTP {status} must not automatically replay DELETE"
        );
    }

    let rem_ok = Arc::new(AtomicUsize::new(1));
    let proxy_ok = FaultProxy::start(
        &server.base_url,
        WriteFault::ProxyStatusAfterForward(524),
        rem_ok,
    );
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--force",
            "--backend",
            "remote",
            "--url",
            &proxy_ok.url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["set", "WRK-1", "title=Confirmed after 524"])
        .assert()
        .success();
    assert_eq!(
        proxy_ok.task_puts.load(Ordering::Relaxed),
        1,
        "confirmed 524 must not replay PUT"
    );
    cadet(admin.path())
        .args(["show", "WRK-1"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Confirmed after 524"));

    let rem_trunc = Arc::new(AtomicUsize::new(1));
    let proxy_trunc = FaultProxy::start(
        &server.base_url,
        WriteFault::Truncated200BodyWithoutForward,
        rem_trunc,
    );
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--force",
            "--backend",
            "remote",
            "--url",
            &proxy_trunc.url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home.path())
        .args(["set", "WRK-1", "title=Truncated body"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("the change may have been saved"))
        .stderr(predicate::str::contains("cadet show WRK-1"));
    assert_eq!(
        proxy_trunc.task_puts.load(Ordering::Relaxed),
        1,
        "truncated body must not replay PUT"
    );
}

#[test]
fn refresh_renumber_lost_reply_and_earlier_landed_write_never_say_nothing_was_changed() {
    use std::io::{Read, Write};

    fn make_task(key: &str, title: &str, secs: i64) -> cadet_core::Task {
        let ts = jiff::Timestamp::from_second(1_700_000_000 + secs).unwrap();
        cadet_core::Task {
            uid: cadet_core::TaskUid::generate(),
            key: cadet_core::TaskKey::parse(key).unwrap(),
            title: title.into(),
            state: "todo".into(),
            priority: "normal".into(),
            created: ts,
            updated: ts,
            tags: Vec::new(),
            due: None,
            fields: std::collections::BTreeMap::new(),
            body: String::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
        }
    }

    struct DupServer {
        url: String,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for DupServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn start_dup_server(tasks: Vec<cadet_core::Task>, succeed_first_put: bool) -> DupServer {
        let config_toml = "[project]\nid = \"work\"\nname = \"Work\"\nprefix = \"WRK\"\n\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_loop = stop.clone();
        let next_key = Arc::new(AtomicUsize::new(10));
        let put_count = Arc::new(AtomicUsize::new(0));

        let handle = std::thread::spawn(move || {
            let task_dtos: Vec<cadet_remote_protocol::TaskDto> = tasks
                .iter()
                .map(|t| cadet_remote_protocol::TaskDto::from_task_legacy(t).unwrap())
                .collect();
            while !stop_loop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let header_end = loop {
                            match stream.read(&mut tmp) {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        break Some(pos + 4);
                                    }
                                }
                            }
                        };
                        let Some(header_end) = header_end else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                        let content_len: usize = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while buf.len() < header_end + content_len {
                            match stream.read(&mut tmp) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        }
                        let req_line = head.lines().next().unwrap_or("");
                        let json_reply = |stream: &mut std::net::TcpStream, body: String| {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                        };
                        if req_line.starts_with("GET /v1/projects/work/config") {
                            let body = serde_json::to_string(
                                &cadet_remote_protocol::ProjectConfigResponse {
                                    config_toml: config_toml.into(),
                                    version: 1,
                                    storage: None,
                                    checks_operations: true,
                                    supports_transfer: true,
                                    supports_custom_priorities: true,
                                    supports_parent: true,
                                    supports_remote_undo: false,
                                },
                            )
                            .unwrap();
                            json_reply(&mut stream, body);
                        } else if req_line.starts_with("GET /v1/projects/work/scan") {
                            let body = serde_json::to_string(
                                &cadet_remote_protocol::ScanResponse::Snapshot {
                                    tasks: task_dtos.clone(),
                                    cursor: "e:1".into(),
                                    complete: true,
                                    sub_tasks_incomplete: false,
                                    sub_task_projects: Vec::new(),
                                },
                            )
                            .unwrap();
                            json_reply(&mut stream, body);
                        } else if req_line.starts_with("POST /v1/projects/work/next-key") {
                            let number = next_key.fetch_add(1, Ordering::Relaxed) as u32;
                            let body =
                                serde_json::to_string(&cadet_remote_protocol::NextKeyResponse {
                                    number,
                                })
                                .unwrap();
                            json_reply(&mut stream, body);
                        } else if req_line.starts_with("PUT /v1/projects/work/tasks/") {
                            let n = put_count.fetch_add(1, Ordering::Relaxed);
                            if succeed_first_put && n == 0 {
                                let body = serde_json::to_string(
                                    &cadet_remote_protocol::PutTaskResponse {
                                        revision: "rev-1".into(),
                                        seq: 1,
                                    },
                                )
                                .unwrap();
                                json_reply(&mut stream, body);
                            } else {
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                            }
                        } else {
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        DupServer {
            url,
            stop,
            handle: Some(handle),
        }
    }

    let srv_a = start_dup_server(
        vec![
            make_task("WRK-1", "Original", 1),
            make_task("WRK-1", "Duplicate", 2),
        ],
        false,
    );
    let home_a = tempfile::tempdir().unwrap();
    cadet(home_a.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &srv_a.url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home_a.path())
        .args(["set", "WRK-1", "title=Changed"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("the change may have been saved"))
        .stderr(predicate::str::contains("cadet show WRK-10"))
        .stderr(predicate::str::contains("nothing was changed").not());
    drop(srv_a);

    let srv_b = start_dup_server(
        vec![
            make_task("WRK-1", "Original 1", 1),
            make_task("WRK-1", "Duplicate 1", 2),
            make_task("WRK-2", "Original 2", 3),
            make_task("WRK-2", "Duplicate 2", 4),
        ],
        true,
    );
    let home_b = tempfile::tempdir().unwrap();
    cadet(home_b.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            &srv_b.url,
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    cadet(home_b.path())
        .args(["set", "WRK-1", "title=Changed"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("the change may have been saved"))
        .stderr(predicate::str::contains("cadet show WRK-11"))
        .stderr(predicate::str::contains(
            "duplicate-key renumbering already saved WRK-10 during refresh",
        ))
        .stderr(predicate::str::contains("cadet ls"))
        .stderr(predicate::str::contains("nothing was changed").not());
    drop(srv_b);
}

#[test]
fn cli_remote_project_and_source_mutations_clear_active_outbox_targets() {
    use cadet_app::outbox::Outbox;
    use cadet_registry::Registry;
    use cadet_sources::outbox;

    let server = LiveServer::start();
    let home = tempfile::tempdir().unwrap();
    let local_dir = tempfile::tempdir().unwrap();

    cadet(home.path())
        .args([
            "project",
            "add",
            "orders",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--remote-project",
            "work",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();

    let reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let orders = reg.find("orders").unwrap().clone();
    let orders_base = outbox::target(&orders).unwrap();
    let orders_alice = outbox::target_for_identity(&orders, Some("alice")).unwrap();
    let queue = Outbox::open(home.path()).unwrap();

    queue.record_project_target(&orders_alice, true).unwrap();
    assert_eq!(
        queue.project_target_state(&orders_base).unwrap(),
        Some((orders_alice.clone(), true))
    );
    cadet(home.path())
        .args([
            "project",
            "add",
            "orders",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--remote-project",
            "work",
            "--token",
            TEST_TOKEN,
            "--force",
        ])
        .assert()
        .success();
    assert_eq!(queue.project_target_state(&orders_base).unwrap(), None);

    queue.record_project_target(&orders_alice, true).unwrap();
    let local_db = local_dir.path().join("orders.db");
    cadet(home.path())
        .args([
            "project",
            "add",
            "orders",
            "--backend",
            "local-db",
            "--path",
            local_db.to_str().unwrap(),
            "--force",
        ])
        .assert()
        .success();
    assert_eq!(queue.project_target_state(&orders_base).unwrap(), None);

    cadet(home.path())
        .args([
            "project",
            "add",
            "orders2",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--remote-project",
            "work",
            "--token",
            TEST_TOKEN,
        ])
        .assert()
        .success();
    let reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let orders2 = reg.find("orders2").unwrap().clone();
    let orders2_base = outbox::target(&orders2).unwrap();
    let orders2_alice = outbox::target_for_identity(&orders2, Some("alice")).unwrap();
    queue.record_project_target(&orders2_alice, true).unwrap();
    cadet(home.path())
        .args(["project", "rm", "orders2"])
        .assert()
        .success();
    assert_eq!(queue.project_target_state(&orders2_base).unwrap(), None);

    cadet(home.path())
        .args([
            "source",
            "add",
            "team",
            "--url",
            &server.base_url,
            "--token-stdin",
        ])
        .write_stdin(format!("{TEST_TOKEN}\n"))
        .assert()
        .success();
    let reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let team_work = reg.source_project("team", "work").unwrap();
    let team_base = outbox::target(&team_work).unwrap();
    let team_alice = outbox::target_for_identity(&team_work, Some("alice")).unwrap();

    queue.record_project_target(&team_alice, true).unwrap();
    cadet(home.path())
        .args(["source", "token", "team", "--token-stdin"])
        .write_stdin(format!("{TEST_TOKEN}\n"))
        .assert()
        .success();
    assert_eq!(queue.project_target_state(&team_base).unwrap(), None);

    queue.record_project_target(&team_alice, true).unwrap();
    cadet(home.path())
        .args(["source", "rm", "team"])
        .assert()
        .success();
    assert_eq!(queue.project_target_state(&team_base).unwrap(), None);
}
