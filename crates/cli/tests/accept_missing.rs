#[cfg(unix)]
mod unix_tests {
    use assert_cmd::Command;
    use cadet_server::http::{AppState, build_router};
    use cadet_server::storage::Storage;
    use cadet_server::storage::configured::ConfiguredStorage;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::{Arc, mpsc};
    use tokio::sync::oneshot;

    const TOKEN: &str = "accept-missing-test-token";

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
        let mut cmd = Command::cargo_bin("cadet").unwrap();
        cmd.env("CADET_HOME", home)
            .env("HOME", home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("CADET_REMOTE_TOKEN", TOKEN)
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("all_proxy")
            .env_remove("CADET_PROJECT");
        cmd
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
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\n",
        )
        .unwrap();
        assert!(
            run(
                home,
                &[
                    "project",
                    "add",
                    "p",
                    "--path",
                    folder.to_str().unwrap(),
                    "--force",
                ],
            )
            .status
            .success()
        );
        for i in 1..=10 {
            assert!(run(home, &["add", &format!("Task {i}")]).status.success());
        }
        assert!(run(home, &["ls"]).status.success());
    }

    #[test]
    fn accept_missing_lists_all_and_requires_matching_count_without_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let folder = tmp.path().join("vault");
        init_local_project(&home, &folder);

        for i in 1..=6 {
            std::fs::remove_file(folder.join(format!("task-{i}.md"))).unwrap();
        }

        let ls = run(&home, &["ls"]);
        assert!(ls.status.success());
        let ls_err = String::from_utf8_lossy(&ls.stderr);
        assert!(
            ls_err.contains("6 of 10 task files are missing")
                && ls_err.contains("P-1 (task-1.md)")
                && ls_err.contains("cadet doctor accept-missing"),
            "{ls_err}"
        );

        // Also verify notes_without_uid is reported when a uid-less note is present.
        let loose = folder.join("loose.md");
        std::fs::write(&loose, "---\ntitle: Loose\nstate: todo\n---\n").unwrap();
        let no_count = run(&home, &["doctor", "accept-missing"]);
        std::fs::remove_file(&loose).unwrap();
        assert!(!no_count.status.success());
        let list_out = String::from_utf8_lossy(&no_count.stdout);
        let list_err = String::from_utf8_lossy(&no_count.stderr);
        for i in 1..=6 {
            assert!(
                list_out.contains(&format!("P-{i}"))
                    && list_out.contains(&format!("Task {i}"))
                    && list_out.contains(&format!("task-{i}.md")),
                "missing P-{i} in stdout: {list_out:?}; stderr: {list_err:?}"
            );
        }
        assert!(
            list_out
                .contains("1 note(s) in the folder have no uid; they may be some of these tasks"),
            "{list_out}"
        );
        assert!(list_out.contains("cadet undo cannot take back this removal"));

        let wrong_count = run(&home, &["doctor", "accept-missing", "--count", "5"]);
        assert!(!wrong_count.status.success());
        assert!(
            String::from_utf8_lossy(&wrong_count.stderr)
                .contains("--count 5 does not match the 6 missing task file(s)")
        );

        // Unreadable file must refuse accept-missing.
        let t7 = folder.join("task-7.md");
        std::fs::set_permissions(&t7, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = run(&home, &["doctor", "accept-missing", "--count", "6"]);
        std::fs::set_permissions(&t7, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!unreadable.status.success());
        assert!(String::from_utf8_lossy(&unreadable.stderr).contains("task-7.md"));

        let accepted = run(
            &home,
            &["doctor", "accept-missing", "--count", "6", "--json"],
        );
        assert!(
            accepted.status.success(),
            "{}",
            String::from_utf8_lossy(&accepted.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&accepted.stdout).unwrap();
        assert_eq!(v["count"], 6);
        assert_eq!(v["undoable"], false);
        assert_eq!(v["accepted"].as_array().unwrap().len(), 6);

        let next = run(&home, &["add", "Eleventh"]);
        assert!(next.status.success());
        assert!(String::from_utf8_lossy(&next.stdout).contains("P-11"));

        // Missing project folder must refuse.
        std::fs::remove_dir_all(&folder).unwrap();
        let missing_dir = run(&home, &["doctor", "accept-missing"]);
        assert!(!missing_dir.status.success());
        assert!(String::from_utf8_lossy(&missing_dir.stderr).contains("is missing"));
    }

    #[test]
    fn remote_mass_missing_shows_remedy_and_accept_missing_on_server_frees_client() {
        let tmp = tempfile::tempdir().unwrap();
        let server_home = tmp.path().join("server-home");
        let client_home = tmp.path().join("client-home");
        let folder = tmp.path().join("vault");
        init_local_project(&server_home, &folder);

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
        assert!(run(&client_home, &["ls"]).status.success());

        // Remote accept-missing must refuse and tell user to run on server machine.
        let remote_accept = run(&client_home, &["doctor", "accept-missing"]);
        assert!(!remote_accept.status.success());
        assert!(
            String::from_utf8_lossy(&remote_accept.stderr)
                .contains("on the machine that holds the files")
        );

        for i in 1..=6 {
            std::fs::remove_file(folder.join(format!("task-{i}.md"))).unwrap();
        }

        let client_ls = run(&client_home, &["ls"]);
        assert!(client_ls.status.success());
        let ls_err = String::from_utf8_lossy(&client_ls.stderr);
        assert!(
            ls_err.contains("6 of 10 task files are missing")
                && ls_err.contains("on the machine that holds the files"),
            "{ls_err}"
        );

        let client_add = run(&client_home, &["add", "Blocked"]);
        assert!(!client_add.status.success());
        let add_err = String::from_utf8_lossy(&client_add.stderr);
        assert!(
            add_err.contains("6 of 10 task files are missing")
                && add_err.contains("on the machine that holds the files"),
            "{add_err}"
        );

        let server_accept = run(&server_home, &["doctor", "accept-missing", "--count", "6"]);
        assert!(
            server_accept.status.success(),
            "{}",
            String::from_utf8_lossy(&server_accept.stderr)
        );

        // Client works again immediately without restarting the server.
        let client_ls_after = run(&client_home, &["ls"]);
        assert!(client_ls_after.status.success());
        assert!(!String::from_utf8_lossy(&client_ls_after.stderr).contains("missing"));
        let client_add_after = run(&client_home, &["add", "After"]);
        assert!(client_add_after.status.success());
        assert!(String::from_utf8_lossy(&client_add_after.stdout).contains("P-11"));
    }

    #[test]
    fn remote_and_source_distinguish_server_holds_from_unreachable() {
        let tmp = tempfile::tempdir().unwrap();
        let server_home = tmp.path().join("server-home");
        let client_home = tmp.path().join("client-home");
        let source_home = tmp.path().join("source-home");
        let folder = tmp.path().join("vault");
        init_local_project(&server_home, &folder);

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
        assert!(run(&client_home, &["ls"]).status.success());

        assert!(
            cadet(&source_home)
                .args([
                    "source",
                    "add",
                    "srv",
                    "--url",
                    &server.url,
                    "--token-stdin"
                ])
                .write_stdin(format!("{TOKEN}\n"))
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(
            run(&source_home, &["--project", "srv/p", "ls"])
                .status
                .success()
        );

        // 1. Many missing (6 of 10): neither project nor source says "unreachable".
        let mut saved = Vec::new();
        for i in 1..=6 {
            let p = folder.join(format!("task-{i}.md"));
            saved.push((p.clone(), std::fs::read_to_string(&p).unwrap()));
            std::fs::remove_file(&p).unwrap();
        }
        for (h, args) in [
            (&client_home, vec!["ls"]),
            (&source_home, vec!["--project", "srv/p", "ls"]),
        ] {
            let out = run(h, &args);
            assert!(out.status.success());
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains("6 of 10 task files are missing"), "{err}");
            assert!(!err.contains("unreachable"), "{err}");
        }

        // 2. All gone (10 of 10): neither says "unreachable".
        for i in 7..=10 {
            let p = folder.join(format!("task-{i}.md"));
            saved.push((p.clone(), std::fs::read_to_string(&p).unwrap()));
            std::fs::remove_file(&p).unwrap();
        }
        for (h, args) in [
            (&client_home, vec!["ls"]),
            (&source_home, vec!["--project", "srv/p", "ls"]),
        ] {
            let out = run(h, &args);
            assert!(out.status.success());
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains("none of the 10 task files is there"), "{err}");
            assert!(!err.contains("unreachable"), "{err}");
        }

        // 3. Only damaged (conflict markers on 6 of 10): neither says "unreachable".
        for (p, raw) in &saved[6..] {
            std::fs::write(p, raw).unwrap();
        }
        for (p, raw) in &saved[..6] {
            std::fs::write(p, format!("<<<<<<< HEAD\n{raw}")).unwrap();
        }
        for (h, args) in [
            (&client_home, vec!["ls"]),
            (&source_home, vec!["--project", "srv/p", "ls"]),
        ] {
            let out = run(h, &args);
            assert!(out.status.success());
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains("still there, but without a readable uid"),
                "{err}"
            );
            assert!(!err.contains("unreachable"), "{err}");
        }

        // 4. Held-back duplicate keys at u32::MAX: neither says "unreachable".
        for (p, raw) in &saved {
            std::fs::write(p, raw).unwrap();
        }
        let dup_a = folder.join("dup-a.md");
        let dup_b = folder.join("dup-b.md");
        std::fs::write(
            &dup_a,
            "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5FA1\nkey: P-4294967295\ntitle: Dup A\nstate: todo\n---\n",
        )
        .unwrap();
        std::fs::write(
            &dup_b,
            "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5FA2\nkey: P-4294967295\ntitle: Dup B\nstate: todo\n---\n",
        )
        .unwrap();
        for (h, args) in [
            (&client_home, vec!["ls"]),
            (&source_home, vec!["--project", "srv/p", "ls"]),
        ] {
            let out = run(h, &args);
            assert!(out.status.success());
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains("tasks with conflicting keys or identities are held back"),
                "{err}"
            );
            assert!(!err.contains("unreachable"), "{err}");
        }
        std::fs::remove_file(&dup_a).unwrap();
        std::fs::remove_file(&dup_b).unwrap();

        // 5. Server really down -> says "unreachable".
        drop(server);
        for (h, args) in [
            (&client_home, vec!["ls"]),
            (&source_home, vec!["--project", "srv/p", "ls"]),
        ] {
            let out = run(h, &args);
            assert!(out.status.success());
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains("unreachable"), "{err}");
        }
    }
}
