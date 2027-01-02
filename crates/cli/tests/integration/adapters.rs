use assert_cmd::Command;
use cadet_backend_local_db::{LocalDbBackend, Place};
use cadet_core::{Capability, DependencyLink, TaskUid};
use cadet_registry::{BackendKind, Project, Registry};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_sources::AdapterRegistry;
use cadet_sources::credentials;
use cadet_sources::fixture_adapter::mock_server::{MockFixtureServer, MockResponse};
use cadet_sources::fixture_adapter::{
    FixtureProjectConfigDto, FixtureProjectItem, FixtureProjectsPage, FixtureTaskDto,
    FixtureTasksPage, FixtureWhoami,
};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use tokio::sync::oneshot;

const CADET_TOKEN: &str = "synthetic-cli-cadet-token";
const FIXTURE_TOKEN: &str = "synthetic-cli-fixture-token";

struct CadetTestServer {
    url: String,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl CadetTestServer {
    fn start(home: &Path) -> Self {
        Self::start_inner(home, None)
    }

    fn start_with_creation(home: &Path, projects_dir: &Path) -> Self {
        std::fs::create_dir_all(projects_dir).unwrap();
        Self::start_inner(
            home,
            Some(cadet_server::config::ProjectCreation {
                root: projects_dir.canonicalize().unwrap(),
            }),
        )
    }

    fn start_inner(
        home: &Path,
        project_creation: Option<cadet_server::config::ProjectCreation>,
    ) -> Self {
        let storage = ConfiguredStorage::open_with_options(
            home.to_path_buf(),
            cadet_registry::ProjectFilter::default(),
            project_creation,
        )
        .unwrap();
        let router = build_router(AppState::new(
            Arc::new(storage),
            CADET_TOKEN.into(),
            32 * 1024,
        ));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (stop, closed) = oneshot::channel();
        let worker = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    axum::serve(listener, router)
                        .with_graceful_shutdown(async {
                            let _ = closed.await;
                        })
                        .await
                        .unwrap();
                });
        });
        Self {
            url: format!("http://{addr}"),
            stop: Some(stop),
            worker: Some(worker),
        }
    }
}

impl Drop for CadetTestServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn create_local_db_project(home: &Path, id: &str, prefix: &str) {
    let dir = home.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let place = Place::new(dir.join(format!("{id}.db")), dir.join(format!("{id}.toml")));
    std::fs::write(
        &place.config,
        format!(
            "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\
             [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
        ),
    )
    .unwrap();
    LocalDbBackend::initialize(&place).unwrap();
    let mut reg = Registry::load_from(home.to_path_buf()).unwrap();
    reg.update(|reg| {
        reg.projects.push(Project {
            id: id.into(),
            path: Some(place.store.clone()),
            place: None,
            backend: BackendKind::LocalDb,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: Vec::new(),
        });
        Ok(())
    })
    .unwrap();
}

fn run_cli(home: &Path, args: &[&str], adapters: AdapterRegistry) -> cadet_cli::CliRunResult {
    let mut full = vec!["cadet"];
    full.extend_from_slice(args);
    cadet_cli::run_with_adapters(full, home.to_path_buf(), adapters)
}

#[cfg(not(feature = "fixture-adapter"))]
#[test]
fn normal_cli_binary_rejects_fixture_adapter() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", home.path())
        .args([
            "source",
            "add",
            "ext",
            "--type",
            "fixture",
            "--url",
            "http://127.0.0.1:9",
            "--account",
            "acct-1",
            "--token-stdin",
        ])
        .write_stdin("synthetic-token\n")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown type `fixture`"), "{stderr}");
}

#[test]
fn cli_runs_cadet_and_fixture_side_by_side_and_gates_writes_with_zero_requests() {
    let server_home = tempfile::tempdir().unwrap();
    create_local_db_project(server_home.path(), "work", "WRK");
    let cadet_srv = CadetTestServer::start(server_home.path());

    let fixture_srv = MockFixtureServer::start(move |_method, path, token| {
        if token != Some(FIXTURE_TOKEN) {
            return MockResponse::status(401, "bad token");
        }
        match path {
            "/whoami" => MockResponse::json(&FixtureWhoami {
                account_id: Some("acct-1".into()),
            }),
            p if p == "/projects" || p.starts_with("/projects?") => {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some("acct-1".into()),
                    projects: vec![FixtureProjectItem {
                        id: "alpha".into(),
                        provider_id: "p-alpha".into(),
                        name: Some("Alpha".into()),
                        status: "listed".into(),
                    }],
                    next_cursor: None,
                    checkpoint: Some("cp-1".into()),
                    partial: false,
                    partial_reason: None,
                })
            }
            "/projects/alpha/config" => MockResponse::json(&FixtureProjectConfigDto {
                account_id: Some("acct-1".into()),
                name: "Alpha".into(),
                prefix: "FIX".into(),
                states: vec!["todo".into(), "doing".into(), "done".into()],
                initial: "todo".into(),
                terminal: vec!["done".into()],
            }),
            p if p.starts_with("/projects/alpha/tasks") => MockResponse::json(&FixtureTasksPage {
                account_id: Some("acct-1".into()),
                mode: "snapshot".into(),
                tasks: vec![
                    FixtureTaskDto {
                        provider_id: "ext-1".into(),
                        id_scope: None,
                        title: "External parent".into(),
                        state: "todo".into(),
                        created: "2026-08-01T10:00:00Z".into(),
                        updated: "2026-08-02T10:00:00Z".into(),
                        due: None,
                        priority: "high".into(),
                        tags: vec!["sync".into()],
                        parent_id: None,
                        depends_on: Vec::new(),
                        body: "Parent details".into(),
                    },
                    FixtureTaskDto {
                        provider_id: "ext-2".into(),
                        id_scope: None,
                        title: "External child".into(),
                        state: "doing".into(),
                        created: "2026-08-01T10:00:00Z".into(),
                        updated: "2026-08-02T10:00:00Z".into(),
                        due: None,
                        priority: "normal".into(),
                        tags: Vec::new(),
                        parent_id: Some("ext-1".into()),
                        depends_on: vec!["ext-1".into()],
                        body: "Child details".into(),
                    },
                ],
                deleted_ids: Vec::new(),
                next_cursor: None,
                checkpoint: Some("t-1".into()),
                partial_reason: None,
            }),
            _ => MockResponse::status(404, "not found"),
        }
    });

    let home = tempfile::tempdir().unwrap();
    create_local_db_project(home.path(), "local", "LOC");
    credentials::save_source_token(home.path(), "studio", &cadet_srv.url, CADET_TOKEN).unwrap();
    credentials::save_source_token_for_binding(
        home.path(),
        "readonly",
        "fixture",
        &fixture_srv.url,
        Some("acct-1"),
        FIXTURE_TOKEN,
    )
    .unwrap();

    let adapters = AdapterRegistry::with_fixture();
    let add_cadet = run_cli(
        home.path(),
        &["source", "add", "studio", "--url", &cadet_srv.url],
        adapters.clone(),
    );
    assert!(add_cadet.ok, "{}", add_cadet.stderr);
    assert!(
        add_cadet.stdout.contains("  version "),
        "{}",
        add_cadet.stdout
    );
    assert!(
        add_cadet.stdout.contains("  studio/work  sqlite"),
        "{}",
        add_cadet.stdout
    );

    let add_fixture = run_cli(
        home.path(),
        &[
            "source",
            "add",
            "readonly",
            "--type",
            "fixture",
            "--url",
            &fixture_srv.url,
            "--account",
            "acct-1",
        ],
        adapters.clone(),
    );
    assert!(add_fixture.ok, "{}", add_fixture.stderr);
    assert!(
        add_fixture.stdout.contains("[read-only]"),
        "{}",
        add_fixture.stdout
    );
    assert!(
        !add_fixture.stdout.contains("version "),
        "fixture source must not invent a Cadet server version: {}",
        add_fixture.stdout
    );
    assert!(
        !add_fixture.stdout.contains("readonly/alpha  unknown"),
        "fixture project must not invent Cadet storage metadata: {}",
        add_fixture.stdout
    );

    let src_ls = run_cli(home.path(), &["source", "ls"], adapters.clone());
    assert!(src_ls.ok, "{}", src_ls.stderr);
    assert!(src_ls.stdout.contains("studio"), "{}", src_ls.stdout);
    assert!(
        src_ls.stdout.contains("  studio/work  sqlite"),
        "{}",
        src_ls.stdout
    );
    assert!(src_ls.stdout.contains("[read-only]"), "{}", src_ls.stdout);
    let readonly_header = src_ls
        .stdout
        .lines()
        .find(|line| line.starts_with("readonly"))
        .expect("readonly source header present");
    assert!(
        !readonly_header.contains("version "),
        "fixture source header must not invent Cadet version: {readonly_header}"
    );
    assert!(
        !src_ls.stdout.contains("readonly/alpha  unknown"),
        "fixture project line must not invent Cadet storage: {}",
        src_ls.stdout
    );

    let proj_ls = run_cli(home.path(), &["project", "ls"], adapters.clone());
    assert!(proj_ls.ok, "{}", proj_ls.stderr);
    assert!(
        proj_ls.stdout.contains("readonly/alpha"),
        "{}",
        proj_ls.stdout
    );
    assert!(proj_ls.stdout.contains("[read-only]"), "{}", proj_ls.stdout);

    let created = run_cli(
        home.path(),
        &["--project", "studio/work", "add", "Cadet remote task"],
        adapters.clone(),
    );
    assert!(created.ok, "{}", created.stderr);

    let all_ls = run_cli(home.path(), &["ls", "--all-projects"], adapters.clone());
    assert!(all_ls.ok, "{}", all_ls.stderr);
    assert!(
        all_ls.stdout.contains("Cadet remote task"),
        "{}",
        all_ls.stdout
    );
    assert!(
        all_ls.stdout.contains("External parent"),
        "{}",
        all_ls.stdout
    );

    let show = run_cli(
        home.path(),
        &["--project", "readonly/alpha", "show", "FIX-2"],
        adapters.clone(),
    );
    assert!(show.ok, "{}", show.stderr);
    assert!(show.stdout.contains("External child"), "{}", show.stdout);
    assert!(show.stdout.contains("FIX-1"), "{}", show.stdout);

    let tree = run_cli(
        home.path(),
        &["--project", "readonly/alpha", "tree"],
        adapters.clone(),
    );
    assert!(tree.ok, "{}", tree.stderr);
    assert!(tree.stdout.contains("FIX-1"), "{}", tree.stdout);
    assert!(tree.stdout.contains("FIX-2"), "{}", tree.stdout);

    // Read-only workflow and priority listing succeed on a read-only source.
    let state_ls = run_cli(
        home.path(),
        &["project", "state", "ls", "readonly/alpha"],
        adapters.clone(),
    );
    assert!(state_ls.ok, "{}", state_ls.stderr);
    assert!(state_ls.stdout.contains("todo"), "{}", state_ls.stdout);
    let prio_ls = run_cli(
        home.path(),
        &["project", "priority", "ls", "readonly/alpha"],
        adapters.clone(),
    );
    assert!(prio_ls.ok, "{}", prio_ls.stderr);
    assert!(prio_ls.stdout.contains("normal"), "{}", prio_ls.stdout);

    // Every write command against the read-only fixture fails cleanly and sends ZERO HTTP requests.
    fixture_srv.clear_requests();
    let sample_uid = TaskUid::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let stored_link = DependencyLink::source("readonly", sample_uid.clone()).canonical();
    let blocked_commands: Vec<(Vec<&str>, Option<Capability>)> = vec![
        (
            vec!["--project", "readonly/alpha", "add", "Nope"],
            Some(Capability::Create),
        ),
        (
            vec![
                "--project",
                "readonly/alpha",
                "set",
                "FIX-1",
                "title=Changed",
            ],
            Some(Capability::EditTitle),
        ),
        (
            vec![
                "--project",
                "readonly/alpha",
                "set",
                "FIX-1",
                "priority=high",
            ],
            Some(Capability::EditPriority),
        ),
        (
            vec!["--project", "readonly/alpha", "mv", "FIX-1", "doing"],
            Some(Capability::ChangeState),
        ),
        (
            vec!["--project", "readonly/alpha", "done", "FIX-1"],
            Some(Capability::ChangeState),
        ),
        (
            vec!["--project", "readonly/alpha", "rm", "FIX-1"],
            Some(Capability::Delete),
        ),
        (
            vec![
                "--project",
                "readonly/alpha",
                "parent",
                "set",
                "FIX-1",
                "FIX-2",
            ],
            Some(Capability::ChangeParent),
        ),
        (
            vec![
                "--project",
                "readonly/alpha",
                "depends",
                "add",
                "FIX-1",
                "FIX-2",
            ],
            Some(Capability::ChangeDependencies),
        ),
        (
            vec![
                "--project",
                "readonly/alpha",
                "depends",
                "remove",
                "FIX-1",
                sample_uid.as_str(),
            ],
            Some(Capability::ChangeDependencies),
        ),
        (
            vec![
                "--project",
                "readonly/alpha",
                "depends",
                "remove",
                "FIX-1",
                stored_link.as_str(),
            ],
            Some(Capability::ChangeDependencies),
        ),
        (
            vec![
                "--project",
                "readonly/alpha",
                "claim",
                "FIX-1",
                "--uid",
                sample_uid.as_str(),
                "--owner",
                "tester",
                "--from",
                "todo",
                "--to",
                "doing",
            ],
            Some(Capability::Claim),
        ),
        (
            vec![
                "--project",
                "readonly/alpha",
                "release",
                "FIX-1",
                "--uid",
                sample_uid.as_str(),
                "--owner",
                "tester",
                "--from",
                "doing",
                "--to",
                "todo",
            ],
            Some(Capability::Claim),
        ),
        (
            vec![
                "--project",
                "readonly/alpha",
                "transfer",
                "FIX-1",
                "--to",
                "local",
            ],
            Some(Capability::TransferOut),
        ),
        (
            vec!["project", "state", "add", "qa", "readonly/alpha"],
            None,
        ),
        (vec!["project", "add", "readonly/newproj"], None),
    ];
    for (cmd, expected_cap) in blocked_commands {
        let res = run_cli(home.path(), &cmd, adapters.clone());
        assert!(!res.ok, "command {cmd:?} should fail: {}", res.stdout);
        assert!(
            res.stderr.contains("does not support") || res.stderr.contains("read-only"),
            "command {cmd:?} unexpected stderr: {}",
            res.stderr
        );
        if let Some(cap) = expected_cap {
            assert!(
                res.stderr.contains(cap.label()),
                "command {cmd:?} should name capability `{}`: {}",
                cap.label(),
                res.stderr
            );
        }
    }
    // Transfer INTO the read-only fixture must also be blocked with zero requests to fixture.
    let local_add = run_cli(
        home.path(),
        &["--project", "local", "add", "Local task"],
        adapters.clone(),
    );
    assert!(local_add.ok, "{}", local_add.stderr);
    let transfer_in = run_cli(
        home.path(),
        &[
            "--project",
            "local",
            "transfer",
            "LOC-1",
            "--to",
            "readonly/alpha",
        ],
        adapters.clone(),
    );
    assert!(!transfer_in.ok, "{}", transfer_in.stdout);
    assert!(
        transfer_in.stderr.contains("does not support")
            && transfer_in.stderr.contains(Capability::TransferIn.label()),
        "transfer_in unexpected stderr: {}",
        transfer_in.stderr
    );
    assert_eq!(
        fixture_srv.request_count(),
        0,
        "{:?}",
        fixture_srv.requests()
    );
    assert_eq!(fixture_srv.write_request_count(), 0);
}

#[test]
fn cli_preserves_cache_on_partial_or_failed_refresh_and_shows_distinct_states() {
    #[derive(Clone, Copy)]
    enum State {
        Healthy,
        Partial,
        Down,
        LostAndDeleted,
    }
    let state = Arc::new(Mutex::new(State::Healthy));
    let state_srv = Arc::clone(&state);
    let fixture_srv = MockFixtureServer::start(move |_method, path, token| {
        if token != Some(FIXTURE_TOKEN) {
            return MockResponse::status(401, "bad token");
        }
        let current = *state_srv.lock().unwrap();
        if path == "/whoami" {
            return match current {
                State::Down => MockResponse::status(503, "down"),
                _ => MockResponse::json(&FixtureWhoami {
                    account_id: Some("acct-1".into()),
                }),
            };
        }
        match (current, path) {
            (State::Healthy, p) if p == "/projects" || p.starts_with("/projects?") => {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some("acct-1".into()),
                    projects: vec![
                        FixtureProjectItem {
                            id: "alpha".into(),
                            provider_id: "p-alpha".into(),
                            name: Some("Alpha".into()),
                            status: "listed".into(),
                        },
                        FixtureProjectItem {
                            id: "beta".into(),
                            provider_id: "p-beta".into(),
                            name: Some("Beta".into()),
                            status: "listed".into(),
                        },
                    ],
                    next_cursor: None,
                    checkpoint: Some("cp-1".into()),
                    partial: false,
                    partial_reason: None,
                })
            }
            (State::Partial, p)
                if p.starts_with("/projects")
                    && !p.contains("/tasks")
                    && !p.contains("/config") =>
            {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some("acct-1".into()),
                    projects: vec![FixtureProjectItem {
                        id: "alpha".into(),
                        provider_id: "p-alpha".into(),
                        name: Some("Alpha".into()),
                        status: "listed".into(),
                    }],
                    next_cursor: None,
                    checkpoint: Some("cp-bad".into()),
                    partial: true,
                    partial_reason: Some("truncated page".into()),
                })
            }
            (State::Down, _) => MockResponse::status(503, "server down"),
            (State::LostAndDeleted, p)
                if p.starts_with("/projects")
                    && !p.contains("/tasks")
                    && !p.contains("/config") =>
            {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some("acct-1".into()),
                    projects: vec![
                        FixtureProjectItem {
                            id: "alpha".into(),
                            provider_id: "p-alpha".into(),
                            name: Some("Alpha".into()),
                            status: "lost_access".into(),
                        },
                        FixtureProjectItem {
                            id: "beta".into(),
                            provider_id: "p-beta".into(),
                            name: Some("Beta".into()),
                            status: "deleted".into(),
                        },
                    ],
                    next_cursor: None,
                    checkpoint: Some("cp-2".into()),
                    partial: false,
                    partial_reason: None,
                })
            }
            (_, "/projects/alpha/config") => MockResponse::json(&FixtureProjectConfigDto {
                account_id: Some("acct-1".into()),
                name: "Alpha".into(),
                prefix: "FIX".into(),
                states: vec!["todo".into(), "done".into()],
                initial: "todo".into(),
                terminal: vec!["done".into()],
            }),
            (State::LostAndDeleted, p) if p.starts_with("/projects/alpha/tasks") => {
                MockResponse::status(403, "forbidden")
            }
            (_, p) if p.starts_with("/projects/alpha/tasks") => {
                MockResponse::json(&FixtureTasksPage {
                    account_id: Some("acct-1".into()),
                    mode: "snapshot".into(),
                    tasks: vec![FixtureTaskDto {
                        provider_id: "ext-1".into(),
                        id_scope: None,
                        title: "Cached external task".into(),
                        state: "todo".into(),
                        created: "2026-08-01T10:00:00Z".into(),
                        updated: "2026-08-02T10:00:00Z".into(),
                        due: None,
                        priority: "normal".into(),
                        tags: Vec::new(),
                        parent_id: None,
                        depends_on: Vec::new(),
                        body: String::new(),
                    }],
                    deleted_ids: Vec::new(),
                    next_cursor: None,
                    checkpoint: Some("t-1".into()),
                    partial_reason: None,
                })
            }
            _ => MockResponse::status(404, "not found"),
        }
    });

    let home = tempfile::tempdir().unwrap();
    credentials::save_source_token_for_binding(
        home.path(),
        "readonly",
        "fixture",
        &fixture_srv.url,
        Some("acct-1"),
        FIXTURE_TOKEN,
    )
    .unwrap();
    let adapters = AdapterRegistry::with_fixture();
    let added = run_cli(
        home.path(),
        &[
            "source",
            "add",
            "readonly",
            "--type",
            "fixture",
            "--url",
            &fixture_srv.url,
            "--account",
            "acct-1",
        ],
        adapters.clone(),
    );
    assert!(added.ok, "{}", added.stderr);

    let initial_ls = run_cli(
        home.path(),
        &["--project", "readonly/alpha", "ls"],
        adapters.clone(),
    );
    assert!(initial_ls.ok, "{}", initial_ls.stderr);
    assert!(initial_ls.stdout.contains("Cached external task"));

    *state.lock().unwrap() = State::Partial;
    let partial_src = run_cli(home.path(), &["source", "ls"], adapters.clone());
    assert!(partial_src.ok, "{}", partial_src.stderr);
    assert!(
        partial_src.stdout.contains("partial listing"),
        "{}",
        partial_src.stdout
    );
    assert!(
        partial_src.stdout.contains("readonly/beta"),
        "{}",
        partial_src.stdout
    );

    *state.lock().unwrap() = State::Down;
    let offline_ls = run_cli(
        home.path(),
        &["--project", "readonly/alpha", "ls"],
        adapters.clone(),
    );
    assert!(offline_ls.ok, "{}", offline_ls.stderr);
    assert!(offline_ls.stdout.contains("Cached external task"));

    *state.lock().unwrap() = State::LostAndDeleted;
    let distinct_src = run_cli(home.path(), &["source", "ls"], adapters.clone());
    assert!(distinct_src.ok, "{}", distinct_src.stderr);
    assert!(
        distinct_src
            .stdout
            .contains("readonly/alpha  name `Alpha`  access lost"),
        "{}",
        distinct_src.stdout
    );
    assert!(
        distinct_src
            .stdout
            .contains("readonly/beta  name `Beta`  deleted on source"),
        "{}",
        distinct_src.stdout
    );
    let lost_ls = run_cli(
        home.path(),
        &["--project", "readonly/alpha", "ls"],
        adapters,
    );
    assert!(lost_ls.ok, "{}", lost_ls.stderr);
    assert!(
        lost_ls.stdout.contains("Cached external task"),
        "{}",
        lost_ls.stdout
    );
    assert!(lost_ls.stderr.contains("access lost"), "{}", lost_ls.stderr);
}

#[test]
fn cli_local_dependency_on_fixture_gates_eligibility_and_blocks_on_partial_discovery() {
    #[derive(Clone, Copy)]
    struct FixtureState {
        remote_done: bool,
        partial_listing: bool,
    }
    let state = Arc::new(Mutex::new(FixtureState {
        remote_done: false,
        partial_listing: false,
    }));
    let state_srv = Arc::clone(&state);
    let fixture_srv = MockFixtureServer::start(move |_method, path, token| {
        if token != Some(FIXTURE_TOKEN) {
            return MockResponse::status(401, "bad token");
        }
        let current = *state_srv.lock().unwrap();
        match path {
            "/whoami" => MockResponse::json(&FixtureWhoami {
                account_id: Some("acct-1".into()),
            }),
            p if p == "/projects" || p.starts_with("/projects?") => {
                let mut projects = vec![FixtureProjectItem {
                    id: "alpha".into(),
                    provider_id: "p-alpha".into(),
                    name: Some("Alpha".into()),
                    status: "listed".into(),
                }];
                if !current.partial_listing {
                    projects.push(FixtureProjectItem {
                        id: "beta".into(),
                        provider_id: "p-beta".into(),
                        name: Some("Beta".into()),
                        status: "listed".into(),
                    });
                }
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some("acct-1".into()),
                    projects,
                    next_cursor: None,
                    checkpoint: Some(if current.partial_listing {
                        "cp-bad".into()
                    } else {
                        "cp-1".into()
                    }),
                    partial: current.partial_listing,
                    partial_reason: current.partial_listing.then(|| "truncated page".into()),
                })
            }
            "/projects/alpha/config" => MockResponse::json(&FixtureProjectConfigDto {
                account_id: Some("acct-1".into()),
                name: "Alpha".into(),
                prefix: "FIX".into(),
                states: vec!["todo".into(), "done".into()],
                initial: "todo".into(),
                terminal: vec!["done".into()],
            }),
            p if p.starts_with("/projects/alpha/tasks") => MockResponse::json(&FixtureTasksPage {
                account_id: Some("acct-1".into()),
                mode: "snapshot".into(),
                tasks: vec![FixtureTaskDto {
                    provider_id: "ext-1".into(),
                    id_scope: None,
                    title: "External gate".into(),
                    state: if current.remote_done {
                        "done".into()
                    } else {
                        "todo".into()
                    },
                    created: "2026-08-01T10:00:00Z".into(),
                    updated: "2026-08-02T10:00:00Z".into(),
                    due: None,
                    priority: "normal".into(),
                    tags: Vec::new(),
                    parent_id: None,
                    depends_on: Vec::new(),
                    body: String::new(),
                }],
                deleted_ids: Vec::new(),
                next_cursor: None,
                checkpoint: Some(if current.remote_done {
                    "t-2".into()
                } else {
                    "t-1".into()
                }),
                partial_reason: None,
            }),
            _ => MockResponse::status(404, "not found"),
        }
    });

    let home = tempfile::tempdir().unwrap();
    create_local_db_project(home.path(), "local", "LOC");
    credentials::save_source_token_for_binding(
        home.path(),
        "readonly",
        "fixture",
        &fixture_srv.url,
        Some("acct-1"),
        FIXTURE_TOKEN,
    )
    .unwrap();
    let adapters = AdapterRegistry::with_fixture();

    let added = run_cli(
        home.path(),
        &[
            "source",
            "add",
            "readonly",
            "--type",
            "fixture",
            "--url",
            &fixture_srv.url,
            "--account",
            "acct-1",
        ],
        adapters.clone(),
    );
    assert!(added.ok, "{}", added.stderr);

    let add_independent = run_cli(
        home.path(),
        &["--project", "local", "add", "Local independent work"],
        adapters.clone(),
    );
    assert!(add_independent.ok, "{}", add_independent.stderr);

    let add_gated = run_cli(
        home.path(),
        &["--project", "local", "add", "Local gated work"],
        adapters.clone(),
    );
    assert!(add_gated.ok, "{}", add_gated.stderr);

    let dep_add = run_cli(
        home.path(),
        &[
            "--project",
            "local",
            "depends",
            "add",
            "LOC-2",
            "readonly/alpha/FIX-1",
        ],
        adapters.clone(),
    );
    assert!(dep_add.ok, "{}", dep_add.stderr);

    let blocked = run_cli(
        home.path(),
        &["--project", "local", "ls", "--eligible"],
        adapters.clone(),
    );
    assert!(blocked.ok, "{}", blocked.stderr);
    assert!(
        blocked.stdout.contains("Local independent work"),
        "{}",
        blocked.stdout
    );
    assert!(
        !blocked.stdout.contains("Local gated work"),
        "{}",
        blocked.stdout
    );
    assert_eq!(fixture_srv.write_request_count(), 0);

    state.lock().unwrap().remote_done = true;
    fixture_srv.clear_requests();
    let released = run_cli(
        home.path(),
        &["--project", "local", "ls", "--eligible"],
        adapters.clone(),
    );
    assert!(released.ok, "{}", released.stderr);
    assert!(
        released.stdout.contains("Local independent work"),
        "{}",
        released.stdout
    );
    assert!(
        released.stdout.contains("Local gated work"),
        "{}",
        released.stdout
    );
    assert!(fixture_srv.request_count() > 0);
    assert_eq!(fixture_srv.write_request_count(), 0);

    state.lock().unwrap().partial_listing = true;
    fixture_srv.clear_requests();
    let partial = run_cli(
        home.path(),
        &["--project", "local", "ls", "--eligible"],
        adapters.clone(),
    );
    assert!(partial.ok, "{}", partial.stderr);
    assert!(
        partial.stdout.contains("Local independent work"),
        "{}",
        partial.stdout
    );
    assert!(
        !partial.stdout.contains("Local gated work"),
        "{}",
        partial.stdout
    );
    assert!(fixture_srv.request_count() > 0);
    assert_eq!(fixture_srv.write_request_count(), 0);

    // Warm shared-lock Markdown reads also verify remote prerequisites through the active
    // adapter registry, while cached-only opens stay offline with zero fixture requests.
    state.lock().unwrap().partial_listing = false;
    let md_dir = home.path().join("mdown");
    std::fs::create_dir_all(&md_dir).unwrap();
    let add_md_proj = run_cli(
        home.path(),
        &[
            "project",
            "add",
            "mdown",
            "--backend",
            "markdown",
            "--path",
            md_dir.to_str().unwrap(),
            "--prefix",
            "MDO",
            "--name",
            "Mdown",
        ],
        adapters.clone(),
    );
    assert!(add_md_proj.ok, "{}", add_md_proj.stderr);
    let add_md_ind = run_cli(
        home.path(),
        &["--project", "mdown", "add", "Markdown independent work"],
        adapters.clone(),
    );
    assert!(add_md_ind.ok, "{}", add_md_ind.stderr);
    let add_md_gated = run_cli(
        home.path(),
        &["--project", "mdown", "add", "Markdown gated work"],
        adapters.clone(),
    );
    assert!(add_md_gated.ok, "{}", add_md_gated.stderr);
    let add_md_dep = run_cli(
        home.path(),
        &[
            "--project",
            "mdown",
            "depends",
            "add",
            "MDO-2",
            "readonly/alpha/FIX-1",
        ],
        adapters.clone(),
    );
    assert!(add_md_dep.ok, "{}", add_md_dep.stderr);
    let warm_md = run_cli(home.path(), &["--project", "mdown", "ls"], adapters.clone());
    assert!(warm_md.ok, "{}", warm_md.stderr);

    let held_shared = cadet_registry::lock_project_shared(home.path(), "mdown", |_| {}).unwrap();
    fixture_srv.clear_requests();
    let shared_released = run_cli(
        home.path(),
        &["--project", "mdown", "ls", "--eligible"],
        adapters.clone(),
    );
    assert!(shared_released.ok, "{}", shared_released.stderr);
    assert!(
        !shared_released.stderr.contains("waiting up to"),
        "shared Markdown read fell back to exclusive lock: {}",
        shared_released.stderr
    );
    assert!(
        shared_released.stdout.contains("Markdown independent work")
            && shared_released.stdout.contains("Markdown gated work"),
        "{}",
        shared_released.stdout
    );
    assert!(fixture_srv.request_count() > 0);
    assert_eq!(fixture_srv.write_request_count(), 0);

    state.lock().unwrap().partial_listing = true;
    fixture_srv.clear_requests();
    let shared_partial = run_cli(
        home.path(),
        &["--project", "mdown", "ls", "--eligible"],
        adapters.clone(),
    );
    assert!(shared_partial.ok, "{}", shared_partial.stderr);
    assert!(
        !shared_partial.stderr.contains("waiting up to"),
        "shared Markdown read fell back to exclusive lock: {}",
        shared_partial.stderr
    );
    assert!(
        shared_partial.stdout.contains("Markdown independent work"),
        "{}",
        shared_partial.stdout
    );
    assert!(
        !shared_partial.stdout.contains("Markdown gated work"),
        "{}",
        shared_partial.stdout
    );
    assert!(fixture_srv.request_count() > 0);
    assert_eq!(fixture_srv.write_request_count(), 0);
    drop(held_shared);

    state.lock().unwrap().partial_listing = false;
    let show_fixture = run_cli(
        home.path(),
        &["--project", "readonly/alpha", "show", "FIX-1", "--json"],
        adapters.clone(),
    );
    assert!(show_fixture.ok, "{}", show_fixture.stderr);
    let fixture_json: serde_json::Value = serde_json::from_str(&show_fixture.stdout).unwrap();
    let fixture_uid = fixture_json["task"]["uid"].as_str().unwrap().to_string();

    fixture_srv.clear_requests();
    let reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let md_project = reg.find("mdown").unwrap().clone();
    let cached = cadet_sources::open_cached_with_adapters(&reg, &md_project, &adapters)
        .unwrap()
        .expect("warm markdown project should open from cache");
    let cached_list = cached.cached_list().unwrap();
    let mdo2 = cached_list
        .tasks
        .iter()
        .find(|t| t.title == "Markdown gated work")
        .unwrap();
    let mdo2_elig = &cached_list.eligibility[&mdo2.uid];
    assert!(!mdo2_elig.is_eligible);
    assert!(!mdo2_elig.eligibility_unknown);
    assert_eq!(mdo2_elig.waits.len(), 1);
    assert_eq!(mdo2_elig.waits[0].uid, fixture_uid);
    assert_eq!(mdo2_elig.waits[0].reason, Some("not_loaded_yet"));
    let cached_detail = cached
        .cached_detail(&TaskUid::parse(&mdo2.uid).unwrap())
        .unwrap();
    assert_eq!(cached_detail.dependencies.len(), 1);
    assert_eq!(cached_detail.dependencies[0].uid, fixture_uid);
    assert_eq!(cached_detail.dependencies[0].reason, Some("not_loaded_yet"));
    assert_eq!(fixture_srv.request_count(), 0);
    assert_eq!(fixture_srv.write_request_count(), 0);
}

fn simulate_legacy_empty_capabilities_refresh(
    index_path: &Path,
    source: &str,
    url: &str,
    project: &str,
) {
    let conn = rusqlite::Connection::open(index_path).unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO source_projects (source, project, listed, storage)
         VALUES (?1, ?2, 1, 'sqlite')",
        rusqlite::params![source, project],
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO source_listings (source, url, synced_ms, server_version)
         VALUES (?1, ?2, 2000, '0.1.9')",
        rusqlite::params![source, url],
    )
    .unwrap();
}

#[test]
fn cli_binary_recovers_stranded_cadet_writes_after_legacy_refresh_and_fails_closed_offline() {
    let server_home = tempfile::tempdir().unwrap();
    create_local_db_project(server_home.path(), "work", "WRK");
    let created_root = server_home.path().join("created");
    let cadet_srv = CadetTestServer::start_with_creation(server_home.path(), &created_root);

    let home = tempfile::tempdir().unwrap();
    let add_source = Command::new(env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", home.path())
        .args([
            "source",
            "add",
            "studio",
            "--url",
            &cadet_srv.url,
            "--token-stdin",
        ])
        .write_stdin(format!("{CADET_TOKEN}\n"))
        .output()
        .unwrap();
    assert!(
        add_source.status.success(),
        "{}",
        String::from_utf8_lossy(&add_source.stderr)
    );

    let index_path = home.path().join("index.db");
    simulate_legacy_empty_capabilities_refresh(&index_path, "studio", &cadet_srv.url, "work");

    let offline_list = Command::new(env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", home.path())
        .args(["project", "ls"])
        .output()
        .unwrap();
    assert!(
        offline_list.status.success(),
        "{}",
        String::from_utf8_lossy(&offline_list.stderr)
    );
    let offline_stdout = String::from_utf8_lossy(&offline_list.stdout);
    assert!(offline_stdout.contains("[read-only]"), "{offline_stdout}");

    {
        let conn = rusqlite::Connection::open(&index_path).unwrap();
        conn.execute(
            "UPDATE source_listings SET capabilities = 'bogus' WHERE source = 'studio'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE source_projects SET capabilities = 'bogus' WHERE source = 'studio'",
            [],
        )
        .unwrap();
    }
    let corrupt_add = Command::new(env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", home.path())
        .args(["--project", "studio/work", "add", "Should fail on corrupt"])
        .output()
        .unwrap();
    assert!(!corrupt_add.status.success());
    let corrupt_stderr = String::from_utf8_lossy(&corrupt_add.stderr);
    assert!(
        corrupt_stderr.contains("does not support"),
        "{corrupt_stderr}"
    );

    simulate_legacy_empty_capabilities_refresh(&index_path, "studio", &cadet_srv.url, "work");
    let recovered_add = Command::new(env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", home.path())
        .args(["--project", "studio/work", "add", "Recovered task"])
        .output()
        .unwrap();
    assert!(
        recovered_add.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&recovered_add.stdout),
        String::from_utf8_lossy(&recovered_add.stderr)
    );

    let healed_list = Command::new(env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", home.path())
        .args(["project", "ls"])
        .output()
        .unwrap();
    assert!(healed_list.status.success());
    let healed_stdout = String::from_utf8_lossy(&healed_list.stdout);
    assert!(!healed_stdout.contains("[read-only]"), "{healed_stdout}");

    simulate_legacy_empty_capabilities_refresh(&index_path, "studio", &cadet_srv.url, "work");
    let recovered_create = Command::new(env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", home.path())
        .args([
            "project",
            "add",
            "studio/recovered",
            "--name",
            "Recovered",
            "--prefix",
            "RCV",
        ])
        .output()
        .unwrap();
    assert!(
        recovered_create.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&recovered_create.stdout),
        String::from_utf8_lossy(&recovered_create.stderr)
    );

    let url = cadet_srv.url.clone();
    drop(cadet_srv);
    simulate_legacy_empty_capabilities_refresh(&index_path, "studio", &url, "work");
    let offline_add = Command::new(env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", home.path())
        .args(["--project", "studio/work", "add", "Must fail offline"])
        .output()
        .unwrap();
    assert!(!offline_add.status.success());
    let still_offline = Command::new(env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", home.path())
        .args(["project", "ls"])
        .output()
        .unwrap();
    assert!(still_offline.status.success());
    let still_offline_stdout = String::from_utf8_lossy(&still_offline.stdout);
    assert!(
        still_offline_stdout.contains("[read-only]"),
        "{still_offline_stdout}"
    );
}

#[test]
fn cli_claim_and_release_succeed_with_claim_and_change_state_without_edit_capability() {
    let server_home = tempfile::tempdir().unwrap();
    let dir = server_home.path().join("work");
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let place = Place::new(dir.join("work.db"), dir.join("work.toml"));
    std::fs::write(
        &place.config,
        "[project]\nid = \"work\"\nname = \"Work\"\nprefix = \"WRK\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\
         [[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n",
    )
    .unwrap();
    LocalDbBackend::initialize(&place).unwrap();
    let mut server_reg = Registry::load_from(server_home.path().to_path_buf()).unwrap();
    server_reg
        .update(|reg| {
            reg.projects.push(Project {
                id: "work".into(),
                path: Some(place.store.clone()),
                place: None,
                backend: BackendKind::LocalDb,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: Vec::new(),
            });
            Ok(())
        })
        .unwrap();
    let cadet_srv = CadetTestServer::start(server_home.path());

    let home = tempfile::tempdir().unwrap();
    credentials::save_source_token(home.path(), "studio", &cadet_srv.url, CADET_TOKEN).unwrap();
    let adapters = AdapterRegistry::default();
    let added = run_cli(
        home.path(),
        &["source", "add", "studio", "--url", &cadet_srv.url],
        adapters.clone(),
    );
    assert!(added.ok, "{}", added.stderr);

    let created = run_cli(
        home.path(),
        &["--project", "studio/work", "add", "Claimable task"],
        adapters.clone(),
    );
    assert!(created.ok, "{}", created.stderr);
    let shown = run_cli(
        home.path(),
        &["--project", "studio/work", "show", "WRK-1", "--json"],
        adapters.clone(),
    );
    assert!(shown.ok, "{}", shown.stderr);
    let shown_json: serde_json::Value = serde_json::from_str(&shown.stdout).unwrap();
    let uid = shown_json["task"]["uid"].as_str().unwrap().to_string();
    let key = shown_json["task"]["key"].as_str().unwrap().to_string();

    {
        let conn = rusqlite::Connection::open(home.path().join("index.db")).unwrap();
        let narrowed = cadet_core::SourceCapabilities {
            claim: true,
            change_state: true,
            ..cadet_core::SourceCapabilities::read_only()
        }
        .encode_token();
        conn.execute(
            "UPDATE source_projects SET capabilities = ?1 WHERE source = 'studio' AND project = 'work'",
            rusqlite::params![narrowed],
        )
        .unwrap();
    }

    let claimed = run_cli(
        home.path(),
        &[
            "--project",
            "studio/work",
            "claim",
            &key,
            "--uid",
            &uid,
            "--from",
            "todo",
            "--to",
            "doing",
            "--owner",
            "agent-1",
        ],
        adapters.clone(),
    );
    assert!(
        claimed.ok,
        "stdout: {}\nstderr: {}",
        claimed.stdout, claimed.stderr
    );

    let released = run_cli(
        home.path(),
        &[
            "--project",
            "studio/work",
            "release",
            &key,
            "--uid",
            &uid,
            "--from",
            "doing",
            "--to",
            "todo",
            "--owner",
            "agent-1",
        ],
        adapters.clone(),
    );
    assert!(
        released.ok,
        "stdout: {}\nstderr: {}",
        released.stdout, released.stderr
    );

    let blocked_title = run_cli(
        home.path(),
        &["--project", "studio/work", "set", &key, "title=Blocked"],
        adapters.clone(),
    );
    assert!(!blocked_title.ok);
    assert!(
        blocked_title
            .stderr
            .contains("does not support editing task titles"),
        "{}",
        blocked_title.stderr
    );

    let blocked_edit = run_cli(
        home.path(),
        &["--project", "studio/work", "set", &key, "priority=high"],
        adapters,
    );
    assert!(!blocked_edit.ok);
    assert!(
        blocked_edit
            .stderr
            .contains("does not support editing task priorities"),
        "{}",
        blocked_edit.stderr
    );
}
