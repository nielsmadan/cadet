#![cfg(unix)]

use crate::shared::{self, last_change};

use cadet_backend_local_db::{LocalDbBackend, Place};
use cadet_registry::{BackendKind, Project, Registry};
use cadet_server::auth::{ActorKind, AuthRegistry, IdentitiesPolicy, IdentityRule};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::Storage;
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_server::storage::sqlite::SqliteStorage;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener as StdTcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const ALICE_LAPTOP_TOK: &str = "alice-laptop-secret-token";
const ALICE_DESKTOP_TOK: &str = "alice-desktop-secret-token";
const BOB_TOK: &str = "bob-secret-token";
const BOT_TOK: &str = "bot-secret-token";
const SHARED_TOK: &str = "shared-secret-token";

struct ConfiguredServer {
    _dir: tempfile::TempDir,
    server_home: PathBuf,
    work_dir: PathBuf,
    url: String,
    requests: Arc<AtomicUsize>,
    undo_requests: Arc<AtomicUsize>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ConfiguredServer {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let server_home = root.join("server-home");
        let work_dir = root.join("work");
        let localdb_dir = root.join("localdb");
        std::fs::create_dir_all(&server_home).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&localdb_dir).unwrap();

        std::fs::write(
            work_dir.join("project.toml"),
            "[project]\nid = \"work\"\nname = \"Work\"\nprefix = \"WRK\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        let localdb_path = localdb_dir.join("localdb.db");
        let localdb_cfg = localdb_dir.join("localdb.toml");
        std::fs::write(
            &localdb_cfg,
            "[project]\nid = \"localdb\"\nname = \"LocalDB\"\nprefix = \"LDB\"\n\n\
             [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        LocalDbBackend::initialize(&Place::new(localdb_path.clone(), localdb_cfg)).unwrap();

        let mut reg = Registry::load_from(server_home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "work".into(),
            path: Some(work_dir.clone()),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: Vec::new(),
        });
        reg.upsert_project(Project {
            id: "localdb".into(),
            path: Some(localdb_path),
            place: None,
            backend: BackendKind::LocalDb,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: Vec::new(),
        });
        reg.save().unwrap();

        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let requests = Arc::new(AtomicUsize::new(0));
        let undo_requests = Arc::new(AtomicUsize::new(0));
        let req_counter = Arc::clone(&requests);
        let undo_counter = Arc::clone(&undo_requests);
        let srv_home = server_home.clone();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let policy = IdentitiesPolicy {
                    retired: vec![],
                    identities: vec![
                        IdentityRule {
                            id: "alice".into(),
                            kind: ActorKind::Individual,
                            token_envs: vec!["TOK_A1".into(), "TOK_A2".into()],
                        },
                        IdentityRule {
                            id: "bob".into(),
                            kind: ActorKind::Individual,
                            token_envs: vec!["TOK_B".into()],
                        },
                        IdentityRule {
                            id: "sync-bot".into(),
                            kind: ActorKind::Automated,
                            token_envs: vec!["TOK_BOT".into()],
                        },
                    ],
                };
                let auth = AuthRegistry::from_policy(Some(SHARED_TOK), &policy, |k| match k {
                    "TOK_A1" => Some(ALICE_LAPTOP_TOK.into()),
                    "TOK_A2" => Some(ALICE_DESKTOP_TOK.into()),
                    "TOK_B" => Some(BOB_TOK.into()),
                    "TOK_BOT" => Some(BOT_TOK.into()),
                    _ => None,
                })
                .unwrap();
                let storage: Arc<dyn Storage> =
                    Arc::new(ConfiguredStorage::open(srv_home, None).unwrap());
                let router = build_router(AppState::with_auth(storage, auth, 2 << 20)).layer(
                    axum::middleware::from_fn(
                        move |req: axum::extract::Request, next: axum::middleware::Next| {
                            let req_counter = Arc::clone(&req_counter);
                            let undo_counter = Arc::clone(&undo_counter);
                            async move {
                                req_counter.fetch_add(1, Ordering::SeqCst);
                                let path = req.uri().path();
                                if path.ends_with("/undo/preview") || path.ends_with("/undo") {
                                    undo_counter.fetch_add(1, Ordering::SeqCst);
                                }
                                next.run(req).await
                            }
                        },
                    ),
                );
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
            _dir: dir,
            server_home,
            work_dir,
            url: format!("http://{addr}"),
            requests,
            undo_requests,
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
        }
    }

    fn work_head(&self) -> String {
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(self.server_home.join("repos/work.git"))
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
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

fn run(home: &Path, args: &[&str]) -> Output {
    shared::cadet(home).args(args).output().unwrap()
}

fn ok(home: &Path, args: &[&str]) -> String {
    let out = run(home, args);
    assert!(
        out.status.success(),
        "{args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn add_source(home: &Path, name: &str, url: &str, token: &str) {
    let mut child = shared::cadet(home)
        .args(["source", "add", name, "--url", url, "--token-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{token}\n").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "source add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_pty_undo(
    home: &Path,
    args: &[&str],
    on_prompt: impl FnOnce(&mut std::fs::File),
) -> (bool, String) {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

    let main = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&main).unwrap();
    unlockpt(&main).unwrap();
    let name = ptsname(&main, Vec::new()).unwrap();
    let terminal = std::fs::File::options()
        .read(true)
        .write(true)
        .open(name.to_str().unwrap())
        .unwrap();
    let mut child = shared::cadet(home)
        .args(args)
        .stdin(terminal.try_clone().unwrap())
        .stderr(terminal.try_clone().unwrap())
        .stdout(terminal.try_clone().unwrap())
        .spawn()
        .unwrap();
    drop(terminal);
    let mut main = std::fs::File::from(main);
    let mut reader = main.try_clone().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 512];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut transcript = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !String::from_utf8_lossy(&transcript).contains("take it back?") {
        let left = deadline.saturating_duration_since(Instant::now());
        let chunk = rx.recv_timeout(left).unwrap_or_else(|_| {
            panic!(
                "prompt did not appear: {}",
                String::from_utf8_lossy(&transcript)
            )
        });
        transcript.extend(chunk);
    }
    on_prompt(&mut main);
    let status = child.wait().unwrap();
    drop(main);
    while let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
        transcript.extend(chunk);
    }
    (
        status.success(),
        String::from_utf8_lossy(&transcript).into_owned(),
    )
}

#[test]
fn cli_remote_undo_covers_two_devices_pty_multi_task_rename_refusals_and_local_unchanged() {
    let mut server = ConfiguredServer::start();
    let clients = tempfile::tempdir().unwrap();
    let laptop = clients.path().join("alice-laptop");
    let desktop = clients.path().join("alice-desktop");
    let bob = clients.path().join("bob");
    let bot = clients.path().join("bot");
    let shared_home = clients.path().join("shared");

    add_source(&laptop, "team", &server.url, ALICE_LAPTOP_TOK);
    add_source(&desktop, "team", &server.url, ALICE_DESKTOP_TOK);
    add_source(&bob, "team", &server.url, BOB_TOK);
    add_source(&bot, "team", &server.url, BOT_TOK);
    add_source(&shared_home, "team", &server.url, SHARED_TOK);

    ok(&laptop, &["--project", "team/work", "add", "First task"]);
    ok(&laptop, &["--project", "team/work", "add", "Second task"]);
    ok(
        &laptop,
        &[
            "--project",
            "team/work",
            "set",
            "WRK-1",
            "title=Edited on laptop",
        ],
    );

    let force_refused = run(&desktop, &["--project", "team/work", "undo", "--force"]);
    assert!(!force_refused.status.success());
    assert!(
        String::from_utf8_lossy(&force_refused.stderr).contains("does not support --force"),
        "{}",
        String::from_utf8_lossy(&force_refused.stderr)
    );

    let bob_refused = run(&bob, &["--project", "team/work", "undo"]);
    assert!(!bob_refused.status.success());
    assert!(
        String::from_utf8_lossy(&bob_refused.stderr).contains("nothing to undo"),
        "{}",
        String::from_utf8_lossy(&bob_refused.stderr)
    );

    let bot_refused = run(&bot, &["--project", "team/work", "undo"]);
    assert!(!bot_refused.status.success());
    assert!(
        String::from_utf8_lossy(&bot_refused.stderr).contains("automated"),
        "{}",
        String::from_utf8_lossy(&bot_refused.stderr)
    );

    let shared_refused = run(&shared_home, &["--project", "team/work", "undo"]);
    assert!(!shared_refused.status.success());
    assert!(
        String::from_utf8_lossy(&shared_refused.stderr).contains("shared logins"),
        "{}",
        String::from_utf8_lossy(&shared_refused.stderr)
    );

    let localdb_refused = run(&desktop, &["--project", "team/localdb", "undo"]);
    assert!(!localdb_refused.status.success());
    assert!(
        String::from_utf8_lossy(&localdb_refused.stderr).contains("Markdown-backed"),
        "{}",
        String::from_utf8_lossy(&localdb_refused.stderr)
    );

    ok(
        &desktop,
        &["source", "rename", "team/work", "--prefix", "TRAIL"],
    );
    let preview = run(&desktop, &["--project", "team/work", "undo"]);
    let preview_err = String::from_utf8_lossy(&preview.stderr).into_owned();
    assert!(preview_err.contains("your last change is"), "{preview_err}");
    assert!(preview_err.contains("TRAIL-1"), "{preview_err}");
    assert!(
        preview_err.contains("afterwards: TRAIL-1 has title \"First task\" again."),
        "{preview_err}"
    );
    assert!(
        !preview_err.contains("TRAIL-1 \"First task\" has title"),
        "{preview_err}"
    );
    let op = last_change(&preview);
    assert!(
        ok(&desktop, &["--project", "team/work", "show", "TRAIL-1"]).contains("Edited on laptop")
    );

    let bad_op = run(
        &desktop,
        &["--project", "team/work", "undo", "--op", "0000000"],
    );
    assert!(!bad_op.status.success());
    assert!(
        String::from_utf8_lossy(&bad_op.stderr).contains("is not your last change"),
        "{}",
        String::from_utf8_lossy(&bad_op.stderr)
    );

    let undone = run(&desktop, &["--project", "team/work", "undo", "--op", &op]);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&undone.stdout), "reverted\n");
    let undone_err = String::from_utf8_lossy(&undone.stderr);
    assert!(undone_err.contains("TRAIL-1"), "{undone_err}");
    assert!(
        undone_err.contains("TRAIL-1 has title \"First task\" again."),
        "{undone_err}"
    );
    assert!(
        !undone_err.contains("TRAIL-1 \"First task\" has title"),
        "{undone_err}"
    );
    assert!(ok(&desktop, &["--project", "team/work", "show", "TRAIL-1"]).contains("First task"));

    ok(
        &laptop,
        &["--project", "team/work", "add", "Temporary created task"],
    );
    let remove_preview = run(&desktop, &["--project", "team/work", "undo"]);
    let remove_preview_err = String::from_utf8_lossy(&remove_preview.stderr).into_owned();
    assert!(
        remove_preview_err
            .contains("afterwards: TRAIL-3 \"Temporary created task\" is removed again."),
        "{remove_preview_err}"
    );
    let remove_op = last_change(&remove_preview);
    let removed = run(
        &desktop,
        &["--project", "team/work", "undo", "--op", &remove_op],
    );
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(
        String::from_utf8_lossy(&removed.stderr)
            .contains("TRAIL-3 \"Temporary created task\" is removed again."),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );

    ok(
        &laptop,
        &["--project", "team/work", "done", "WRK-1", "WRK-2"],
    );
    let (cancel_ok, cancel_out) =
        run_pty_undo(&desktop, &["--project", "team/work", "undo"], |tty| {
            tty.write_all(b"n\n").unwrap();
            tty.flush().unwrap();
        });
    assert!(!cancel_ok, "{cancel_out}");
    assert!(cancel_out.contains("nothing was changed"), "{cancel_out}");
    assert!(ok(&desktop, &["--project", "team/work", "show", "TRAIL-1"]).contains("done"));
    assert!(ok(&desktop, &["--project", "team/work", "show", "TRAIL-2"]).contains("done"));

    let (enter_ok, enter_out) =
        run_pty_undo(&desktop, &["--project", "team/work", "undo"], |tty| {
            tty.write_all(b"\n").unwrap();
            tty.flush().unwrap();
        });
    assert!(!enter_ok, "{enter_out}");
    assert!(enter_out.contains("nothing was changed"), "{enter_out}");

    let (confirm_ok, confirm_out) =
        run_pty_undo(&desktop, &["--project", "team/work", "undo"], |tty| {
            tty.write_all(b"y\n").unwrap();
            tty.flush().unwrap();
        });
    assert!(confirm_ok, "{confirm_out}");
    assert!(confirm_out.contains("reverted"), "{confirm_out}");
    assert!(
        confirm_out.contains("TRAIL-1") && confirm_out.contains("TRAIL-2"),
        "{confirm_out}"
    );
    assert!(ok(&desktop, &["--project", "team/work", "show", "TRAIL-1"]).contains("todo"));
    assert!(ok(&desktop, &["--project", "team/work", "show", "TRAIL-2"]).contains("todo"));

    ok(
        &laptop,
        &[
            "--project",
            "team/work",
            "set",
            "WRK-1",
            "title=Alice again",
        ],
    );
    let (race_ok, race_out) = run_pty_undo(&desktop, &["--project", "team/work", "undo"], |tty| {
        ok(
            &bob,
            &["--project", "team/work", "set", "WRK-1", "title=Bob won"],
        );
        tty.write_all(b"y\n").unwrap();
        tty.flush().unwrap();
    });
    assert!(!race_ok, "{race_out}");
    assert!(race_out.contains("changed since"), "{race_out}");
    assert!(ok(&desktop, &["--project", "team/work", "show", "TRAIL-1"]).contains("Bob won"));

    server.stop();
    let offline = run(&desktop, &["--project", "team/work", "undo"]);
    assert!(!offline.status.success());
    let offline_err = String::from_utf8_lossy(&offline.stderr);
    assert!(offline_err.contains("unreachable"), "{offline_err}");

    let local_home = clients.path().join("local-home");
    let local_tasks = clients.path().join("local-tasks");
    ok(
        &local_home,
        &[
            "project",
            "add",
            "local",
            "--path",
            local_tasks.to_str().unwrap(),
            "--prefix",
            "LOC",
        ],
    );
    ok(&local_home, &["add", "Local seed"]);
    ok(&local_home, &["set", "LOC-1", "title=Local edit"]);
    let local_preview = run(&local_home, &["undo"]);
    let local_op = last_change(&local_preview);
    assert_eq!(ok(&local_home, &["undo", "--op", &local_op]), "reverted\n");
    assert!(ok(&local_home, &["show", "LOC-1"]).contains("Local seed"));
}

#[test]
fn cli_remote_undo_refuses_standalone_sqlite_and_older_server_distinctly() {
    let (ready_tx, ready_rx) = mpsc::channel();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let srv_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::open_in_memory(60).unwrap());
            let router = build_router(AppState::new(storage, SHARED_TOK.into(), 2 << 20));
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
    let sql_url = format!("http://{}", ready_rx.recv().unwrap());
    let tmp = tempfile::tempdir().unwrap();
    let sql_home = tmp.path().join("sql-home");
    ok(
        &sql_home,
        &[
            "project",
            "add",
            "sqlproj",
            "--backend",
            "remote",
            "--url",
            &sql_url,
            "--token",
            SHARED_TOK,
        ],
    );
    let sql_undo = run(&sql_home, &["--project", "sqlproj", "undo"]);
    assert!(!sql_undo.status.success());
    assert!(
        String::from_utf8_lossy(&sql_undo.stderr).contains("Markdown-backed"),
        "{}",
        String::from_utf8_lossy(&sql_undo.stderr)
    );
    let _ = shutdown_tx.send(());
    srv_thread.join().unwrap();

    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let old_addr: SocketAddr = listener.local_addr().unwrap();
    let old_thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        let body = r#"{"code":"not_found","message":"route not found"}"#;
        let resp = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });
    let old_home = tmp.path().join("old-home");
    let mut reg = Registry::load_from(old_home.clone()).unwrap();
    reg.upsert_project(Project {
        id: "old".into(),
        path: None,
        place: None,
        backend: BackendKind::Remote,
        url: Some(format!("http://{old_addr}")),
        remote_project: Some("old".into()),
        token_env: Some("TEST_OLD_TOK".into()),
        source: None,
        dirs: Vec::new(),
    });
    reg.default = Some("old".into());
    reg.save().unwrap();
    let old_undo = Command::new(env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", &old_home)
        .env("TEST_OLD_TOK", SHARED_TOK)
        .args(["--project", "old", "undo"])
        .output()
        .unwrap();
    assert!(!old_undo.status.success());
    assert!(
        String::from_utf8_lossy(&old_undo.stderr).contains("update cadet-server"),
        "{}",
        String::from_utf8_lossy(&old_undo.stderr)
    );
    old_thread.join().unwrap();
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            }
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut content_len = 0usize;
    let mut forwarded = format!("{req_line}\r\n");
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_len = val.trim().parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("connection") {
                continue;
            }
        }
        forwarded.push_str(line);
        forwarded.push_str("\r\n");
    }
    forwarded.push_str("Connection: close\r\n\r\n");
    let mut raw = forwarded.into_bytes();
    raw.extend_from_slice(&buf[header_end..]);
    let target_len = raw.len() - (buf.len() - header_end) + content_len;
    while raw.len() < target_len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
    }
    Some((method, path, raw))
}

#[test]
fn cli_remote_undo_refuses_force_before_network_and_confirms_lost_reply() {
    let server = ConfiguredServer::start();
    let upstream_addr = server.url.strip_prefix("http://").unwrap().to_string();
    let total_requests = Arc::new(AtomicUsize::new(0));
    let exec_posts = Arc::new(AtomicUsize::new(0));
    let status_gets = Arc::new(AtomicUsize::new(0));
    let drop_exec_reply = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let proxy_url = format!("http://{}", listener.local_addr().unwrap());

    let p_total = Arc::clone(&total_requests);
    let p_exec = Arc::clone(&exec_posts);
    let p_status = Arc::clone(&status_gets);
    let p_drop = Arc::clone(&drop_exec_reply);
    let p_stop = Arc::clone(&stop);
    let proxy_thread = std::thread::spawn(move || {
        while !p_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    client.set_nonblocking(false).unwrap();
                    let Some((method, path, raw)) = read_http_request(&mut client) else {
                        continue;
                    };
                    p_total.fetch_add(1, Ordering::SeqCst);
                    let is_exec = method == "POST" && path == "/v1/projects/work/undo";
                    if is_exec {
                        p_exec.fetch_add(1, Ordering::SeqCst);
                    }
                    if method == "GET" && path.starts_with("/v1/projects/work/undo/status") {
                        p_status.fetch_add(1, Ordering::SeqCst);
                    }
                    let mut upstream = TcpStream::connect(&upstream_addr).unwrap();
                    upstream.write_all(&raw).unwrap();
                    let mut resp = Vec::new();
                    upstream.read_to_end(&mut resp).unwrap();
                    if is_exec && p_drop.load(Ordering::SeqCst) {
                        assert!(
                            resp.starts_with(b"HTTP/1.1 200"),
                            "expected real server to apply undo: {}",
                            String::from_utf8_lossy(&resp)
                        );
                        let _ = client.write_all(
                            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    } else {
                        let _ = client.write_all(&resp);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    struct ProxyGuard {
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for ProxyGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    let _proxy = ProxyGuard {
        stop: Arc::clone(&stop),
        thread: Some(proxy_thread),
    };

    let clients = tempfile::tempdir().unwrap();
    let home = clients.path().join("alice");
    add_source(&home, "team", &proxy_url, ALICE_LAPTOP_TOK);

    ok(&home, &["--project", "team/work", "add", "Before edit"]);
    ok(
        &home,
        &["--project", "team/work", "set", "WRK-1", "title=After edit"],
    );

    let before_force = total_requests.load(Ordering::SeqCst);
    let force_out = run(&home, &["--project", "team/work", "undo", "--force"]);
    assert!(!force_out.status.success());
    assert!(
        String::from_utf8_lossy(&force_out.stderr).contains("does not support --force"),
        "{}",
        String::from_utf8_lossy(&force_out.stderr)
    );
    assert_eq!(total_requests.load(Ordering::SeqCst), before_force);

    let preview = run(&home, &["--project", "team/work", "undo"]);
    let preview_stderr = String::from_utf8_lossy(&preview.stderr);
    assert!(
        preview_stderr.contains("afterwards: WRK-1 has title \"Before edit\" again."),
        "{preview_stderr}"
    );
    assert!(
        !preview_stderr.contains("WRK-1 \"Before edit\" has title"),
        "{preview_stderr}"
    );
    let op = last_change(&preview);

    drop_exec_reply.store(true, Ordering::SeqCst);
    let undone = run(&home, &["--project", "team/work", "undo", "--op", &op]);
    assert!(
        undone.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&undone.stdout),
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&undone.stdout), "reverted\n");
    let stderr = String::from_utf8_lossy(&undone.stderr);
    assert!(stderr.contains("took back"), "{stderr}");
    assert!(stderr.contains("(confirmed after lost reply)"), "{stderr}");
    assert!(
        stderr.contains("WRK-1 has title \"Before edit\" again."),
        "{stderr}"
    );
    assert_eq!(exec_posts.load(Ordering::SeqCst), 1);
    assert!(status_gets.load(Ordering::SeqCst) >= 1);
    assert!(ok(&home, &["--project", "team/work", "show", "WRK-1"]).contains("Before edit"));
}

#[test]
fn cli_remote_undo_respects_markdown_task_filters_at_preview_and_confirm() {
    let server = ConfiguredServer::start();
    let clients = tempfile::tempdir().unwrap();
    let home = clients.path().join("alice");
    add_source(&home, "team", &server.url, ALICE_LAPTOP_TOK);

    ok(&home, &["--project", "team/work", "add", "visible"]);
    ok(&home, &["--project", "team/work", "add", "hidden"]);
    ok(&home, &["--project", "team/work", "mv", "WRK-2", "doing"]);

    let preview_before = run(&home, &["--project", "team/work", "undo"]);
    assert!(!preview_before.status.success());
    let op = last_change(&preview_before);

    let cfg_path = server.work_dir.join("project.toml");
    let base_cfg = std::fs::read_to_string(&cfg_path).unwrap();
    let hidden_path = server.work_dir.join("hidden.md");
    let hidden_bytes = std::fs::read(&hidden_path).unwrap();
    let hidden_mtime = std::fs::metadata(&hidden_path).unwrap().modified().unwrap();

    for filter_line in ["exclude = [\"hidden.md\"]", "include = [\"visible.md\"]"] {
        std::fs::write(
            &cfg_path,
            base_cfg.replace("[tasks]\n", &format!("[tasks]\n{filter_line}\n")),
        )
        .unwrap();

        let p_out = run(&home, &["--project", "team/work", "undo"]);
        assert!(!p_out.status.success());
        let p_err = String::from_utf8_lossy(&p_out.stderr);
        assert!(
            p_err.contains("excluded by the project's task filters"),
            "{filter_line}: {p_err}"
        );
        assert!(!p_err.contains("hidden.md"), "{p_err}");

        let c_out = run(&home, &["--project", "team/work", "undo", "--op", &op]);
        assert!(!c_out.status.success());
        let c_err = String::from_utf8_lossy(&c_out.stderr);
        assert!(
            c_err.contains("excluded by the project's task filters"),
            "{filter_line}: {c_err}"
        );
        assert!(!c_err.contains("hidden.md"), "{c_err}");
        assert_eq!(std::fs::read(&hidden_path).unwrap(), hidden_bytes);
        assert_eq!(
            std::fs::metadata(&hidden_path).unwrap().modified().unwrap(),
            hidden_mtime
        );
    }

    std::fs::write(&cfg_path, &base_cfg).unwrap();
    let ok_out = ok(&home, &["--project", "team/work", "undo", "--op", &op]);
    assert_eq!(ok_out, "reverted\n");
    assert!(ok(&home, &["--project", "team/work", "show", "WRK-2"]).contains("state: todo"));
}

#[test]
fn cli_remote_undo_refuses_same_home_pending_outbox_changes_and_recovers() {
    use cadet_app::outbox::{
        Outbox, OutboxProject, PendingProjectChanges, ProblemResolution, TaskChange,
    };
    use cadet_core::{Priority, Task, TaskKey, TaskUid};
    use jiff::Timestamp;
    use std::collections::BTreeMap;

    let draft_task = |uid: TaskUid, title: &str| Task {
        uid,
        key: TaskKey::new("WRK", 0),
        title: title.into(),
        state: "todo".into(),
        created: Timestamp::UNIX_EPOCH,
        updated: Timestamp::UNIX_EPOCH,
        due: None,
        priority: Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: BTreeMap::new(),
        body: String::new(),
    };

    let server = ConfiguredServer::start();
    let clients = tempfile::tempdir().unwrap();
    let home = clients.path().join("alice");
    add_source(&home, "team", &server.url, ALICE_LAPTOP_TOK);

    ok(&home, &["--project", "team/work", "add", "Original title"]);
    ok(
        &home,
        &[
            "--project",
            "team/work",
            "set",
            "WRK-1",
            "title=Edited title",
        ],
    );

    let shown: serde_json::Value = serde_json::from_str(&ok(
        &home,
        &["--project", "team/work", "show", "WRK-1", "--json"],
    ))
    .unwrap();
    let wrk1_uid = TaskUid::parse(shown["task"]["uid"].as_str().unwrap()).unwrap();
    let task_path = server.work_dir.join("original-title.md");
    let task_bytes = std::fs::read(&task_path).unwrap();
    let task_mtime = std::fs::metadata(&task_path).unwrap().modified().unwrap();
    let head_before = server.work_head();

    assert!(!home.join("outbox").exists());
    let initial_preview = run(&home, &["--project", "team/work", "undo"]);
    assert!(!initial_preview.status.success());
    let op = last_change(&initial_preview);
    assert!(!home.join("outbox").exists());

    let alice_work =
        OutboxProject::for_identity("team", &server.url, Some("alice"), "work").unwrap();
    let alice_other =
        OutboxProject::for_identity("team", &server.url, Some("alice"), "other").unwrap();
    let bob_work = OutboxProject::for_identity("team", &server.url, Some("bob"), "work").unwrap();

    let queue = Outbox::open(&home).unwrap();
    queue
        .enqueue(
            &alice_other,
            TaskChange::create(draft_task(TaskUid::generate(), "Other project")),
        )
        .unwrap();
    queue
        .enqueue(
            &bob_work,
            TaskChange::create(draft_task(TaskUid::generate(), "Bob change")),
        )
        .unwrap();

    let independent_preview = run(&home, &["--project", "team/work", "undo"]);
    assert!(!independent_preview.status.success());
    assert_eq!(last_change(&independent_preview), op);

    let wait_id = queue
        .enqueue(
            &alice_work,
            TaskChange::create(draft_task(TaskUid::generate(), "Locally queued")),
        )
        .unwrap();

    let wait_preview = run(&home, &["--project", "team/work", "undo"]);
    assert!(!wait_preview.status.success());
    let wait_preview_err = String::from_utf8_lossy(&wait_preview.stderr);
    assert!(
        wait_preview_err.contains(cadet_sources::outbox::WAITING_UNDO_REFUSAL),
        "{wait_preview_err}"
    );
    assert!(
        !wait_preview_err.contains("your last change is"),
        "{wait_preview_err}"
    );

    let wait_op = run(&home, &["--project", "team/work", "undo", "--op", &op]);
    assert!(!wait_op.status.success());
    let wait_op_err = String::from_utf8_lossy(&wait_op.stderr);
    assert!(
        wait_op_err.contains(cadet_sources::outbox::WAITING_UNDO_REFUSAL),
        "{wait_op_err}"
    );
    assert_eq!(server.work_head(), head_before);
    assert_eq!(std::fs::read(&task_path).unwrap(), task_bytes);
    assert_eq!(
        std::fs::metadata(&task_path).unwrap().modified().unwrap(),
        task_mtime
    );

    queue.take_back(&wait_id).unwrap();

    let mut pty_wait_id = None;
    let (pty_ok, pty_transcript) =
        run_pty_undo(&home, &["--project", "team/work", "undo"], |tty| {
            let prompt_queue = Outbox::open(&home).unwrap();
            let id = prompt_queue
                .enqueue(
                    &alice_work,
                    TaskChange::create(draft_task(TaskUid::generate(), "Queued during prompt")),
                )
                .unwrap();
            pty_wait_id = Some(id);
            tty.write_all(b"y\n").unwrap();
        });
    assert!(!pty_ok, "{pty_transcript}");
    assert!(
        pty_transcript.contains(cadet_sources::outbox::WAITING_UNDO_REFUSAL),
        "{pty_transcript}"
    );
    assert!(!pty_transcript.contains("reverted"), "{pty_transcript}");
    assert_eq!(server.work_head(), head_before);
    assert_eq!(std::fs::read(&task_path).unwrap(), task_bytes);
    assert_eq!(
        std::fs::metadata(&task_path).unwrap().modified().unwrap(),
        task_mtime
    );

    queue.take_back(&pty_wait_id.unwrap()).unwrap();

    let dup_id = queue
        .enqueue(
            &alice_work,
            TaskChange::create(draft_task(wrk1_uid, "Duplicate UID conflict")),
        )
        .unwrap();
    cadet_sources::outbox::sync_project(&queue, &alice_work, Timestamp::now(), &|_| {}).unwrap();
    assert_eq!(
        queue.pending_for_project(&alice_work).unwrap(),
        PendingProjectChanges {
            waiting: false,
            problems: true,
        }
    );
    assert_eq!(server.work_head(), head_before);

    let prob_preview = run(&home, &["--project", "team/work", "undo"]);
    assert!(!prob_preview.status.success());
    let prob_preview_err = String::from_utf8_lossy(&prob_preview.stderr);
    assert!(
        prob_preview_err.contains(cadet_sources::outbox::PROBLEMS_UNDO_REFUSAL),
        "{prob_preview_err}"
    );
    assert!(
        !prob_preview_err.contains("your last change is"),
        "{prob_preview_err}"
    );

    let prob_op = run(&home, &["--project", "team/work", "undo", "--op", &op]);
    assert!(!prob_op.status.success());
    let prob_op_err = String::from_utf8_lossy(&prob_op.stderr);
    assert!(
        prob_op_err.contains(cadet_sources::outbox::PROBLEMS_UNDO_REFUSAL),
        "{prob_op_err}"
    );
    assert_eq!(server.work_head(), head_before);
    assert_eq!(std::fs::read(&task_path).unwrap(), task_bytes);
    assert_eq!(
        std::fs::metadata(&task_path).unwrap().modified().unwrap(),
        task_mtime
    );

    queue.resolve(&dup_id, ProblemResolution::Drop).unwrap();
    assert!(queue.pending_for_project(&alice_work).unwrap().is_empty());

    let recovered = ok(&home, &["--project", "team/work", "undo", "--op", &op]);
    assert_eq!(recovered, "reverted\n");
    assert_ne!(server.work_head(), head_before);
    assert!(ok(&home, &["--project", "team/work", "show", "WRK-1"]).contains("Original title"));
    assert_eq!(queue.waiting_changes().unwrap().len(), 2);
}

#[test]
fn cli_remote_undo_distinguishes_cached_lost_access_and_deleted_without_requests_and_keeps_state_only_and_local_intact()
 {
    use cadet_core::SourceCapabilities;
    use cadet_store_sqlite::{
        DiscoveredProjectRecord, DiscoveryRecord, SavedListingCompleteness, SavedProjectStatus,
        SqliteIndex,
    };

    let server = ConfiguredServer::start();
    ok(&server.server_home, &["--project", "work", "add", "Seed"]);

    let home_dir = tempfile::tempdir().unwrap();
    let home = home_dir.path().canonicalize().unwrap();
    let local_dir = home.join("own");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::write(
        local_dir.join("project.toml"),
        "[project]\nid = \"own\"\nname = \"Own\"\nprefix = \"OWN\"\n\n\
         [tasks]\nmatch = \"frontmatter\"\n\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let mut local_reg = Registry::load_from(home.clone()).unwrap();
    local_reg.upsert_project(Project {
        id: "own".into(),
        path: Some(local_dir),
        place: None,
        backend: BackendKind::Markdown,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    });
    local_reg.save().unwrap();
    ok(&home, &["--project", "own", "add", "Local seed"]);
    ok(&home, &["--project", "own", "add", "Local undoable"]);

    add_source(&home, "team", &server.url, ALICE_LAPTOP_TOK);
    ok(
        &home,
        &["--project", "team/work", "add", "Alice remote task"],
    );
    let preview = run(&home, &["--project", "team/work", "undo"]);
    assert!(!preview.status.success());
    let op = last_change(&preview);
    let head_before = server.work_head();

    let record_status = |status: SavedProjectStatus, caps: SourceCapabilities| {
        let index = SqliteIndex::open(&home.join("index.db")).unwrap();
        index
            .record_discovery(DiscoveryRecord {
                source: "team",
                provider: cadet_registry::CADET_SOURCE,
                url: &server.url,
                account_id: None,
                server_version: None,
                capabilities: SourceCapabilities::full(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: None,
                projects: &[DiscoveredProjectRecord {
                    id: "work".into(),
                    storage: Some("markdown".into()),
                    status,
                    provider_id: Some("work".into()),
                    display_name: None,
                    capabilities: caps,
                }],
                now_ms: 10_000,
            })
            .unwrap();
    };

    record_status(SavedProjectStatus::LostAccess, SourceCapabilities::full());
    let reqs_before = server.requests.load(Ordering::SeqCst);
    for args in [
        vec!["--project", "team/work", "undo"],
        vec!["--project", "team/work", "undo", "--op", op.as_str()],
    ] {
        let out = run(&home, &args);
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("lost access"), "{err}");
        assert!(!err.contains("deleted"), "{err}");
    }
    assert_eq!(server.requests.load(Ordering::SeqCst), reqs_before);

    let reg = Registry::load_from(home.clone()).unwrap();
    let remote_project = reg.source_project("team", "work").unwrap();
    let cached_app = cadet_sources::open_cached(&reg, &remote_project)
        .unwrap()
        .expect("cached project");
    assert!(
        cached_app
            .cached_list()
            .unwrap()
            .tasks
            .iter()
            .any(|t| t.title == "Alice remote task")
    );
    drop(cached_app);

    record_status(SavedProjectStatus::Deleted, SourceCapabilities::full());
    let reqs_before = server.requests.load(Ordering::SeqCst);
    for args in [
        vec!["--project", "team/work", "undo"],
        vec!["--project", "team/work", "undo", "--op", op.as_str()],
    ] {
        let out = run(&home, &args);
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("deleted"), "{err}");
        assert!(!err.contains("lost access"), "{err}");
    }
    assert_eq!(server.requests.load(Ordering::SeqCst), reqs_before);

    let cached_app = cadet_sources::open_cached(&reg, &remote_project)
        .unwrap()
        .expect("cached project");
    assert!(
        cached_app
            .cached_list()
            .unwrap()
            .tasks
            .iter()
            .any(|t| t.title == "Alice remote task")
    );
    drop(cached_app);

    let local_preview = run(&home, &["--project", "own", "undo"]);
    assert!(!local_preview.status.success());
    let local_op = last_change(&local_preview);
    assert_eq!(
        ok(&home, &["--project", "own", "undo", "--op", &local_op]),
        "reverted\n"
    );

    record_status(
        SavedProjectStatus::Listed,
        SourceCapabilities {
            change_state: true,
            ..SourceCapabilities::read_only()
        },
    );
    let undo_before = server.undo_requests.load(Ordering::SeqCst);
    let state_only_out = run(&home, &["--project", "team/work", "undo"]);
    assert!(!state_only_out.status.success());
    let state_only_err = String::from_utf8_lossy(&state_only_out.stderr);
    assert!(state_only_err.contains("remote undo"), "{state_only_err}");
    assert_eq!(server.undo_requests.load(Ordering::SeqCst), undo_before);
    assert_eq!(server.work_head(), head_before);

    ok(&home, &["source", "ls"]);
    assert_eq!(
        ok(&home, &["--project", "team/work", "undo", "--op", &op]),
        "reverted\n"
    );
    assert_ne!(server.work_head(), head_before);
}

#[test]
fn cli_remote_undo_refuses_todoist_with_zero_requests() {
    use cadet_sources::credentials;
    use cadet_sources::todoist::fake::FakeTodoist;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let fake = FakeTodoist::start("synthetic-todoist-undo-token", "u-undo");
    fake.first_snapshot();
    let adapters = fake.adapters();

    credentials::save_source_token_for_binding(
        home,
        "todo",
        "todoist",
        fake.url(),
        None,
        "synthetic-todoist-undo-token",
    )
    .unwrap();
    let added = cadet_cli::run_with_adapters(
        ["cadet", "source", "add", "todo", "--type", "todoist"],
        home.to_path_buf(),
        adapters.clone(),
    );
    assert!(added.ok, "{}", added.stderr);

    fake.take_asked();
    for args in [
        vec!["cadet", "--project", "todo/p-A", "undo"],
        vec!["cadet", "--project", "todo/p-A", "undo", "--op", "1234567"],
    ] {
        let ran = cadet_cli::run_with_adapters(args, home.to_path_buf(), adapters.clone());
        assert!(!ran.ok);
        assert!(ran.stderr.contains("remote undo"), "{}", ran.stderr);
    }
    assert_eq!(fake.take_asked(), Vec::<String>::new());
}
