use crate::shared;

use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_server::storage::sqlite::SqliteStorage;
use serde_json::Value;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, mpsc};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const TEST_TOKEN: &str = "concurrent-reads-disposable-token";

fn run_cadet(home: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = shared::cadet(home);
    cmd.args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn must_cadet(home: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    let out = run_cadet(home, args, extra_env);
    assert!(
        out.status.success(),
        "cadet {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct LiveServer {
    base_url: String,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LiveServer {
    fn start() -> Self {
        let storage = Arc::new(SqliteStorage::open_in_memory(2_592_000).unwrap());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let state = AppState::new(storage, TEST_TOKEN.to_string(), 2 * 1024 * 1024);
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

#[test]
fn concurrent_markdown_reads_avoid_wait_notices_and_see_direct_edits_and_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = tmp.path().join("md");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj).unwrap();

    must_cadet(
        &home,
        &[
            "project",
            "add",
            "md",
            "--path",
            proj.to_str().unwrap(),
            "--prefix",
            "MD",
        ],
        &[],
    );
    for i in 1..=8 {
        must_cadet(
            &home,
            &[
                "add",
                "--project",
                "md",
                &format!("Task {i}"),
                "--tag",
                "go",
            ],
            &[],
        );
    }
    must_cadet(
        &home,
        &["depends", "add", "--project", "md", "MD-3", "MD-1"],
        &[],
    );
    must_cadet(&home, &["ls", "--project", "md"], &[]);

    let outputs: Vec<_> = std::thread::scope(|scope| {
        (1..=6)
            .map(|i| {
                let h = home.clone();
                scope.spawn(move || {
                    run_cadet(&h, &["show", "--project", "md", &format!("MD-{i}")], &[])
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    for (idx, out) in outputs.iter().enumerate() {
        assert!(out.status.success(), "show MD-{} failed", idx + 1);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("waiting up to"),
            "unexpected lock wait on concurrent clean show: {stderr}"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(&format!("Task {}", idx + 1)), "{stdout}");
    }

    let task2_file = std::fs::read_dir(&proj)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.extension().is_some_and(|e| e == "md")
                && std::fs::read_to_string(p)
                    .unwrap_or_default()
                    .contains("key: MD-2")
        })
        .unwrap();
    let raw = std::fs::read_to_string(&task2_file).unwrap();
    std::fs::write(
        &task2_file,
        raw.replace("Task 2", "Directly Edited Task 2")
            .replace("key: MD-2", "key: MD-42"),
    )
    .unwrap();

    let edit_reads: Vec<_> = std::thread::scope(|scope| {
        (0..4)
            .map(|i| {
                let h = home.clone();
                scope.spawn(move || {
                    if i % 2 == 0 {
                        run_cadet(&h, &["show", "--project", "md", "MD-42"], &[])
                    } else {
                        run_cadet(&h, &["ls", "--project", "md", "--eligible"], &[])
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    for out in &edit_reads {
        assert!(
            out.status.success(),
            "read after direct edit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Directly Edited Task 2"), "{stdout}");
    }
    let stale = run_cadet(&home, &["show", "--project", "md", "MD-2"], &[]);
    assert!(!stale.status.success(), "old key MD-2 must not be served");

    std::fs::remove_file(home.join("index.db")).unwrap();
    let recovery_reads: Vec<_> = std::thread::scope(|scope| {
        (0..4)
            .map(|i| {
                let h = home.clone();
                scope.spawn(move || {
                    if i % 2 == 0 {
                        run_cadet(&h, &["show", "--project", "md", "MD-1"], &[])
                    } else {
                        run_cadet(&h, &["ls", "--project", "md"], &[])
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    for out in &recovery_reads {
        assert!(
            out.status.success(),
            "recovery read failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Task 1"), "{stdout}");
    }
}

#[test]
fn concurrent_markdown_mixed_writes_and_reads_preserve_committed_state() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = tmp.path().join("md");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj).unwrap();

    must_cadet(
        &home,
        &[
            "project",
            "add",
            "md",
            "--path",
            proj.to_str().unwrap(),
            "--prefix",
            "MD",
        ],
        &[],
    );
    for i in 1..=6 {
        must_cadet(
            &home,
            &[
                "add",
                "--project",
                "md",
                &format!("Seed {i}"),
                "--tag",
                "go",
            ],
            &[],
        );
    }

    let results: Vec<_> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for i in 0..4 {
            let h = home.clone();
            handles.push(scope.spawn(move || match i {
                0 => run_cadet(&h, &["show", "--project", "md", "MD-1"], &[]),
                1 => run_cadet(&h, &["ls", "--project", "md", "--tag", "go"], &[]),
                2 => run_cadet(&h, &["tree", "--project", "md"], &[]),
                _ => run_cadet(&h, &["ls", "--project", "md", "--eligible"], &[]),
            }));
        }
        for w in 0..2 {
            let h = home.clone();
            handles.push(scope.spawn(move || {
                if w == 0 {
                    run_cadet(
                        &h,
                        &["set", "--project", "md", "MD-2", "tags=go,updated"],
                        &[],
                    )
                } else {
                    run_cadet(&h, &["add", "--project", "md", "Added concurrently"], &[])
                }
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for out in &results {
        assert!(
            out.status.success(),
            "mixed concurrent command failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let listed = must_cadet(&home, &["ls", "--project", "md"], &[]);
    assert!(listed.contains("Added concurrently"), "{listed}");
    let shown = must_cadet(&home, &["show", "--project", "md", "MD-2"], &[]);
    assert!(shown.contains("updated"), "{shown}");
}

#[cfg(unix)]
#[test]
fn partial_scan_unreadable_file_still_warns_and_refuses_eligible_under_concurrent_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = tmp.path().join("md");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj).unwrap();

    must_cadet(
        &home,
        &[
            "project",
            "add",
            "md",
            "--path",
            proj.to_str().unwrap(),
            "--prefix",
            "MD",
        ],
        &[],
    );
    must_cadet(&home, &["add", "--project", "md", "Readable task"], &[]);
    must_cadet(&home, &["ls", "--project", "md"], &[]);

    let blocked = proj.join("blocked.md");
    std::fs::write(&blocked, "---\ntitle: Blocked\nstate: todo\n---\n").unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();

    let ls_out = run_cadet(&home, &["ls", "--project", "md"], &[]);
    let elig_out = run_cadet(&home, &["ls", "--project", "md", "--eligible"], &[]);

    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert!(ls_out.status.success());
    let ls_stderr = String::from_utf8_lossy(&ls_out.stderr);
    assert!(ls_stderr.contains("blocked.md"), "{ls_stderr}");
    assert!(!elig_out.status.success());
    let elig_stderr = String::from_utf8_lossy(&elig_out.stderr);
    assert!(elig_stderr.contains("incomplete"), "{elig_stderr}");
}

#[test]
fn cached_remote_reads_stay_fresh_and_preserve_busy_and_offline_fallbacks() {
    let mut server = LiveServer::start();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let env = [("CADET_TEST_REMOTE_TOKEN", TEST_TOKEN)];

    must_cadet(
        &home,
        &[
            "project",
            "add",
            "rem",
            "--backend",
            "remote",
            "--url",
            &server.base_url,
            "--token-env",
            "CADET_TEST_REMOTE_TOKEN",
            "--prefix",
            "REM",
        ],
        &env,
    );
    must_cadet(
        &home,
        &["add", "--project", "rem", "Remote task 1", "--tag", "go"],
        &env,
    );
    must_cadet(&home, &["add", "--project", "rem", "Remote task 2"], &env);
    must_cadet(&home, &["ls", "--project", "rem"], &env);

    let online_reads: Vec<_> = std::thread::scope(|scope| {
        (0..6)
            .map(|i| {
                let h = home.clone();
                scope.spawn(move || {
                    if i % 2 == 0 {
                        run_cadet(&h, &["show", "--project", "rem", "REM-1", "--json"], &env)
                    } else {
                        run_cadet(&h, &["ls", "--project", "rem", "--json"], &env)
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    for out in &online_reads {
        assert!(
            out.status.success(),
            "remote read failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let val: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_ne!(val.get("cached"), Some(&Value::Bool(true)), "{val}");
    }

    let held = cadet_registry::lock_project(&home, "rem", |_| {}).unwrap();
    let busy_show = run_cadet(
        &home,
        &["show", "--project", "rem", "REM-1", "--json"],
        &env,
    );
    assert!(
        busy_show.status.success(),
        "busy remote show should serve cache: {}",
        String::from_utf8_lossy(&busy_show.stderr)
    );
    let busy_val: Value = serde_json::from_slice(&busy_show.stdout).unwrap();
    assert_eq!(busy_val["cached"], Value::Bool(true));
    assert!(busy_val["as_of"].is_string());
    drop(held);

    server.stop();
    let offline_ls = run_cadet(&home, &["ls", "--project", "rem", "--json"], &env);
    assert!(offline_ls.status.success());
    let offline_val: Value = serde_json::from_slice(&offline_ls.stdout).unwrap();
    assert_eq!(offline_val["cached"], Value::Bool(true));
    let offline_elig = run_cadet(&home, &["ls", "--project", "rem", "--eligible"], &env);
    assert!(
        !offline_elig.status.success(),
        "offline remote --eligible must fail rather than serve stale cache"
    );
}

#[cfg(unix)]
#[test]
fn concurrent_markdown_reads_respect_filter_exclude_and_unexclude_including_alias() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = tmp.path().join("md");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(proj.join("visible")).unwrap();
    std::fs::create_dir_all(proj.join("hidden")).unwrap();

    must_cadet(
        &home,
        &[
            "project",
            "add",
            "md",
            "--path",
            proj.to_str().unwrap(),
            "--prefix",
            "MD",
        ],
        &[],
    );
    must_cadet(&home, &["add", "--project", "md", "Keep task"], &[]);
    let theirs_path = proj.join("hidden/theirs.md");
    std::fs::write(
        &theirs_path,
        format!(
            "---\nuid: {}\nkey: MD-2\ntitle: \"Theirs task\"\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n",
            cadet_core::TaskUid::generate().as_str()
        ),
    )
    .unwrap();
    std::os::unix::fs::symlink(&theirs_path, proj.join("visible/alias.md")).unwrap();

    let warm = must_cadet(&home, &["ls", "--project", "md"], &[]);
    assert!(
        warm.contains("Keep task") && warm.contains("Theirs task"),
        "{warm}"
    );

    let cfg_path = proj.join("project.toml");
    let base_cfg = std::fs::read_to_string(&cfg_path).unwrap();
    std::fs::write(
        &cfg_path,
        format!("{base_cfg}\n[tasks]\nexclude = [\"hidden/**\"]\n"),
    )
    .unwrap();

    let excluded_reads: Vec<_> = std::thread::scope(|scope| {
        (0..4)
            .map(|i| {
                let h = home.clone();
                scope.spawn(move || {
                    if i % 2 == 0 {
                        run_cadet(&h, &["show", "--project", "md", "MD-2"], &[])
                    } else {
                        run_cadet(&h, &["ls", "--project", "md"], &[])
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    for (i, out) in excluded_reads.iter().enumerate() {
        if i % 2 == 0 {
            assert!(
                !out.status.success(),
                "excluded task MD-2 must not be served via warm index or alias"
            );
        } else {
            assert!(
                out.status.success(),
                "ls after exclude failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("Keep task"), "{stdout}");
            assert!(!stdout.contains("Theirs task"), "{stdout}");
        }
    }

    std::fs::write(&cfg_path, base_cfg).unwrap();
    let unexcluded_reads: Vec<_> = std::thread::scope(|scope| {
        (0..4)
            .map(|i| {
                let h = home.clone();
                scope.spawn(move || {
                    if i % 2 == 0 {
                        run_cadet(&h, &["show", "--project", "md", "MD-2"], &[])
                    } else {
                        run_cadet(&h, &["ls", "--project", "md"], &[])
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    for out in &unexcluded_reads {
        assert!(
            out.status.success(),
            "read after unexclude failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Theirs task"), "{stdout}");
    }
}

#[test]
fn concurrent_markdown_reads_surface_malformed_high_water_and_backfill_deleted_highest_key() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = tmp.path().join("md");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj).unwrap();

    must_cadet(
        &home,
        &[
            "project",
            "add",
            "md",
            "--path",
            proj.to_str().unwrap(),
            "--prefix",
            "MD",
        ],
        &[],
    );
    must_cadet(&home, &["add", "--project", "md", "First"], &[]);
    must_cadet(&home, &["add", "--project", "md", "Second"], &[]);
    must_cadet(&home, &["add", "--project", "md", "Third"], &[]);
    must_cadet(&home, &["rm", "--project", "md", "MD-3"], &[]);

    let hw_path = proj.join("high-water.toml");
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 3\n"
    );
    std::fs::remove_file(&hw_path).unwrap();

    let backfill_reads: Vec<_> = std::thread::scope(|scope| {
        (0..4)
            .map(|i| {
                let h = home.clone();
                scope.spawn(move || {
                    if i % 2 == 0 {
                        run_cadet(&h, &["show", "--project", "md", "MD-1"], &[])
                    } else {
                        run_cadet(&h, &["ls", "--project", "md"], &[])
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    for out in &backfill_reads {
        assert!(
            out.status.success(),
            "backfill read failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 3\n"
    );

    let added = must_cadet(&home, &["add", "--project", "md", "Fourth"], &[]);
    assert!(added.contains("MD-4"), "{added}");

    std::fs::write(&hw_path, "high_water = nope\n").unwrap();
    let bad_reads: Vec<_> = std::thread::scope(|scope| {
        (0..4)
            .map(|i| {
                let h = home.clone();
                scope.spawn(move || {
                    if i % 2 == 0 {
                        run_cadet(&h, &["show", "--project", "md", "MD-1"], &[])
                    } else {
                        run_cadet(&h, &["ls", "--project", "md"], &[])
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    for out in &bad_reads {
        assert!(
            !out.status.success(),
            "malformed high-water.toml must fail instead of serving shared cache"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("high-water.toml"), "{stderr}");
    }
}

struct ConfiguredServer {
    addr: std::net::SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ConfiguredServer {
    fn start(home: std::path::PathBuf, bind_addr: &str) -> Self {
        let std_listener = (0..50)
            .find_map(|_| match std::net::TcpListener::bind(bind_addr) {
                Ok(listener) => Some(Ok(listener)),
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    None
                }
                Err(err) => Some(Err(err)),
            })
            .unwrap_or_else(|| std::net::TcpListener::bind(bind_addr))
            .unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let addr = std_listener.local_addr().unwrap();
        let storage = Arc::new(ConfiguredStorage::open(home, None).unwrap());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let state = AppState::new(storage, TEST_TOKEN.to_string(), 2 * 1024 * 1024);
                let router = build_router(state);
                let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
                ready_tx.send(()).unwrap();
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
        });
        ready_rx.recv().unwrap();
        Self {
            addr,
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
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

impl Drop for ConfiguredServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[test]
fn shared_markdown_reads_verify_server_prerequisites_across_completion_offline_and_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let server_home = tmp.path().join("server");
    let server_work = tmp.path().join("server-work");
    let client_home = tmp.path().join("client");
    let client_own = tmp.path().join("client-own");
    std::fs::create_dir_all(&server_home).unwrap();
    std::fs::create_dir_all(&server_work).unwrap();
    std::fs::create_dir_all(&client_home).unwrap();
    std::fs::create_dir_all(&client_own).unwrap();

    must_cadet(
        &server_home,
        &[
            "project",
            "add",
            "work",
            "--path",
            server_work.to_str().unwrap(),
            "--prefix",
            "WOR",
        ],
        &[],
    );
    must_cadet(
        &server_home,
        &["add", "--project", "work", "Server prerequisite"],
        &[],
    );

    let mut server = ConfiguredServer::start(server_home.clone(), "127.0.0.1:0");
    let addr = server.addr.to_string();

    must_cadet(
        &client_home,
        &[
            "project",
            "add",
            "own",
            "--path",
            client_own.to_str().unwrap(),
            "--prefix",
            "OWN",
        ],
        &[],
    );
    assert_cmd::Command::from_std(shared::cadet(&client_home))
        .args([
            "source",
            "add",
            "studio",
            "--url",
            &server.url(),
            "--token-stdin",
        ])
        .write_stdin(TEST_TOKEN)
        .assert()
        .success();

    must_cadet(
        &client_home,
        &["add", "--project", "own", "Independent local task"],
        &[],
    );
    must_cadet(
        &client_home,
        &["add", "--project", "own", "Depends on studio"],
        &[],
    );
    must_cadet(
        &client_home,
        &[
            "depends",
            "add",
            "--project",
            "own",
            "OWN-2",
            "studio/work/WOR-1",
        ],
        &[],
    );
    must_cadet(&client_home, &["ls", "--project", "own"], &[]);

    let shared_json = |args: &[&str]| -> Value {
        let out = run_cadet(&client_home, args, &[]);
        assert!(
            out.status.success(),
            "cadet {args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("waiting up to"),
            "shared read fell back to exclusive lock under held LOCK_SH: {stderr}"
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let held_shared = cadet_registry::lock_project_shared(&client_home, "own", |_| {}).unwrap();

    let elig_unfinished = shared_json(&["ls", "--project", "own", "--eligible", "--json"]);
    let unfinished_keys: Vec<&str> = elig_unfinished["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert_eq!(unfinished_keys, vec!["OWN-1"]);

    let show_unfinished = shared_json(&["show", "--project", "own", "OWN-2", "--json"]);
    let own2_uid = show_unfinished["task"]["uid"].as_str().unwrap().to_string();
    assert_eq!(
        show_unfinished["task"]["waits"][0]["project"],
        "studio/work"
    );
    assert_eq!(show_unfinished["task"]["waits"][0]["reason"], "unfinished");

    let tree_unfinished = shared_json(&["tree", "--project", "own", "--json"]);
    assert_eq!(tree_unfinished["roots"].as_array().unwrap().len(), 2);

    must_cadet(
        &server_home,
        &["mv", "--project", "work", "WOR-1", "done"],
        &[],
    );
    must_cadet(&client_home, &["ls", "--project", "studio/work"], &[]);

    let elig_done = shared_json(&["ls", "--project", "own", "--eligible", "--json"]);
    let done_keys: Vec<&str> = elig_done["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert_eq!(done_keys, vec!["OWN-1", "OWN-2"]);

    let show_done = shared_json(&["show", "--project", "own", "OWN-2", "--json"]);
    assert!(show_done["task"]["waits"].as_array().unwrap().is_empty());
    assert_eq!(show_done["task"]["depends_on"][0]["project"], "studio/work");
    assert_eq!(show_done["task"]["depends_on"][0]["state"], "done");

    let tree_done = shared_json(&["tree", "--project", "own", "--json"]);
    assert_eq!(tree_done["roots"].as_array().unwrap().len(), 2);

    server.stop();

    let elig_offline = shared_json(&["ls", "--project", "own", "--eligible", "--json"]);
    let offline_keys: Vec<&str> = elig_offline["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert_eq!(offline_keys, vec!["OWN-1"]);

    let show_offline = shared_json(&["show", "--project", "own", "OWN-2", "--json"]);
    assert_eq!(
        show_offline["task"]["waits"][0]["reason"],
        "unreadable_project"
    );

    let tree_offline = shared_json(&["tree", "--project", "own", "--json"]);
    assert_eq!(tree_offline["roots"].as_array().unwrap().len(), 2);

    let _recovered_server = ConfiguredServer::start(server_home, &addr);

    let elig_recovered = shared_json(&["ls", "--project", "own", "--eligible", "--json"]);
    let recovered_keys: Vec<&str> = elig_recovered["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert_eq!(recovered_keys, vec!["OWN-1", "OWN-2"]);

    let show_recovered = shared_json(&["show", "--project", "own", "OWN-2", "--json"]);
    assert!(
        show_recovered["task"]["waits"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let tree_recovered = shared_json(&["tree", "--project", "own", "--json"]);
    assert_eq!(tree_recovered["roots"].as_array().unwrap().len(), 2);

    drop(held_shared);

    let reg = cadet_registry::Registry::load_from(client_home).unwrap();
    let own_project = reg.find("own").unwrap().clone();
    let cached = cadet_sources::open_cached(&reg, &own_project)
        .unwrap()
        .expect("warm local project should open from cache");
    let cached_list = cached.cached_list().unwrap();
    let own2_elig = &cached_list.eligibility[&own2_uid];
    assert!(!own2_elig.is_eligible);
    assert_eq!(own2_elig.waits[0].reason, Some("not_loaded_yet"));
    let cached_detail = cached
        .cached_detail(&cadet_core::TaskUid::parse(&own2_uid).unwrap())
        .unwrap();
    assert_eq!(cached_detail.dependencies[0].reason, Some("not_loaded_yet"));
}
