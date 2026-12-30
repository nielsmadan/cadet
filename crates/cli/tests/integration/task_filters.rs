use crate::shared;

use assert_cmd::Command;
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::Storage;
use cadet_server::storage::configured::ConfiguredStorage;
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, mpsc};
use tokio::sync::oneshot;

const TOKEN: &str = "task-filters-test-token";

struct Server {
    url: String,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(storage: Arc<dyn Storage>) -> Self {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let router = build_router(AppState::new(storage, TOKEN.into(), 2 * 1024 * 1024));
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
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn cadet(home: &Path) -> Command {
    let mut cmd = Command::from_std(shared::cadet(home));
    cmd.env("HOME", home)
        .env("CADET_REMOTE_TOKEN", TOKEN)
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy");
    cmd
}

fn run(home: &Path, args: &[&str]) -> std::process::Output {
    cadet(home).args(args).output().unwrap()
}

fn ls_tasks(home: &Path, project: &str) -> Vec<(String, String)> {
    let out = run(home, &["--project", project, "ls", "--all", "--json"]);
    assert!(
        out.status.success(),
        "ls failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    val["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["key"].as_str().unwrap().to_string(),
                t["uid"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn ls_keys(home: &Path, project: &str) -> Vec<String> {
    ls_tasks(home, project)
        .into_iter()
        .map(|(k, _)| k)
        .collect()
}

#[test]
fn new_project_omits_match_and_legacy_configs_work_with_include_and_exclude() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = tmp.path().join("proj");

    let add = run(
        &home,
        &[
            "project",
            "add",
            "demo",
            "--backend",
            "markdown",
            "--path",
            proj.to_str().unwrap(),
            "--prefix",
            "DEMO",
            "--yes",
        ],
    );
    assert!(add.status.success(), "{add:?}");
    let generated = std::fs::read_to_string(proj.join("project.toml")).unwrap();
    assert!(!generated.contains("match ="), "{generated}");

    std::fs::write(
        proj.join("project.toml"),
        "[project]\nid = \"demo\"\nname = \"Demo\"\nprefix = \"DEMO\"\n\n\
         [tasks]\nmatch = \"all\"\ninclude = [\"tasks/**/*.md\", \"archive/keep.md\"]\n\
         exclude = [\"archive/**\", \"tasks/drafts/**\"]\n\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.join("tasks/nested")).unwrap();
    std::fs::create_dir_all(proj.join("tasks/drafts")).unwrap();
    std::fs::create_dir_all(proj.join("archive")).unwrap();
    std::fs::create_dir_all(proj.join("notes")).unwrap();

    std::fs::write(
        proj.join("tasks/nested/in.md"),
        "---\nstate: todo\ntitle: Included nested\n---\n",
    )
    .unwrap();
    let excluded_draft = "---\nstate: todo\ntitle: Excluded draft\n---\n";
    let excluded_archive = "---\nstate: todo\ntitle: Excluded archive\n---\n";
    let excluded_note = "---\nstate: todo\ntitle: Outside include\n---\n";
    std::fs::write(proj.join("tasks/drafts/d.md"), excluded_draft).unwrap();
    std::fs::write(proj.join("archive/keep.md"), excluded_archive).unwrap();
    std::fs::write(proj.join("notes/n.md"), excluded_note).unwrap();

    let adopt = run(&home, &["--project", "demo", "adopt"]);
    assert!(
        adopt.status.success(),
        "adopt failed: {}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    assert_eq!(ls_keys(&home, "demo"), vec!["DEMO-1"]);

    assert_eq!(
        std::fs::read_to_string(proj.join("tasks/drafts/d.md")).unwrap(),
        excluded_draft
    );
    assert_eq!(
        std::fs::read_to_string(proj.join("archive/keep.md")).unwrap(),
        excluded_archive
    );
    assert_eq!(
        std::fs::read_to_string(proj.join("notes/n.md")).unwrap(),
        excluded_note
    );

    let mv = run(&home, &["--project", "demo", "mv", "DEMO-1", "doing"]);
    assert!(mv.status.success(), "{mv:?}");
    let add_blocked = run(&home, &["--project", "demo", "add", "Top level blocked"]);
    assert!(!add_blocked.status.success());
    assert!(!proj.join("top-level-blocked.md").exists());

    std::fs::write(
        proj.join("project.toml"),
        "[project]\nid = \"demo\"\nname = \"Demo\"\nprefix = \"DEMO\"\n\n\
         [tasks]\nexclude = [\"../bad\"]\n\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let bad = run(&home, &["--project", "demo", "ls"]);
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("project.toml"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn project_readd_skips_excluded_unreadable_subdirectories() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join("archive/locked")).unwrap();
    std::fs::write(
        proj.join("project.toml"),
        "[project]\nid = \"demo\"\nname = \"Demo\"\nprefix = \"DEMO\"\n\
         [tasks]\nexclude = [\"archive/**\"]\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let locked = proj.join("archive/locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&locked).is_ok() {
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
        return;
    }

    let out = run(
        &home,
        &[
            "project",
            "add",
            "demo",
            "--backend",
            "markdown",
            "--path",
            proj.to_str().unwrap(),
            "--force",
        ],
    );
    let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
    assert!(
        out.status.success(),
        "re-add must skip excluded unreadable folder: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn server_and_remote_client_visibility_track_filter_changes_and_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let server_home = tmp.path().join("server-home");
    let client_home = tmp.path().join("client-home");
    let proj = tmp.path().join("proj");

    assert!(
        run(
            &server_home,
            &[
                "project",
                "add",
                "work",
                "--backend",
                "markdown",
                "--path",
                proj.to_str().unwrap(),
                "--prefix",
                "WRK",
                "--yes",
            ],
        )
        .status
        .success()
    );

    std::fs::create_dir_all(proj.join("archive")).unwrap();
    for i in 1..=6 {
        let out = run(
            &server_home,
            &["--project", "work", "add", &format!("Archived {i}")],
        );
        assert!(out.status.success(), "{out:?}");
        let slug = format!("archived-{i}.md");
        std::fs::rename(proj.join(&slug), proj.join("archive").join(&slug)).unwrap();
    }
    assert!(
        run(&server_home, &["--project", "work", "add", "Keep visible"])
            .status
            .success()
    );
    let initial_tasks = ls_tasks(&server_home, "work");
    assert_eq!(initial_tasks.len(), 7);

    let archived_snapshot: Vec<(String, Vec<u8>)> = (1..=6)
        .map(|i| {
            let rel = format!("archive/archived-{i}.md");
            let bytes = std::fs::read(proj.join(&rel)).unwrap();
            (rel, bytes)
        })
        .collect();

    let storage = Arc::new(ConfiguredStorage::open(server_home.clone(), None).unwrap());
    let server = Server::start(storage);

    let remote_project_add = run(
        &client_home,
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
    assert!(
        remote_project_add.status.success(),
        "remote project add failed: {}",
        String::from_utf8_lossy(&remote_project_add.stderr)
    );
    assert_eq!(ls_keys(&client_home, "work").len(), 7);

    let cfg_path = proj.join("project.toml");
    let orig_cfg = std::fs::read_to_string(&cfg_path).unwrap();
    std::fs::write(
        &cfg_path,
        format!("{orig_cfg}\n[tasks]\nexclude = [\"archive/**\"]\n"),
    )
    .unwrap();

    assert_eq!(ls_keys(&server_home, "work"), vec!["WRK-7"]);
    assert_eq!(ls_keys(&client_home, "work"), vec!["WRK-7"]);

    let remote_add = run(&client_home, &["--project", "work", "add", "From client"]);
    assert!(
        remote_add.status.success(),
        "remote add failed: {}",
        String::from_utf8_lossy(&remote_add.stderr)
    );
    assert_eq!(ls_keys(&client_home, "work"), vec!["WRK-7", "WRK-8"]);

    std::fs::write(
        &cfg_path,
        format!("{orig_cfg}\n[tasks]\ninclude = [\"tasks/**/*.md\"]\n"),
    )
    .unwrap();
    let blocked_remote_add = run(
        &client_home,
        &["--project", "work", "add", "Blocked remote"],
    );
    assert!(!blocked_remote_add.status.success());
    let err = String::from_utf8_lossy(&blocked_remote_add.stderr);
    assert!(err.contains("[tasks]"), "{err}");
    assert!(!proj.join("blocked-remote.md").exists());

    std::fs::write(&cfg_path, &orig_cfg).unwrap();
    let restored = ls_tasks(&client_home, "work");
    assert_eq!(
        restored.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        vec![
            "WRK-1", "WRK-2", "WRK-3", "WRK-4", "WRK-5", "WRK-6", "WRK-7", "WRK-8"
        ]
    );
    for (orig_key, orig_uid) in &initial_tasks {
        assert!(
            restored.iter().any(|(k, u)| k == orig_key && u == orig_uid),
            "expected {orig_key} ({orig_uid}) in {restored:?}"
        );
    }
    for (rel, bytes) in archived_snapshot {
        assert_eq!(std::fs::read(proj.join(&rel)).unwrap(), bytes);
    }

    std::fs::write(
        &cfg_path,
        format!("{orig_cfg}\n[tasks]\nexclude = [\"archive/**\"]\n"),
    )
    .unwrap();
    assert_eq!(ls_keys(&client_home, "work"), vec!["WRK-7", "WRK-8"]);
    drop(server);

    let cached_out = run(
        &client_home,
        &["--project", "work", "ls", "--all", "--json"],
    );
    assert!(cached_out.status.success());
    let cached_json: Value = serde_json::from_slice(&cached_out.stdout).unwrap();
    assert_eq!(cached_json["cached"], Value::Bool(true));
    let cached_keys: Vec<&str> = cached_json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert_eq!(cached_keys, vec!["WRK-7", "WRK-8"]);
}

#[test]
fn cli_undo_rejected_scan_and_symlink_respect_exclude_filters() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(&proj).unwrap();

    let add_proj = run(
        &home,
        &[
            "project",
            "add",
            "flt",
            "--path",
            proj.to_str().unwrap(),
            "--name",
            "Filter",
            "--prefix",
            "FLT",
            "--backend",
            "markdown",
            "--yes",
        ],
    );
    assert!(add_proj.status.success());

    assert!(
        run(&home, &["--project", "flt", "add", "mine"])
            .status
            .success()
    );
    assert!(
        run(&home, &["--project", "flt", "add", "theirs"])
            .status
            .success()
    );
    let orig_cfg = std::fs::read_to_string(proj.join("project.toml")).unwrap();
    let theirs_bytes = std::fs::read(proj.join("theirs.md")).unwrap();

    let preview_before = run(&home, &["--project", "flt", "undo"]);
    let op_id = shared::last_change(&preview_before);

    std::fs::write(
        proj.join("project.toml"),
        format!("{orig_cfg}\n[tasks]\nexclude = [\"theirs.md\"]\n"),
    )
    .unwrap();
    assert_eq!(ls_keys(&home, "flt"), vec!["FLT-1"]);

    for args in [
        vec!["--project", "flt", "undo"],
        vec!["--project", "flt", "undo", "--op", &op_id],
        vec!["--project", "flt", "undo", "--op", &op_id, "--force"],
    ] {
        let out = run(&home, &args);
        assert!(!out.status.success(), "expected refusal for {args:?}");
        assert_eq!(std::fs::read(proj.join("theirs.md")).unwrap(), theirs_bytes);
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(proj.join("theirs.md"), proj.join("alias.md")).unwrap();
        assert_eq!(ls_keys(&home, "flt"), vec!["FLT-1"]);
        let mv_out = run(&home, &["--project", "flt", "mv", "FLT-2", "doing"]);
        assert!(!mv_out.status.success());
        assert_eq!(std::fs::read(proj.join("theirs.md")).unwrap(), theirs_bytes);
        std::fs::remove_file(proj.join("alias.md")).unwrap();
    }

    std::fs::write(proj.join("project.toml"), &orig_cfg).unwrap();
    let undo_after = run(&home, &["--project", "flt", "undo", "--op", &op_id]);
    assert!(
        undo_after.status.success(),
        "{}",
        String::from_utf8_lossy(&undo_after.stderr)
    );
    assert!(!proj.join("theirs.md").exists());

    assert!(
        run(&home, &["--project", "flt", "add", "theirs"])
            .status
            .success()
    );
    for i in 1..=5 {
        assert!(
            run(&home, &["--project", "flt", "add", &format!("extra {i}")])
                .status
                .success()
        );
    }
    assert_eq!(ls_keys(&home, "flt").len(), 7);

    let displaced = dir.path().join("displaced");
    std::fs::create_dir_all(&displaced).unwrap();
    for entry in std::fs::read_dir(&proj).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "md")
            && path.file_name().is_some_and(|n| n != "theirs.md")
        {
            std::fs::rename(&path, displaced.join(path.file_name().unwrap())).unwrap();
        }
    }
    std::fs::write(
        proj.join("project.toml"),
        format!("{orig_cfg}\n[tasks]\nexclude = [\"theirs.md\"]\n"),
    )
    .unwrap();

    let ls_out = run(&home, &["--project", "flt", "ls", "--all", "--json"]);
    assert!(ls_out.status.success());
    let stderr = String::from_utf8_lossy(&ls_out.stderr);
    assert!(stderr.contains("6"), "{stderr}");
    let listed: Vec<String> = serde_json::from_slice::<Value>(&ls_out.stdout).unwrap()["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["title"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(listed.len(), 6, "{listed:?}");
    assert!(!listed.iter().any(|title| title == "theirs"), "{listed:?}");
}

#[test]
fn cli_hidden_highest_key_survives_deleted_index_rebuild_and_unhide() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(proj.join("archive")).unwrap();

    let init = run(
        &home,
        &[
            "project",
            "add",
            "flt",
            "--backend",
            "markdown",
            "--path",
            proj.to_str().unwrap(),
            "--prefix",
            "FLT",
            "--name",
            "Filtered",
        ],
    );
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let orig_cfg = std::fs::read_to_string(proj.join("project.toml")).unwrap();

    assert!(
        run(&home, &["--project", "flt", "add", "First"])
            .status
            .success()
    );
    assert!(
        run(&home, &["--project", "flt", "add", "Second"])
            .status
            .success()
    );
    assert!(
        run(&home, &["--project", "flt", "add", "Third"])
            .status
            .success()
    );
    let third_src = proj.join("third.md");
    let third_archived = proj.join("archive/third.md");
    std::fs::rename(&third_src, &third_archived).unwrap();
    let third_bytes = std::fs::read(&third_archived).unwrap();
    assert_eq!(ls_keys(&home, "flt"), vec!["FLT-1", "FLT-2", "FLT-3"]);

    std::fs::write(
        proj.join("project.toml"),
        format!("{orig_cfg}\n[tasks]\nexclude = [\"archive/**\"]\n"),
    )
    .unwrap();
    assert_eq!(ls_keys(&home, "flt"), vec!["FLT-1", "FLT-2"]);
    assert_eq!(std::fs::read(&third_archived).unwrap(), third_bytes);

    for suffix in ["", "-wal", "-shm"] {
        let p = home.join(format!("index.db{suffix}"));
        if p.exists() {
            std::fs::remove_file(p).unwrap();
        }
    }

    assert_eq!(ls_keys(&home, "flt"), vec!["FLT-1", "FLT-2"]);
    let fourth = run(&home, &["--project", "flt", "add", "Fourth"]);
    assert!(
        fourth.status.success(),
        "{}",
        String::from_utf8_lossy(&fourth.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&fourth.stdout), "FLT-4  Fourth\n");

    std::fs::write(proj.join("project.toml"), &orig_cfg).unwrap();
    assert_eq!(
        ls_keys(&home, "flt"),
        vec!["FLT-1", "FLT-2", "FLT-3", "FLT-4"]
    );
    assert_eq!(std::fs::read(&third_archived).unwrap(), third_bytes);
}
