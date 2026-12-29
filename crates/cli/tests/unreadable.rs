mod shared;

#[cfg(unix)]
mod unix_tests {
    use crate::shared;
    use assert_cmd::Command;
    use cadet_server::http::{AppState, build_router};
    use cadet_server::storage::Storage;
    use cadet_server::storage::configured::ConfiguredStorage;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, mpsc};
    use tokio::sync::oneshot;

    const TOKEN: &str = "unreadable-test-token";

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
                    let router =
                        build_router(AppState::new(storage, TOKEN.into(), 2 * 1024 * 1024));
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
            let _ = self.shutdown.take().unwrap().send(());
            let _ = self.thread.take().unwrap().join();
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

    fn task_uid(home: &Path, key: &str) -> String {
        let out = run(home, &["show", key, "--json"]);
        assert!(
            out.status.success(),
            "show {key} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["task"]["uid"].as_str().unwrap().to_string()
    }

    fn run(home: &Path, args: &[&str]) -> std::process::Output {
        cadet(home).args(args).output().unwrap()
    }

    fn init_local_project(home: &Path, folder: &Path) {
        std::fs::create_dir_all(home).unwrap();
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(
            folder.join("project.toml"),
            "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\n\
             [[fields]]\nname = \"owner\"\ntype = \"str\"\nrequired = false\n",
        )
        .unwrap();
        let out = run(
            home,
            &[
                "project",
                "add",
                "p",
                "--path",
                folder.to_str().unwrap(),
                "--force",
            ],
        );
        assert!(
            out.status.success(),
            "project add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(run(home, &["add", "healthy one"]).status.success());
        assert!(run(home, &["add", "target task"]).status.success());
    }

    #[derive(Clone, Copy)]
    enum BadKind {
        NotUtf8,
        NoPermission,
        BrokenLink,
    }

    fn make_bad_existing(folder: &Path, kind: BadKind) -> (PathBuf, &'static str) {
        let path = folder.join("target-task.md");
        match kind {
            BadKind::NotUtf8 => {
                let mut bytes = std::fs::read(&path).unwrap();
                bytes.extend_from_slice(b"\xff\xfe\xfd\n");
                std::fs::write(&path, bytes).unwrap();
            }
            BadKind::NoPermission => {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
            BadKind::BrokenLink => {
                std::fs::remove_file(&path).unwrap();
                symlink(folder.join("missing-target.md"), &path).unwrap();
            }
        }
        (path, "target-task.md")
    }

    fn restore_bad_existing(path: &Path, kind: BadKind, original: &[u8]) {
        match kind {
            BadKind::NotUtf8 => std::fs::write(path, original).unwrap(),
            BadKind::NoPermission => {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
                std::fs::write(path, original).unwrap();
            }
            BadKind::BrokenLink => {
                std::fs::remove_file(path).unwrap();
                std::fs::write(path, original).unwrap();
            }
        }
    }

    fn assert_local_commands_name_file(kind: BadKind) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let folder = dir.path().join("proj");
        init_local_project(&home, &folder);
        let uid1 = task_uid(&home, "P-1");
        let uid2 = task_uid(&home, "P-2");
        let original = std::fs::read(folder.join("target-task.md")).unwrap();
        let (bad_path, name) = make_bad_existing(&folder, kind);

        for args in [
            vec!["ls"],
            vec!["doctor"],
            vec![
                "claim", "--uid", &uid1, "--owner", "alice", "--from", "todo", "--to", "doing",
                "P-1",
            ],
            vec!["set", "P-1", "title=updated"],
            vec!["add", "third task"],
        ] {
            let out = run(&home, &args);
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{args:?} failed: {combined}");
            assert!(
                combined.contains(name),
                "{args:?} output did not name `{name}`: {combined}"
            );
        }

        let rm_out = run(&home, &["rm", "P-1"]);
        assert!(
            !rm_out.status.success(),
            "rm must refuse on incomplete scan"
        );
        let rm_err = String::from_utf8_lossy(&rm_out.stderr);
        assert!(
            rm_err.contains(name),
            "rm error must name `{name}`: {rm_err}"
        );

        for args in [
            vec!["show", "P-2"],
            vec!["set", "P-2", "title=blocked"],
            vec!["mv", "P-2", "doing"],
            vec!["done", "P-2"],
            vec![
                "claim", "--uid", &uid2, "--owner", "alice", "--from", "todo", "--to", "doing",
                "P-2",
            ],
        ] {
            let out = run(&home, &args);
            assert!(
                !out.status.success(),
                "{args:?} on unreadable task must fail"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains(&format!("P-2: `{name}` could not be read")),
                "{args:?} error must name `P-2: `{name}` could not be read`: {err}"
            );
        }

        restore_bad_existing(&bad_path, kind, &original);
    }

    #[test]
    fn local_commands_name_unreadable_file_for_all_three_causes() {
        for kind in [BadKind::NotUtf8, BadKind::NoPermission, BadKind::BrokenLink] {
            assert_local_commands_name_file(kind);
        }
    }

    #[test]
    fn non_utf8_new_file_key_is_counted_for_add() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let folder = dir.path().join("proj");
        init_local_project(&home, &folder);

        std::fs::write(
            folder.join("ext.md"),
            b"---\nkey: P-5\nstate: todo\ntitle: caf\xe9\n---\n",
        )
        .unwrap();

        let out = run(&home, &["add", "after ext"]);
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("P-6"), "expected P-6, got: {stdout}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("ext.md"),
            "expected ext.md in stderr: {stderr}"
        );
    }

    #[test]
    fn unreadable_new_file_collision_is_renumbered_once_readable() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let folder = dir.path().join("proj");
        init_local_project(&home, &folder);

        let locked = folder.join("hidden.md");
        std::fs::write(
            &locked,
            "---\nuid: 01JAAAAAAAAAAAAAAAAAAAAA01\nkey: P-3\nstate: todo\ntitle: earlier\ncreated: 2020-01-01T00:00:00Z\nupdated: 2020-01-01T00:00:00Z\n---\n",
        )
        .unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let out = run(&home, &["add", "new P-3"]);
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("P-3"));

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        let ls = run(&home, &["ls"]);
        assert!(ls.status.success());
        let stdout = String::from_utf8_lossy(&ls.stdout);
        assert!(stdout.contains("earlier"), "got: {stdout}");
        assert!(stdout.contains("new P-3"), "got: {stdout}");
        assert!(stdout.contains("P-3"), "got: {stdout}");
        assert!(stdout.contains("P-4"), "got: {stdout}");
    }

    #[test]
    fn more_than_five_unreadable_files_prints_first_five_and_count() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let folder = dir.path().join("proj");
        init_local_project(&home, &folder);

        for i in 1..=7 {
            let p = folder.join(format!("bad-{i}.md"));
            symlink(folder.join(format!("missing-{i}.md")), &p).unwrap();
        }
        let out = run(&home, &["ls"]);
        assert!(out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("bad-1.md, bad-2.md, bad-3.md, bad-4.md, bad-5.md, and 2 more"),
            "unexpected stderr: {stderr}"
        );
    }

    fn assert_served_commands_and_client_retention(kind: BadKind) {
        let dir = tempfile::tempdir().unwrap();
        let server_home = dir.path().join("server-home");
        let client_home = dir.path().join("client-home");
        let folder = dir.path().join("proj");
        init_local_project(&server_home, &folder);

        let storage = Arc::new(ConfiguredStorage::open(server_home.clone(), None).unwrap());
        let server = Server::start(storage);
        std::fs::create_dir_all(&client_home).unwrap();
        let add_remote = run(
            &client_home,
            &[
                "project",
                "add",
                "p",
                "--backend",
                "remote",
                "--url",
                &server.url,
                "--token",
                TOKEN,
            ],
        );
        assert!(
            add_remote.status.success(),
            "remote project add failed: {}",
            String::from_utf8_lossy(&add_remote.stderr)
        );

        let initial = run(&client_home, &["ls"]);
        assert!(
            initial.status.success(),
            "initial client ls failed: {}",
            String::from_utf8_lossy(&initial.stderr)
        );
        assert!(String::from_utf8_lossy(&initial.stdout).contains("target task"));
        let uid1 = task_uid(&client_home, "P-1");
        let uid2 = task_uid(&client_home, "P-2");

        let original = std::fs::read(folder.join("target-task.md")).unwrap();
        let (bad_path, name) = make_bad_existing(&folder, kind);

        let ls = run(&client_home, &["ls"]);
        assert!(
            ls.status.success(),
            "client ls failed: {}",
            String::from_utf8_lossy(&ls.stderr)
        );
        assert!(
            String::from_utf8_lossy(&ls.stdout).contains("target task"),
            "client dropped unreadable task: {}",
            String::from_utf8_lossy(&ls.stdout)
        );

        for args in [
            vec!["doctor"],
            vec![
                "claim", "--uid", &uid1, "--owner", "alice", "--from", "todo", "--to", "doing",
                "P-1",
            ],
            vec!["set", "P-1", "title=updated-remote"],
            vec!["add", "remote third"],
        ] {
            let out = run(&client_home, &args);
            assert!(
                out.status.success(),
                "remote {args:?} failed: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }

        for args in [
            vec!["set", "P-2", "title=blocked"],
            vec!["mv", "P-2", "doing"],
            vec![
                "claim", "--uid", &uid2, "--owner", "alice", "--from", "todo", "--to", "doing",
                "P-2",
            ],
        ] {
            let out = run(&client_home, &args);
            assert!(
                !out.status.success(),
                "remote {args:?} on unreadable task must fail"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains(&format!("P-2: `{name}` could not be read")),
                "remote {args:?} error must name `P-2: `{name}` could not be read`: {err}"
            );
        }

        let updated_bytes = String::from_utf8(original.clone())
            .unwrap()
            .replace("target task", "restored task")
            .into_bytes();
        restore_bad_existing(&bad_path, kind, &updated_bytes);

        let recovered = run(&client_home, &["ls"]);
        assert!(recovered.status.success());
        let stdout = String::from_utf8_lossy(&recovered.stdout);
        assert!(
            stdout.contains("restored task"),
            "client did not update restored task: {stdout}"
        );
    }

    #[test]
    fn served_commands_and_client_retention_work_for_all_three_causes() {
        for kind in [BadKind::NotUtf8, BadKind::NoPermission, BadKind::BrokenLink] {
            assert_served_commands_and_client_retention(kind);
        }
    }

    #[test]
    fn unreadable_task_with_readable_copy_refuses_writes_and_undo_leaves_copy_untouched() {
        for copy_name in ["a-copy.md", "z-copy.md"] {
            for seen_before in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let home = dir.path().join("home");
                let folder = dir.path().join("proj");
                init_local_project(&home, &folder);
                assert!(
                    run(&home, &["set", "P-2", "title=before unreadable"])
                        .status
                        .success()
                );
                let uid2 = task_uid(&home, "P-2");
                let original = std::fs::read(folder.join("target-task.md")).unwrap();
                let copy_bytes = String::from_utf8(original.clone())
                    .unwrap()
                    .replace("before unreadable", "copy title")
                    .into_bytes();
                let copy_path = folder.join(copy_name);
                std::fs::write(&copy_path, &copy_bytes).unwrap();
                if seen_before {
                    assert!(run(&home, &["ls"]).status.success());
                }

                let target_path = folder.join("target-task.md");
                std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o000))
                    .unwrap();

                for args in [
                    vec!["show", "P-2"],
                    vec!["set", "P-2", "title=blocked"],
                    vec!["mv", "P-2", "doing"],
                    vec!["done", "P-2"],
                    vec!["rm", "P-2"],
                    vec![
                        "claim", "--uid", &uid2, "--owner", "alice", "--from", "todo", "--to",
                        "doing", "P-2",
                    ],
                ] {
                    let out = run(&home, &args);
                    assert!(
                        !out.status.success(),
                        "{args:?} with copy {copy_name} (seen_before={seen_before}) must fail"
                    );
                    let err = String::from_utf8_lossy(&out.stderr);
                    assert!(
                        err.contains("target-task.md"),
                        "{args:?} must name target-task.md: {err}"
                    );
                }
                assert_eq!(std::fs::read(&copy_path).unwrap(), copy_bytes);

                let undo_out = run(&home, &["undo"]);
                assert!(!undo_out.status.success());
                let undo_err = String::from_utf8_lossy(&undo_out.stderr);
                assert!(
                    undo_err.contains("target-task.md") && undo_err.contains("nothing was changed"),
                    "unexpected undo stderr: {undo_err}"
                );
                assert_eq!(std::fs::read(&copy_path).unwrap(), copy_bytes);

                std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                std::fs::write(&target_path, &original).unwrap();

                let shown = run(&home, &["show", "P-2", "--json"]);
                assert!(shown.status.success());
                let v: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
                assert_eq!(v["task"]["title"], "before unreadable");
            }
        }
    }

    #[test]
    fn edit_refuses_and_keeps_draft_when_original_becomes_unreadable_with_copy() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let folder = dir.path().join("proj");
        init_local_project(&home, &folder);

        let original = std::fs::read(folder.join("target-task.md")).unwrap();
        let copy_bytes = String::from_utf8(original.clone())
            .unwrap()
            .replace("target task", "copy title")
            .into_bytes();
        let copy_path = folder.join("a-copy.md");
        let copy_seed = dir.path().join("copy-seed.md");
        std::fs::write(&copy_seed, &copy_bytes).unwrap();

        let target_path = folder.join("target-task.md");
        let editor = dir.path().join("ed.sh");
        std::fs::write(
            &editor,
            format!(
                "#!/bin/sh\ncp \"{}\" \"{}\"\nchmod 000 \"{}\"\nprintf '\\nedited body\\n' >> \"$1\"\n",
                copy_seed.display(),
                copy_path.display(),
                target_path.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = cadet(&home)
            .env("EDITOR", &editor)
            .args(["edit", "P-2"])
            .output()
            .unwrap();
        std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("target-task.md"),
            "edit error must name target-task.md: {err}"
        );
        assert!(
            err.contains("your edit is saved in"),
            "edit error must say where draft is kept: {err}"
        );
        assert_eq!(std::fs::read(&copy_path).unwrap(), copy_bytes);
    }

    #[test]
    fn served_unreadable_task_with_readable_copy_refuses_writes() {
        for copy_name in ["a-copy.md", "z-copy.md"] {
            for seen_before in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let server_home = dir.path().join("server-home");
                let client_home = dir.path().join("client-home");
                let folder = dir.path().join("proj");
                init_local_project(&server_home, &folder);

                let storage = Arc::new(ConfiguredStorage::open(server_home.clone(), None).unwrap());
                let server = Server::start(storage);
                std::fs::create_dir_all(&client_home).unwrap();
                assert!(
                    run(
                        &client_home,
                        &[
                            "project",
                            "add",
                            "p",
                            "--backend",
                            "remote",
                            "--url",
                            &server.url,
                            "--token",
                            TOKEN,
                        ],
                    )
                    .status
                    .success()
                );
                assert!(run(&client_home, &["ls"]).status.success());
                let uid2 = task_uid(&client_home, "P-2");

                let original = std::fs::read(folder.join("target-task.md")).unwrap();
                let copy_bytes = String::from_utf8(original.clone())
                    .unwrap()
                    .replace("target task", "copy title")
                    .into_bytes();
                let copy_path = folder.join(copy_name);
                std::fs::write(&copy_path, &copy_bytes).unwrap();
                if seen_before {
                    assert!(run(&client_home, &["ls"]).status.success());
                }

                let target_path = folder.join("target-task.md");
                std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o000))
                    .unwrap();

                for args in [
                    vec!["set", "P-2", "title=blocked"],
                    vec!["mv", "P-2", "doing"],
                    vec!["done", "P-2"],
                    vec![
                        "claim", "--uid", &uid2, "--owner", "alice", "--from", "todo", "--to",
                        "doing", "P-2",
                    ],
                ] {
                    let out = run(&client_home, &args);
                    assert!(
                        !out.status.success(),
                        "remote {args:?} with copy {copy_name} must fail"
                    );
                    let err = String::from_utf8_lossy(&out.stderr);
                    assert!(
                        err.contains("P-2: `target-task.md` could not be read"),
                        "remote {args:?} must name P-2: `target-task.md` could not be read: {err}"
                    );
                }
                let rm = run(&client_home, &["rm", "P-2"]);
                assert!(!rm.status.success());
                assert!(
                    String::from_utf8_lossy(&rm.stderr)
                        .contains("P-2: `target-task.md` could not be read")
                );
                assert_eq!(std::fs::read(&copy_path).unwrap(), copy_bytes);

                std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                let shown = run(&client_home, &["ls"]);
                assert!(shown.status.success());
                assert!(String::from_utf8_lossy(&shown.stdout).contains("target task"));
            }
        }
    }

    #[test]
    fn doctor_lists_unwritable_file_and_direct_write_names_path() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let folder = tmp.path().join("vault");
        init_local_project(&home, &folder);

        let ro = folder.join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::write(
            ro.join("n.md"),
            "---\ntitle: RO note\nstate: todo\n---\nx\n",
        )
        .unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();

        let adopt = run(&home, &["adopt"]);
        assert!(
            !adopt.status.success(),
            "adopt with only held write must fail"
        );
        let adopt_err = String::from_utf8_lossy(&adopt.stderr);
        assert!(
            adopt_err.contains("ro/n.md"),
            "adopt stderr must name ro/n.md: {adopt_err}"
        );

        let conn = rusqlite::Connection::open(home.join("index.db")).unwrap();
        conn.execute("UPDATE pending SET since_ms = since_ms - 120000", [])
            .unwrap();
        drop(conn);

        let doctor = run(&home, &["doctor"]);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(doctor.status.success(), "doctor must succeed");
        let doctor_out = String::from_utf8_lossy(&doctor.stdout);
        assert!(
            doctor_out.contains("unwritable file: ro/n.md"),
            "doctor must list ro/n.md: {doctor_out}"
        );

        let ro_task_dir = folder.join("locked");
        std::fs::create_dir_all(&ro_task_dir).unwrap();
        std::fs::write(
            ro_task_dir.join("task.md"),
            "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5FAV\nkey: P-9\ntitle: Locked\nstate: todo\n---\n",
        )
        .unwrap();
        assert!(run(&home, &["ls"]).status.success());
        std::fs::set_permissions(&ro_task_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let set = run(&home, &["set", "P-9", "title=new"]);
        std::fs::set_permissions(&ro_task_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            !set.status.success(),
            "direct write to read-only file must fail"
        );
        let set_err = String::from_utf8_lossy(&set.stderr);
        assert!(
            set_err.contains("task.md"),
            "direct write error must name task.md: {set_err}"
        );
    }

    #[test]
    fn remote_unwritable_note_keeps_serving_healthy_tasks_and_adds() {
        let tmp = tempfile::tempdir().unwrap();
        let server_home = tmp.path().join("server-home");
        let client_home = tmp.path().join("client-home");
        let folder = tmp.path().join("vault");
        init_local_project(&server_home, &folder);

        let ro = folder.join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::write(
            ro.join("n.md"),
            "---\ntitle: RO note\nstate: todo\n---\nx\n",
        )
        .unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(run(&server_home, &["ls"]).status.success());

        let conn = rusqlite::Connection::open(server_home.join("index.db")).unwrap();
        conn.execute("UPDATE pending SET since_ms = since_ms - 120000", [])
            .unwrap();
        drop(conn);

        let storage = ConfiguredStorage::open(server_home.clone(), None).unwrap();
        let server = Server::start(Arc::new(storage));

        assert!(
            run(
                &client_home,
                &[
                    "project",
                    "add",
                    "p",
                    "--backend",
                    "remote",
                    "--url",
                    &server.url,
                    "--token",
                    TOKEN,
                ],
            )
            .status
            .success()
        );

        let ls = run(&client_home, &["ls"]);
        assert!(ls.status.success(), "remote ls must succeed");
        let ls_out = String::from_utf8_lossy(&ls.stdout);
        assert!(ls_out.contains("healthy one"), "{ls_out}");

        let add = run(&client_home, &["add", "from client"]);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(add.status.success(), "remote add must succeed");
    }

    #[test]
    fn direct_edit_is_shown_while_another_known_file_is_unreadable_and_recovers() {
        for kind in [BadKind::NotUtf8, BadKind::NoPermission, BadKind::BrokenLink] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let folder = dir.path().join("proj");
            init_local_project(&home, &folder);
            assert!(run(&home, &["ls"]).status.success());

            let original_bad = std::fs::read(folder.join("target-task.md")).unwrap();
            let (bad_path, name) = make_bad_existing(&folder, kind);

            let healthy_path = folder.join("healthy-one.md");
            let edited = std::fs::read_to_string(&healthy_path)
                .unwrap()
                .replace("healthy one", "healthy one edited directly");
            std::fs::write(&healthy_path, edited).unwrap();

            let ls = run(&home, &["ls"]);
            assert!(ls.status.success(), "ls failed: {:?}", ls);
            let stdout = String::from_utf8_lossy(&ls.stdout);
            let stderr = String::from_utf8_lossy(&ls.stderr);
            assert!(
                stdout.contains("healthy one edited directly"),
                "direct edit must appear in ls: {stdout}"
            );
            assert!(
                stdout.contains("target task"),
                "cached unreadable task must stay in ls: {stdout}"
            );
            assert!(
                stderr.contains(name),
                "ls stderr must warn about `{name}`: {stderr}"
            );

            for guarded in [
                vec!["rm", "P-1"],
                vec!["depends", "add", "P-1", "P-2"],
                vec!["parent", "set", "P-1", "P-2"],
                vec!["doctor", "repair-state", "todo", "doing"],
                vec!["project", "state", "rm", "doing"],
            ] {
                let out = run(&home, &guarded);
                assert!(
                    !out.status.success(),
                    "{guarded:?} must refuse while scan is incomplete"
                );
            }

            let restored_bytes = String::from_utf8(original_bad.clone())
                .unwrap()
                .replace("target task", "target task restored")
                .into_bytes();
            restore_bad_existing(&bad_path, kind, &restored_bytes);

            let after = run(&home, &["ls"]);
            assert!(after.status.success());
            let after_out = String::from_utf8_lossy(&after.stdout);
            let after_err = String::from_utf8_lossy(&after.stderr);
            assert!(after_out.contains("healthy one edited directly"));
            assert!(after_out.contains("target task restored"));
            assert!(
                !after_err.contains(name),
                "warning must clear after recovery: {after_err}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn direct_edit_is_shown_while_another_known_file_is_not_downloaded_yet() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let folder = dir.path().join("proj");
        init_local_project(&home, &folder);
        assert!(run(&home, &["ls"]).status.success());

        let sidecar = folder.join(".target-task.md.icloud");
        std::fs::write(&sidecar, "").unwrap();

        let healthy_path = folder.join("healthy-one.md");
        let edited = std::fs::read_to_string(&healthy_path)
            .unwrap()
            .replace("healthy one", "edited while icloud placeholder");
        std::fs::write(&healthy_path, edited).unwrap();

        let ls = run(&home, &["ls"]);
        assert!(ls.status.success());
        let stdout = String::from_utf8_lossy(&ls.stdout);
        let stderr = String::from_utf8_lossy(&ls.stderr);
        assert!(stdout.contains("edited while icloud placeholder"));
        assert!(stdout.contains("target task"));
        assert!(
            stderr.contains("not downloaded yet") && stderr.contains("target-task.md"),
            "unexpected stderr: {stderr}"
        );

        let show_unmat = run(&home, &["show", "P-2"]);
        assert!(!show_unmat.status.success());
        assert!(
            String::from_utf8_lossy(&show_unmat.stderr)
                .contains("P-2: `target-task.md` is not downloaded yet")
        );

        std::fs::remove_file(&sidecar).unwrap();
        let after = run(&home, &["ls"]);
        assert!(after.status.success());
        assert!(!String::from_utf8_lossy(&after.stderr).contains("target-task.md"));
    }

    #[test]
    fn served_direct_edit_is_shown_while_another_known_file_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let server_home = dir.path().join("server-home");
        let client_home = dir.path().join("client-home");
        let folder = dir.path().join("proj");
        init_local_project(&server_home, &folder);

        let storage = Arc::new(ConfiguredStorage::open(server_home.clone(), None).unwrap());
        let server = Server::start(storage);
        std::fs::create_dir_all(&client_home).unwrap();
        assert!(
            run(
                &client_home,
                &[
                    "project",
                    "add",
                    "p",
                    "--backend",
                    "remote",
                    "--url",
                    &server.url,
                    "--token",
                    TOKEN,
                ],
            )
            .status
            .success()
        );
        assert!(run(&client_home, &["ls"]).status.success());

        let bad_path = folder.join("target-task.md");
        std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o000)).unwrap();

        let healthy_path = folder.join("healthy-one.md");
        let edited = std::fs::read_to_string(&healthy_path)
            .unwrap()
            .replace("healthy one", "served direct edit");
        std::fs::write(&healthy_path, edited).unwrap();

        let ls = run(&client_home, &["ls"]);
        std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(ls.status.success());
        let stdout = String::from_utf8_lossy(&ls.stdout);
        assert!(
            stdout.contains("served direct edit"),
            "remote ls must show direct edit to readable file: {stdout}"
        );
        assert!(
            stdout.contains("target task"),
            "remote ls must retain unreadable task: {stdout}"
        );
    }
}
