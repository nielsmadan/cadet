use cadet_app::AppError;
use cadet_app::outbox::{
    EditOptions, Outbox, OutboxProject, ProblemResolution, SyncStep, TaskChange,
};
use cadet_backend_local_db::{LocalDbBackend, Place};
use cadet_core::{
    Backend, BackendError, Capability, ChangeSet, Cursor, DependencyLink, Observed, Priority,
    ProjectConfig, PutOptions, Revision, Snapshot, SourceCapabilities, Task, TaskKey, TaskUid,
    revision,
};
use cadet_registry::{BackendKind, Project, Registry, SourceConfig};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_sources::fixture_adapter::mock_server::{MockFixtureServer, MockResponse};
use cadet_sources::fixture_adapter::{
    FixtureProjectConfigDto, FixtureProjectItem, FixtureProjectsPage, FixtureTaskDto,
    FixtureTasksPage, FixtureWhoami,
};
use cadet_sources::{
    AdapterDescriptor, AdapterRegistry, ConnectContext, DiscoveredProject, ListingCompleteness,
    OpenProjectOptions, ProjectAccess, SourceAdapter, SourceBackend, SourceConnection,
    SourceDiscovery, SourceError, check_source_with_adapters, credentials,
    known_sources_with_adapters, open_project_with_adapters, open_remote_with_adapters, outbox,
    project_capabilities_with_adapters, refresh_source_with_adapters,
    refresh_sources_with_adapters, require_project_capability_with_adapters, save_source,
};
use cadet_store_sqlite::SqliteIndex;
use jiff::Timestamp;
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use tokio::sync::oneshot;

const QUIET: &dyn Fn(&str) = &|_| {};
const CADET_TOKEN: &str = "synthetic-cadet-token";
const FIXTURE_TOKEN: &str = "synthetic-fixture-token";

fn fixture_source(url: &str, account: Option<&str>) -> SourceConfig {
    SourceConfig {
        kind: "fixture".into(),
        url: Some(url.into()),
        account: account.map(str::to_string),
        projects: None,
        exclude: Vec::new(),
        token_env: None,
        renames: BTreeMap::new(),
    }
}

fn cadet_source(url: &str) -> SourceConfig {
    SourceConfig::cadet(url)
}

fn sample_config_dto(name: &str, prefix: &str, account: &str) -> FixtureProjectConfigDto {
    FixtureProjectConfigDto {
        account_id: Some(account.into()),
        name: name.into(),
        prefix: prefix.into(),
        states: vec!["todo".into(), "doing".into(), "done".into()],
        initial: "todo".into(),
        terminal: vec!["done".into()],
    }
}

fn sample_task_dto(
    id: &str,
    title: &str,
    state: &str,
    parent: Option<&str>,
    depends: &[&str],
) -> FixtureTaskDto {
    FixtureTaskDto {
        provider_id: id.into(),
        id_scope: None,
        title: title.into(),
        state: state.into(),
        created: "2026-08-01T10:00:00Z".into(),
        updated: "2026-08-02T10:00:00Z".into(),
        due: None,
        priority: "normal".into(),
        tags: vec!["ext".into()],
        parent_id: parent.map(str::to_string),
        depends_on: depends.iter().map(|s| s.to_string()).collect(),
        body: format!("Body for {title}"),
    }
}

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

#[test]
fn default_registry_contains_the_built_in_adapters_and_fails_closed_for_unknown_adapters() {
    let default_adapters = AdapterRegistry::default();
    let kinds: Vec<String> = default_adapters
        .descriptors()
        .into_iter()
        .map(|d| d.kind)
        .collect();
    assert_eq!(kinds, vec!["cadet".to_string(), "todoist".to_string()]);

    let fixture_cfg = fixture_source("http://127.0.0.1:9", Some("acct-1"));
    assert_eq!(
        default_adapters.capabilities_for(&fixture_cfg),
        SourceCapabilities::read_only()
    );
    let err = default_adapters
        .resolve("demo", &fixture_cfg)
        .err()
        .expect("fixture must be rejected");
    assert!(matches!(err, SourceError::Config(msg) if msg.contains("unknown type `fixture`")));

    let unknown_cfg = SourceConfig {
        kind: "unrecognized".into(),
        ..fixture_cfg
    };
    assert_eq!(
        default_adapters.capabilities_for(&unknown_cfg),
        SourceCapabilities::read_only()
    );
    let err = default_adapters
        .resolve("demo", &unknown_cfg)
        .err()
        .expect("unknown adapter must be rejected");
    assert!(matches!(err, SourceError::Config(msg) if msg.contains("unknown type `unrecognized`")));
}

#[test]
fn fixture_adapter_discovery_checkpoints_partial_failure_and_distinct_access_states() {
    #[derive(Clone, Copy)]
    enum Mode {
        CompleteInitial,
        PartialSecondPage,
        RateLimited,
        DistinctAccessStates,
    }
    let mode = Arc::new(Mutex::new(Mode::CompleteInitial));
    let mode_srv = Arc::clone(&mode);
    let server = MockFixtureServer::start(move |_method, path, token| {
        if token != Some(FIXTURE_TOKEN) {
            return MockResponse::status(401, "bad token");
        }
        if path == "/whoami" {
            return MockResponse::json(&FixtureWhoami {
                account_id: Some("acct-1".into()),
            });
        }
        let current = *mode_srv.lock().unwrap();
        match (current, path) {
            (Mode::CompleteInitial, "/projects") => MockResponse::json(&FixtureProjectsPage {
                account_id: Some("acct-1".into()),
                projects: vec![
                    FixtureProjectItem {
                        id: "alpha".into(),
                        provider_id: "p-alpha".into(),
                        name: Some("Alpha".into()),
                        status: "listed".into(),
                    },
                    FixtureProjectItem {
                        id: "gamma".into(),
                        provider_id: "p-gamma".into(),
                        name: Some("Gamma".into()),
                        status: "listed".into(),
                    },
                ],
                next_cursor: Some("page2".into()),
                checkpoint: None,
                partial: false,
                partial_reason: None,
            }),
            (Mode::CompleteInitial, "/projects?cursor=page2") => {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some("acct-1".into()),
                    projects: vec![FixtureProjectItem {
                        id: "beta".into(),
                        provider_id: "p-beta".into(),
                        name: Some("Beta".into()),
                        status: "listed".into(),
                    }],
                    next_cursor: None,
                    checkpoint: Some("cp-1".into()),
                    partial: false,
                    partial_reason: None,
                })
            }
            (Mode::PartialSecondPage, p) if p.starts_with("/projects") && !p.contains("page2") => {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some("acct-1".into()),
                    projects: vec![FixtureProjectItem {
                        id: "alpha".into(),
                        provider_id: "p-alpha".into(),
                        name: Some("Alpha".into()),
                        status: "listed".into(),
                    }],
                    next_cursor: Some("page2".into()),
                    checkpoint: None,
                    partial: false,
                    partial_reason: None,
                })
            }
            (Mode::PartialSecondPage, p) if p.contains("page2") => {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some("acct-1".into()),
                    projects: Vec::new(),
                    next_cursor: None,
                    checkpoint: Some("cp-bad".into()),
                    partial: true,
                    partial_reason: Some("upstream quota cutoff".into()),
                })
            }
            (Mode::RateLimited, p) if p.starts_with("/projects") => {
                MockResponse::rate_limited("slow down", 3)
            }
            (Mode::DistinctAccessStates, p) if p.starts_with("/projects") => {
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
            _ => MockResponse::status(404, "not found"),
        }
    });

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::with_fixture();
    let checked = check_source_with_adapters(
        &reg,
        "ext",
        fixture_source(&server.url, Some("acct-1")),
        Some(FIXTURE_TOKEN.into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();

    assert_eq!(checked.server_version(), None);
    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    let saved = index
        .listing_for_binding("ext", "fixture", &server.url, Some("acct-1"))
        .unwrap()
        .unwrap();
    assert_eq!(saved.server_version, None);
    assert_eq!(saved.checkpoint.as_deref(), Some(b"cp-1".as_slice()));
    assert_eq!(saved.projects.len(), 3);
    assert!(saved.projects.iter().all(|p| p.storage.is_none()));
    assert_eq!(saved.capabilities, SourceCapabilities::read_only());

    *mode.lock().unwrap() = Mode::PartialSecondPage;
    refresh_source_with_adapters(&reg, "ext", 2_000, &adapters, QUIET).unwrap();
    let known = known_sources_with_adapters(&reg, &adapters).unwrap();
    assert_eq!(known[0].server_version, None);
    assert!(known[0].projects.iter().all(|p| p.storage.is_none()));
    assert_eq!(
        known[0].completeness,
        ListingCompleteness::Partial {
            reason: Some("upstream quota cutoff".into()),
        }
    );
    assert_eq!(known[0].projects.len(), 3);
    let saved_after_partial = index
        .listing_for_binding("ext", "fixture", &server.url, Some("acct-1"))
        .unwrap()
        .unwrap();
    assert_eq!(
        saved_after_partial.checkpoint.as_deref(),
        Some(b"cp-1".as_slice())
    );

    *mode.lock().unwrap() = Mode::RateLimited;
    let err = refresh_source_with_adapters(&reg, "ext", 3_000, &adapters, QUIET).unwrap_err();
    assert!(matches!(
        err,
        SourceError::RateLimited {
            retry_after_ms: Some(3000),
            ..
        }
    ));
    let saved_after_fail = index
        .listing_for_binding("ext", "fixture", &server.url, Some("acct-1"))
        .unwrap()
        .unwrap();
    assert_eq!(
        saved_after_fail.checkpoint.as_deref(),
        Some(b"cp-1".as_slice())
    );
    assert_eq!(saved_after_fail.projects.len(), 3);

    *mode.lock().unwrap() = Mode::DistinctAccessStates;
    refresh_source_with_adapters(&reg, "ext", 4_000, &adapters, QUIET).unwrap();
    let known = known_sources_with_adapters(&reg, &adapters).unwrap();
    let access_by_id: BTreeMap<_, _> = known[0]
        .projects
        .iter()
        .map(|p| (p.project.remote_id(), p.access))
        .collect();
    assert_eq!(access_by_id.get("alpha"), Some(&ProjectAccess::LostAccess));
    assert_eq!(access_by_id.get("beta"), Some(&ProjectAccess::Deleted));
    assert_eq!(access_by_id.get("gamma"), Some(&ProjectAccess::Unlisted));
}

#[test]
fn fixture_adapter_stable_identity_partial_task_refresh_and_zero_request_write_gating() {
    #[derive(Clone, Copy)]
    enum TaskMode {
        Full,
        Partial,
        LostAccess,
        Deleted,
    }
    let task_mode = Arc::new(Mutex::new(TaskMode::Full));
    let task_mode_srv = Arc::clone(&task_mode);
    let server = MockFixtureServer::start(move |_method, path, token| {
        if token != Some(FIXTURE_TOKEN) {
            return MockResponse::status(401, "bad token");
        }
        match path {
            "/whoami" => MockResponse::json(&FixtureWhoami {
                account_id: Some("acct-1".into()),
            }),
            "/projects" => MockResponse::json(&FixtureProjectsPage {
                account_id: Some("acct-1".into()),
                projects: vec![FixtureProjectItem {
                    id: "alpha".into(),
                    provider_id: "p-alpha".into(),
                    name: Some("Alpha".into()),
                    status: "listed".into(),
                }],
                next_cursor: None,
                checkpoint: Some("list-1".into()),
                partial: false,
                partial_reason: None,
            }),
            "/projects/alpha/config" => {
                MockResponse::json(&sample_config_dto("Alpha", "FIX", "acct-1"))
            }
            p if p.starts_with("/projects/alpha/tasks") => match *task_mode_srv.lock().unwrap() {
                TaskMode::Full if !p.contains("page2") => MockResponse::json(&FixtureTasksPage {
                    account_id: Some("acct-1".into()),
                    mode: "snapshot".into(),
                    tasks: vec![sample_task_dto("ext-1", "Parent item", "todo", None, &[])],
                    deleted_ids: Vec::new(),
                    next_cursor: Some("page2".into()),
                    checkpoint: None,
                    partial_reason: None,
                }),
                TaskMode::Full => MockResponse::json(&FixtureTasksPage {
                    account_id: Some("acct-1".into()),
                    mode: "snapshot".into(),
                    tasks: vec![sample_task_dto(
                        "ext-2",
                        "Child item",
                        "doing",
                        Some("ext-1"),
                        &["ext-1"],
                    )],
                    deleted_ids: Vec::new(),
                    next_cursor: None,
                    checkpoint: Some("task-cp-1".into()),
                    partial_reason: None,
                }),
                TaskMode::Partial => MockResponse::json(&FixtureTasksPage {
                    account_id: Some("acct-1".into()),
                    mode: "partial".into(),
                    tasks: vec![sample_task_dto(
                        "ext-1",
                        "Parent item updated",
                        "todo",
                        None,
                        &[],
                    )],
                    deleted_ids: Vec::new(),
                    next_cursor: None,
                    checkpoint: Some("task-cp-bad".into()),
                    partial_reason: Some("page 2 failed".into()),
                }),
                TaskMode::LostAccess => MockResponse::status(403, "forbidden"),
                TaskMode::Deleted => MockResponse::status(410, "gone"),
            },
            _ => MockResponse::status(404, "not found"),
        }
    });

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::with_fixture();
    let checked = check_source_with_adapters(
        &reg,
        "ext",
        fixture_source(&server.url, Some("acct-1")),
        Some(FIXTURE_TOKEN.into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();

    let project = reg.source_project("ext", "alpha").unwrap();
    let lock = reg.lock_tasks(&project, |_| {}).unwrap();
    let opened = open_project_with_adapters(&reg, &project, &lock, None, &adapters).unwrap();
    assert_eq!(opened.capabilities, SourceCapabilities::read_only());
    let report = opened.app.reconcile(1_500).unwrap();
    assert!(!report.incomplete_scan);
    let cached = opened.app.cached_list().unwrap();
    assert_eq!(cached.tasks.len(), 2);
    let parent = cached
        .tasks
        .iter()
        .find(|t| t.title == "Parent item")
        .unwrap();
    let child = cached
        .tasks
        .iter()
        .find(|t| t.title == "Child item")
        .unwrap();
    assert_eq!(parent.key, TaskKey::new("FIX", 1));
    assert_eq!(child.key, TaskKey::new("FIX", 2));
    assert_eq!(
        child.parent.as_ref().map(TaskUid::as_str),
        Some(parent.uid.as_str())
    );
    assert_eq!(child.depends_on, vec![parent.uid.clone()]);

    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    assert_eq!(
        index.cursor("ext/alpha").unwrap(),
        Some(Cursor(b"task-cp-1".to_vec()))
    );

    *task_mode.lock().unwrap() = TaskMode::Partial;
    let partial_report = opened.app.reconcile(2_500).unwrap();
    assert_eq!(
        partial_report.partial_reason.as_deref(),
        Some("page 2 failed")
    );
    assert_eq!(
        index.cursor("ext/alpha").unwrap(),
        Some(Cursor(b"task-cp-1".to_vec()))
    );
    let cached_after_partial = opened.app.cached_list().unwrap();
    assert_eq!(cached_after_partial.synced_ms, Some(1_500));
    assert_eq!(cached_after_partial.tasks.len(), 2);

    *task_mode.lock().unwrap() = TaskMode::LostAccess;
    let lost_err = opened.app.reconcile(3_000).unwrap_err();
    assert!(matches!(
        lost_err,
        cadet_app::AppError::Backend(BackendError::AccessLost(_))
    ));
    assert_eq!(opened.app.cached_list().unwrap().tasks.len(), 2);

    *task_mode.lock().unwrap() = TaskMode::Deleted;
    let deleted_err = opened.app.reconcile(3_500).unwrap_err();
    assert!(matches!(
        deleted_err,
        cadet_app::AppError::Backend(BackendError::ProjectDeleted(_))
    ));
    assert_eq!(opened.app.cached_list().unwrap().tasks.len(), 2);
    drop(opened);
    drop(lock);

    // Every capability check and outbox operation on read-only fixture fails closed with 0 requests.
    server.clear_requests();
    for cap in [
        Capability::Create,
        Capability::Edit,
        Capability::EditTitle,
        Capability::EditDescription,
        Capability::Delete,
        Capability::ChangeState,
        Capability::ChangeParent,
        Capability::ChangeDependencies,
        Capability::Claim,
        Capability::EditRawText,
        Capability::TransferIn,
        Capability::TransferOut,
        Capability::Outbox,
    ] {
        let err =
            require_project_capability_with_adapters(&reg, &project, cap, &adapters).unwrap_err();
        assert!(matches!(err, SourceError::Unsupported(_)), "{cap:?}: {err}");
    }
    let dummy_task = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("FIX", 1),
        title: "Dummy".into(),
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
    let ob = Outbox::open(home.path()).unwrap();
    let enqueue_err = outbox::enqueue_with_adapters(
        &ob,
        &reg,
        &project,
        TaskChange::delete(dummy_task.clone()),
        &adapters,
    )
    .unwrap_err();
    assert!(enqueue_err.to_string().contains("does not support"));

    let raw_target =
        OutboxProject::for_binding("ext", "fixture", &server.url, Some("acct-1"), "alpha").unwrap();
    ob.enqueue(&raw_target, TaskChange::delete(dummy_task))
        .unwrap();
    let step = outbox::sync_project_with_adapters(
        &ob,
        &raw_target,
        Timestamp::UNIX_EPOCH,
        &adapters,
        QUIET,
    )
    .unwrap();
    assert_eq!(step, SyncStep::Progress);
    assert_eq!(ob.problems().unwrap().len(), 1);
    assert_eq!(server.request_count(), 0);
    assert_eq!(server.write_request_count(), 0);
}

#[test]
fn fixture_adapter_fails_closed_on_missing_or_mismatched_or_swapped_account() {
    let whoami_account = Arc::new(Mutex::new(Some("".to_string())));
    let whoami_srv = Arc::clone(&whoami_account);
    let server = MockFixtureServer::start(move |_method, path, token| {
        if path == "/whoami" {
            let acct = match token {
                Some("tok-bob") => Some("acct-bob".to_string()),
                _ => whoami_srv.lock().unwrap().clone(),
            };
            return MockResponse::json(&FixtureWhoami { account_id: acct });
        }
        if path == "/projects" || path.starts_with("/projects?") {
            let acct = match token {
                Some("tok-bob") => Some("acct-bob".to_string()),
                _ => Some("acct-alice".to_string()),
            };
            return MockResponse::json(&FixtureProjectsPage {
                account_id: acct,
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
            });
        }
        MockResponse::status(404, "not found")
    });

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::with_fixture();

    // Blank account fails closed.
    let err = check_source_with_adapters(
        &reg,
        "ext",
        fixture_source(&server.url, None),
        Some("tok-alice".into()),
        false,
        &adapters,
        QUIET,
    )
    .err()
    .expect("blank account must fail");
    assert!(matches!(err, SourceError::AccountMismatch(_)), "{err}");

    // Mismatched configured account fails closed.
    *whoami_account.lock().unwrap() = Some("acct-alice".into());
    let err = check_source_with_adapters(
        &reg,
        "ext",
        fixture_source(&server.url, Some("acct-other")),
        Some("tok-alice".into()),
        false,
        &adapters,
        QUIET,
    )
    .err()
    .expect("mismatched account must fail");
    assert!(matches!(err, SourceError::AccountMismatch(_)), "{err}");

    // Matching account succeeds, then swapping token to acct-bob at the same URL fails closed.
    let checked = check_source_with_adapters(
        &reg,
        "ext",
        fixture_source(&server.url, None),
        Some("tok-alice".into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();

    let err = cadet_sources::replace_source_token_with_adapters(
        &mut reg,
        "ext",
        "tok-bob".into(),
        2_000,
        &adapters,
        QUIET,
    )
    .expect_err("token replacement for different account must fail closed");
    assert!(matches!(err, SourceError::AccountMismatch(_)), "{err}");

    credentials::save_source_token_for_binding(
        home.path(),
        "ext",
        "fixture",
        &server.url,
        Some("acct-alice"),
        "tok-bob",
    )
    .unwrap();
    let refresh_err = refresh_source_with_adapters(&reg, "ext", 2_500, &adapters, QUIET)
        .expect_err("refresh after token swap to different account must fail closed");
    assert!(
        matches!(refresh_err, SourceError::AccountMismatch(_)),
        "{refresh_err}"
    );
    let project = reg.source_project("ext", "alpha").unwrap();
    let err = open_remote_with_adapters(&reg, &project, &adapters)
        .err()
        .expect("token swap to different account must fail closed");
    assert!(matches!(err, SourceError::AccountMismatch(_)), "{err}");
}

struct MultiAccountState {
    tasks: Mutex<BTreeMap<String, BTreeMap<TaskUid, Task>>>,
    writes_by_account: Mutex<BTreeMap<String, usize>>,
    live_account_override: Mutex<Option<Option<String>>>,
}

impl MultiAccountState {
    fn new() -> Arc<Self> {
        let mut by_acct = BTreeMap::new();
        by_acct.insert("acct-alice".to_string(), BTreeMap::new());
        by_acct.insert("acct-bob".to_string(), BTreeMap::new());
        Arc::new(Self {
            tasks: Mutex::new(by_acct),
            writes_by_account: Mutex::default(),
            live_account_override: Mutex::new(None),
        })
    }

    fn writes_for(&self, account: &str) -> usize {
        self.writes_by_account
            .lock()
            .unwrap()
            .get(account)
            .copied()
            .unwrap_or(0)
    }
}

struct PartialWritableAdapter {
    state: Arc<MultiAccountState>,
    caps: SourceCapabilities,
}

impl SourceAdapter for PartialWritableAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            kind: "multi".into(),
            label: "Multi-account test".into(),
            requires_url: true,
            default_url: None,
            requires_explicit_account: true,
            capabilities: self.caps,
        }
    }

    fn validate_config(&self, _name: &str, _config: &SourceConfig) -> Result<(), SourceError> {
        Ok(())
    }

    fn connect(
        &self,
        ctx: ConnectContext<'_>,
        _warn: &dyn Fn(&str),
    ) -> Result<Arc<dyn SourceConnection>, SourceError> {
        Ok(Arc::new(PartialWritableConnection {
            endpoint: ctx.config.endpoint().to_string(),
            state: Arc::clone(&self.state),
            caps: self.caps,
        }))
    }
}

struct PartialWritableConnection {
    endpoint: String,
    state: Arc<MultiAccountState>,
    caps: SourceCapabilities,
}

impl PartialWritableConnection {
    fn current_account(&self) -> Option<String> {
        if let Some(forced) = self.state.live_account_override.lock().unwrap().clone() {
            return forced;
        }
        Some("acct-alice".into())
    }
}

impl SourceConnection for PartialWritableConnection {
    fn kind(&self) -> &str {
        "multi"
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn capabilities(&self) -> SourceCapabilities {
        self.caps
    }

    fn account_id(&self) -> Result<Option<String>, SourceError> {
        Ok(self.current_account())
    }

    fn discover(&self, _checkpoint: Option<&[u8]>) -> Result<SourceDiscovery, SourceError> {
        Ok(SourceDiscovery {
            account: self.current_account(),
            server_version: None,
            projects: vec![DiscoveredProject {
                id: "work".into(),
                provider_id: "p-work".into(),
                display_name: Some("Work".into()),
                storage: None,
                access: ProjectAccess::Listed,
                capabilities: self.caps,
            }],
            completeness: ListingCompleteness::Complete,
            checkpoint: Some(b"m-1".to_vec()),
            capabilities: self.caps,
            is_stored: false,
        })
    }

    fn open_project(
        &self,
        _project_id: &str,
        options: OpenProjectOptions,
    ) -> Result<Box<dyn SourceBackend>, SourceError> {
        let account = self
            .current_account()
            .ok_or_else(|| SourceError::AccountMismatch("missing account".into()))?;
        Ok(Box::new(PartialWritableBackend {
            account,
            binding_key: options.source_binding_key.unwrap_or_default(),
            state: Arc::clone(&self.state),
            caps: self.caps,
        }))
    }
}

struct PartialWritableBackend {
    account: String,
    binding_key: String,
    state: Arc<MultiAccountState>,
    caps: SourceCapabilities,
}

impl PartialWritableBackend {
    fn config() -> ProjectConfig {
        ProjectConfig::parse(
            "[project]\nid = \"work\"\nname = \"Work\"\nprefix = \"WRK\"\n\
             [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap()
    }
}

impl SourceBackend for PartialWritableBackend {
    fn source_capabilities(&self) -> SourceCapabilities {
        self.caps
    }

    fn with_command(self: Box<Self>, _command: TaskUid) -> Box<dyn SourceBackend> {
        self
    }

    fn with_queued_errors(self: Box<Self>) -> Box<dyn SourceBackend> {
        self
    }

    fn with_cached_read_timeout(self: Box<Self>) -> Box<dyn SourceBackend> {
        self
    }

    fn into_backend(self: Box<Self>) -> Box<dyn Backend> {
        self
    }
}

impl Backend for PartialWritableBackend {
    fn capabilities(&self) -> SourceCapabilities {
        self.caps
    }

    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        Ok(Self::config())
    }

    fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            capability: "save project".into(),
        })
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        Ok(self
            .state
            .tasks
            .lock()
            .unwrap()
            .get(&self.account)
            .and_then(|map| map.get(&uid))
            .cloned())
    }

    fn put(
        &self,
        task: Task,
        _expected: Option<Revision>,
        _options: PutOptions,
    ) -> Result<Revision, BackendError> {
        *self
            .state
            .writes_by_account
            .lock()
            .unwrap()
            .entry(self.account.clone())
            .or_insert(0) += 1;
        let rev = revision(&task);
        self.state
            .tasks
            .lock()
            .unwrap()
            .entry(self.account.clone())
            .or_default()
            .insert(task.uid.clone(), task);
        Ok(rev)
    }

    fn delete(&self, _uid: TaskUid, _expected: Option<Revision>) -> Result<(), BackendError> {
        *self
            .state
            .writes_by_account
            .lock()
            .unwrap()
            .entry(self.account.clone())
            .or_insert(0) += 1;
        Err(BackendError::Unsupported {
            capability: "delete".into(),
        })
    }

    fn adopt(
        &self,
        _path: String,
        _uid: TaskUid,
        _key: TaskKey,
        _now: Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        Err(BackendError::Unsupported {
            capability: "adopt".into(),
        })
    }

    fn allocate_key_number(&self, _prefix: String) -> Result<Option<u32>, BackendError> {
        let count = self
            .state
            .tasks
            .lock()
            .unwrap()
            .get(&self.account)
            .map_or(0, BTreeMap::len);
        Ok(Some(count as u32 + 1))
    }

    fn scan(&self, _since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        let map = self
            .state
            .tasks
            .lock()
            .unwrap()
            .get(&self.account)
            .cloned()
            .unwrap_or_default();
        let observed = map
            .values()
            .map(|t| Observed {
                path: t.uid.as_str().into(),
                uid: Some(t.uid.clone()),
                revision: revision(t),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            })
            .collect();
        let tasks = map
            .into_iter()
            .map(|(uid, task)| (uid.as_str().to_string(), task))
            .collect();
        Ok(ChangeSet::Snapshot {
            snapshot: Snapshot {
                observed,
                complete: true,
                unreadable: Vec::new(),
                non_tasks: Vec::new(),
                unmaterialised: Vec::new(),
                unreadable_keys: Vec::new(),
                unidentified_parents: Vec::new(),
                hidden_sub_task_uids: Default::default(),
                sub_tasks_incomplete: false,
                sub_task_projects: Vec::new(),
                path_filter: None,
            },
            tasks,
            cursor: Some(Cursor(b"c1".to_vec())),
        })
    }

    fn has_authoritative_snapshots(&self) -> bool {
        true
    }

    fn snapshots_are_complete_truth(&self) -> bool {
        true
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn store_id(&self) -> Result<Option<String>, BackendError> {
        Ok(Some(self.binding_key.clone()))
    }
}

#[test]
fn outbox_enforces_partial_capabilities_and_blocks_replay_across_account_switches() {
    let state = MultiAccountState::new();
    let caps = SourceCapabilities {
        create: true,
        edit: true,
        outbox: true,
        ..SourceCapabilities::read_only()
    };
    let mut adapters = AdapterRegistry::default();
    adapters.register(Arc::new(PartialWritableAdapter {
        state: Arc::clone(&state),
        caps,
    }));

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let url = "https://multi.example";
    let cfg = SourceConfig {
        kind: "multi".into(),
        url: Some(url.into()),
        account: None,
        projects: None,
        exclude: Vec::new(),
        token_env: None,
        renames: BTreeMap::new(),
    };
    let checked = check_source_with_adapters(
        &reg,
        "acme",
        cfg.clone(),
        Some("tok-alice".into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();

    let project = reg.source_project("acme", "work").unwrap();
    let target = outbox::target_for_registry(&reg, &project, &adapters).unwrap();
    let ob = Outbox::open(home.path()).unwrap();

    let make_task = |uid: TaskUid, number: u32, title: &str| Task {
        uid,
        key: TaskKey::new("WRK", number),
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

    // Unsupported delete is rejected at enqueue AND at sync with zero writes.
    let del_task = make_task(TaskUid::generate(), 99, "Delete me");
    assert!(
        outbox::enqueue_with_adapters(
            &ob,
            &reg,
            &project,
            TaskChange::delete(del_task.clone()),
            &adapters,
        )
        .is_err()
    );
    let forced_delete_id = ob.enqueue(&target, TaskChange::delete(del_task)).unwrap();
    let step =
        outbox::sync_project_with_adapters(&ob, &target, Timestamp::UNIX_EPOCH, &adapters, QUIET)
            .unwrap();
    assert_eq!(step, SyncStep::Progress);
    assert_eq!(ob.problems().unwrap().len(), 1);
    assert_eq!(state.writes_for("acct-alice"), 0);
    ob.resolve(&forced_delete_id, ProblemResolution::Drop)
        .unwrap();

    // Supported create succeeds for acct-alice.
    let created_uid = TaskUid::generate();
    let created_task = make_task(created_uid.clone(), 0, "Alice task");
    outbox::enqueue_with_adapters(
        &ob,
        &reg,
        &project,
        TaskChange::create(created_task.clone()),
        &adapters,
    )
    .unwrap();
    for _ in 0..8 {
        if outbox::sync_project_with_adapters(&ob, &target, Timestamp::UNIX_EPOCH, &adapters, QUIET)
            .unwrap()
            == SyncStep::Idle
        {
            break;
        }
    }
    assert!(ob.problems().unwrap().is_empty());
    assert_eq!(state.writes_for("acct-alice"), 1);

    // Enqueue an update for acct-alice, delete disposable index.db, and swap token to acct-bob at the SAME URL.
    let stored_alice = state
        .tasks
        .lock()
        .unwrap()
        .get("acct-alice")
        .unwrap()
        .get(&created_uid)
        .unwrap()
        .clone();
    let mut edited_alice = stored_alice.clone();
    edited_alice.title = "Edited for Alice".into();
    let edit_id = outbox::enqueue_with_adapters(
        &ob,
        &reg,
        &project,
        TaskChange::edit(stored_alice, edited_alice, EditOptions::default()),
        &adapters,
    )
    .unwrap();
    std::fs::remove_file(reg.index_path()).unwrap();
    let _recreated = SqliteIndex::open(&reg.index_path()).unwrap();
    *state.live_account_override.lock().unwrap() = Some(Some("acct-bob".into()));

    let step =
        outbox::sync_project_with_adapters(&ob, &target, Timestamp::UNIX_EPOCH, &adapters, QUIET)
            .unwrap();
    assert_eq!(step, SyncStep::Progress);
    assert_eq!(ob.problems().unwrap().len(), 1);
    assert_eq!(state.writes_for("acct-bob"), 0);
    assert_eq!(state.writes_for("acct-alice"), 1);

    *state.live_account_override.lock().unwrap() = Some(None);
    let edit_id = ob
        .resolve(&edit_id, ProblemResolution::Retry)
        .unwrap()
        .unwrap();
    let step =
        outbox::sync_project_with_adapters(&ob, &target, Timestamp::UNIX_EPOCH, &adapters, QUIET)
            .unwrap();
    assert_eq!(step, SyncStep::Progress);
    assert_eq!(ob.problems().unwrap().len(), 1);
    assert_eq!(state.writes_for("acct-bob"), 0);
    assert_eq!(state.writes_for("acct-alice"), 1);

    *state.live_account_override.lock().unwrap() = None;
    ob.resolve(&edit_id, ProblemResolution::Retry).unwrap();
    for _ in 0..8 {
        if outbox::sync_project_with_adapters(&ob, &target, Timestamp::UNIX_EPOCH, &adapters, QUIET)
            .unwrap()
            == SyncStep::Idle
        {
            break;
        }
    }
    assert!(ob.problems().unwrap().is_empty());
    assert_eq!(state.writes_for("acct-alice"), 2);
    assert_eq!(state.writes_for("acct-bob"), 0);
}

#[test]
fn saved_project_capability_narrowing_is_enforced_by_app_and_outbox() {
    let state = MultiAccountState::new();
    let full = SourceCapabilities::full();
    let mut adapters = AdapterRegistry::default();
    adapters.register(Arc::new(PartialWritableAdapter {
        state: Arc::clone(&state),
        caps: full,
    }));

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let url = "https://narrow.example";
    let cfg = SourceConfig {
        kind: "multi".into(),
        url: Some(url.into()),
        account: None,
        projects: None,
        exclude: Vec::new(),
        token_env: None,
        renames: BTreeMap::new(),
    };
    let checked = check_source_with_adapters(
        &reg,
        "acme",
        cfg,
        Some("tok-alice".into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();

    let project = reg.source_project("acme", "work").unwrap();
    let lock = reg.lock_tasks(&project, |_| {}).unwrap();
    let opened = open_project_with_adapters(&reg, &project, &lock, None, &adapters).unwrap();
    let created = opened.app.add("Seed task").unwrap();
    drop(opened);
    drop(lock);
    assert_eq!(state.writes_for("acct-alice"), 1);

    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    let narrowed = SourceCapabilities {
        create: true,
        edit: true,
        outbox: true,
        ..SourceCapabilities::read_only()
    };
    index
        .record_discovery(cadet_store_sqlite::DiscoveryRecord {
            source: "acme",
            provider: "multi",
            url,
            account_id: Some("acct-alice"),
            server_version: None,
            capabilities: full,
            completeness: cadet_store_sqlite::SavedListingCompleteness::Complete,
            checkpoint: Some(b"c1"),
            projects: &[cadet_store_sqlite::DiscoveredProjectRecord {
                id: "work".into(),
                storage: None,
                status: cadet_store_sqlite::SavedProjectStatus::Listed,
                provider_id: Some("work".into()),
                display_name: Some("Work".into()),
                capabilities: narrowed,
            }],
            now_ms: 1_200,
        })
        .unwrap();

    let lock = reg.lock_tasks(&project, |_| {}).unwrap();
    let opened = open_project_with_adapters(&reg, &project, &lock, None, &adapters).unwrap();
    assert_eq!(opened.capabilities, narrowed);
    let err = opened.app.delete(&created.key).unwrap_err();
    assert!(
        err.to_string().contains("does not support") || err.to_string().contains("delete"),
        "{err}"
    );
    drop(opened);
    drop(lock);

    let ob = Outbox::open(home.path()).unwrap();
    let target = outbox::target_for_registry(&reg, &project, &adapters).unwrap();
    let forced = ob.enqueue(&target, TaskChange::delete(created)).unwrap();
    let step =
        outbox::sync_project_with_adapters(&ob, &target, Timestamp::UNIX_EPOCH, &adapters, QUIET)
            .unwrap();
    assert_eq!(step, SyncStep::Progress);
    assert_eq!(ob.problems().unwrap().len(), 1);
    assert_eq!(state.writes_for("acct-alice"), 1);
    ob.resolve(&forced, ProblemResolution::Drop).unwrap();
}

#[test]
fn cadet_and_fixture_adapters_coexist_through_one_registry() {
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
            "/projects/alpha/config" => {
                MockResponse::json(&sample_config_dto("Alpha", "FIX", "acct-1"))
            }
            p if p.starts_with("/projects/alpha/tasks") => MockResponse::json(&FixtureTasksPage {
                account_id: Some("acct-1".into()),
                mode: "snapshot".into(),
                tasks: vec![sample_task_dto("ext-1", "External item", "todo", None, &[])],
                deleted_ids: Vec::new(),
                next_cursor: None,
                checkpoint: Some("t-1".into()),
                partial_reason: None,
            }),
            _ => MockResponse::status(404, "not found"),
        }
    });

    let client_home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(client_home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::with_fixture();

    let checked_cadet = check_source_with_adapters(
        &reg,
        "studio",
        cadet_source(&cadet_srv.url),
        Some(CADET_TOKEN.into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    assert!(checked_cadet.server_version().is_some());
    assert_eq!(
        checked_cadet.listed_projects()[0].storage,
        Some(cadet_sources::StorageKind::Sqlite)
    );
    save_source(&mut reg, &checked_cadet, 1_000).unwrap();

    let checked_fixture = check_source_with_adapters(
        &reg,
        "readonly",
        fixture_source(&fixture_srv.url, Some("acct-1")),
        Some(FIXTURE_TOKEN.into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    assert_eq!(checked_fixture.server_version(), None);
    assert_eq!(checked_fixture.listed_projects()[0].storage, None);
    save_source(&mut reg, &checked_fixture, 1_000).unwrap();

    let results = refresh_sources_with_adapters(&reg, 2_000, &adapters, QUIET);
    assert!(results.iter().all(|(_, res)| res.is_ok()), "{results:?}");

    let known = known_sources_with_adapters(&reg, &adapters).unwrap();
    let known_cadet = known.iter().find(|s| s.name == "studio").unwrap();
    assert!(known_cadet.server_version.is_some());
    assert_eq!(
        known_cadet.projects[0].storage,
        Some(cadet_sources::StorageKind::Sqlite)
    );
    let known_fixture = known.iter().find(|s| s.name == "readonly").unwrap();
    assert_eq!(known_fixture.server_version, None);
    assert_eq!(known_fixture.projects[0].storage, None);

    let cadet_proj = reg.source_project("studio", "work").unwrap();
    let fixture_proj = reg.source_project("readonly", "alpha").unwrap();
    assert_eq!(
        project_capabilities_with_adapters(&reg, &cadet_proj, &adapters).unwrap(),
        SourceCapabilities::full()
    );
    assert_eq!(
        project_capabilities_with_adapters(&reg, &fixture_proj, &adapters).unwrap(),
        SourceCapabilities::read_only()
    );

    let lock = reg.lock_tasks(&cadet_proj, |_| {}).unwrap();
    let opened_cadet =
        open_project_with_adapters(&reg, &cadet_proj, &lock, None, &adapters).unwrap();
    opened_cadet.app.reconcile(2_100).unwrap();
    assert_eq!(
        opened_cadet
            .remote
            .as_ref()
            .and_then(cadet_sources::RemoteMetadata::server_storage),
        Some(cadet_sources::StorageKind::Sqlite)
    );
    let created = opened_cadet.app.add("Cadet task").unwrap();
    assert_eq!(created.title, "Cadet task");
    drop(opened_cadet);
    drop(lock);

    let lock = reg.lock_tasks(&fixture_proj, |_| {}).unwrap();
    let opened_fixture =
        open_project_with_adapters(&reg, &fixture_proj, &lock, None, &adapters).unwrap();
    opened_fixture.app.reconcile(2_200).unwrap();
    assert_eq!(
        opened_fixture
            .remote
            .as_ref()
            .and_then(cadet_sources::RemoteMetadata::server_storage),
        None
    );
    let listed = opened_fixture.app.cached_list().unwrap();
    assert_eq!(listed.tasks.len(), 1);
    assert_eq!(listed.tasks[0].title, "External item");
    fixture_srv.clear_requests();
    let fixture_key = listed.tasks[0].key.clone();
    let fixture_uid = TaskUid::parse(&listed.tasks[0].uid).unwrap();
    let stored_link = DependencyLink::source("readonly", fixture_uid.clone()).canonical();
    assert_app_unsupported(opened_fixture.app.add("Blocked"), Capability::Create);
    assert_app_unsupported(
        opened_fixture
            .app
            .change_dependency(&fixture_key, fixture_uid.as_str(), true),
        Capability::ChangeDependencies,
    );
    assert_app_unsupported(
        opened_fixture
            .app
            .change_dependency(&fixture_key, &stored_link, false),
        Capability::ChangeDependencies,
    );
    assert_app_unsupported(
        opened_fixture
            .app
            .remove_dependency_by_uid(&fixture_key, fixture_uid.as_str()),
        Capability::ChangeDependencies,
    );
    assert_eq!(fixture_srv.request_count(), 0);
}

fn assert_app_unsupported<T>(res: Result<T, AppError>, expected: Capability) {
    match res {
        Err(AppError::Backend(BackendError::Unsupported { capability })) => {
            assert_eq!(capability, expected.label());
        }
        Err(other) => panic!("expected Unsupported({expected:?}), got Err({other:?})"),
        Ok(_) => panic!("expected Unsupported({expected:?}), got Ok(_)"),
    }
}

#[test]
fn source_binding_key_is_unambiguous_and_distinguishes_sharing_and_account_modes() {
    use cadet_sources::{AccountBinding, SourceBinding};

    let a = SourceBinding {
        source: "s1".into(),
        provider: "fixture".into(),
        endpoint: "http://a:b".into(),
        account: AccountBinding::Explicit("c".into()),
    };
    let b = SourceBinding {
        source: "s1".into(),
        provider: "fixture".into(),
        endpoint: "http://a".into(),
        account: AccountBinding::Explicit("b:c".into()),
    };
    assert_ne!(a.key(), b.key());
    assert_ne!(a.scoped_key(), b.scoped_key());

    let legacy = SourceBinding {
        source: "studio".into(),
        provider: "cadet".into(),
        endpoint: "https://example.invalid".into(),
        account: AccountBinding::LegacyEndpoint,
    };
    let explicit_legacy_name = SourceBinding {
        account: AccountBinding::Explicit("legacy".into()),
        ..legacy.clone()
    };
    assert_ne!(legacy.key(), explicit_legacy_name.key());
    assert_ne!(legacy.scoped_key(), explicit_legacy_name.scoped_key());

    let alias = SourceBinding {
        source: "studio-alias".into(),
        ..explicit_legacy_name.clone()
    };
    assert_eq!(explicit_legacy_name.key(), alias.key());
    assert_ne!(explicit_legacy_name.scoped_key(), alias.scoped_key());

    let legacy_outbox = legacy.outbox_project("work").unwrap();
    let explicit_outbox = explicit_legacy_name.outbox_project("work").unwrap();
    assert!(legacy_outbox.is_legacy_endpoint());
    assert!(!explicit_outbox.is_legacy_endpoint());
    assert_ne!(legacy_outbox, explicit_outbox);

    let https_default = SourceBinding {
        endpoint: "https://example.invalid:443".into(),
        ..explicit_legacy_name.clone()
    };
    assert_eq!(https_default.key(), explicit_legacy_name.key());
    let http_plain = SourceBinding {
        endpoint: "http://example.invalid".into(),
        ..explicit_legacy_name.clone()
    };
    let http_default = SourceBinding {
        endpoint: "http://example.invalid:80".into(),
        ..explicit_legacy_name.clone()
    };
    assert_eq!(http_plain.key(), http_default.key());
    let grpc_plain = SourceBinding {
        endpoint: "grpc://example.invalid".into(),
        ..explicit_legacy_name.clone()
    };
    let grpc_80 = SourceBinding {
        endpoint: "grpc://example.invalid:80".into(),
        ..explicit_legacy_name.clone()
    };
    let grpc_443 = SourceBinding {
        endpoint: "grpc://example.invalid:443".into(),
        ..explicit_legacy_name.clone()
    };
    assert_ne!(grpc_plain.key(), grpc_80.key());
    assert_ne!(grpc_plain.key(), grpc_443.key());
}

#[test]
fn scoped_capabilities_backend_put_and_allocate_enforce_create_transfer_and_edit_caps() {
    let setup = |caps: SourceCapabilities| {
        let state = MultiAccountState::new();
        let mut adapters = AdapterRegistry::default();
        adapters.register(Arc::new(PartialWritableAdapter {
            state: Arc::clone(&state),
            caps: SourceCapabilities::full(),
        }));
        let home = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
        let url = "https://scoped.example";
        let cfg = SourceConfig {
            kind: "multi".into(),
            url: Some(url.into()),
            account: None,
            projects: None,
            exclude: Vec::new(),
            token_env: None,
            renames: BTreeMap::new(),
        };
        let checked = check_source_with_adapters(
            &reg,
            "acme",
            cfg,
            Some("tok-alice".into()),
            false,
            &adapters,
            QUIET,
        )
        .unwrap();
        save_source(&mut reg, &checked, 1_000).unwrap();
        let index = SqliteIndex::open(&reg.index_path()).unwrap();
        index
            .record_discovery(cadet_store_sqlite::DiscoveryRecord {
                source: "acme",
                provider: "multi",
                url,
                account_id: Some("acct-alice"),
                server_version: None,
                capabilities: SourceCapabilities::full(),
                completeness: cadet_store_sqlite::SavedListingCompleteness::Complete,
                checkpoint: Some(b"c1"),
                projects: &[cadet_store_sqlite::DiscoveredProjectRecord {
                    id: "work".into(),
                    storage: None,
                    status: cadet_store_sqlite::SavedProjectStatus::Listed,
                    provider_id: Some("work".into()),
                    display_name: Some("Work".into()),
                    capabilities: caps,
                }],
                now_ms: 1_100,
            })
            .unwrap();
        let project = reg.source_project("acme", "work").unwrap();
        let remote = open_remote_with_adapters(&reg, &project, &adapters).unwrap();
        (home, state, remote)
    };
    let make_task = |n: u32| Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("WRK", n),
        title: format!("Task {n}"),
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
    let transfer_opts = cadet_core::PutOptions {
        transfer_from: Some("other/OTH-1".into()),
        ..Default::default()
    };

    let (_home, state, remote) = setup(SourceCapabilities {
        create: true,
        ..SourceCapabilities::read_only()
    });
    assert!(remote.backend.allocate_key_number("WRK".into()).is_ok());
    assert!(remote.backend.reserve_next_key_number(0).is_ok());
    assert!(matches!(
        remote.backend.adopt_reserving_key(
            "note.md".into(),
            TaskUid::generate(),
            "WRK".into(),
            0,
            Timestamp::UNIX_EPOCH,
            None,
        ),
        Err(BackendError::Unsupported { .. })
    ));
    let rev = remote
        .backend
        .put(make_task(1), None, cadet_core::PutOptions::default())
        .unwrap();
    assert_eq!(state.writes_for("acct-alice"), 1);
    assert!(matches!(
        remote
            .backend
            .put(make_task(1), Some(rev), cadet_core::PutOptions::default()),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        remote
            .backend
            .put(make_task(2), None, transfer_opts.clone()),
        Err(BackendError::Unsupported { .. })
    ));
    assert_eq!(state.writes_for("acct-alice"), 1);

    let (_home, state, remote) = setup(SourceCapabilities {
        edit: true,
        ..SourceCapabilities::read_only()
    });
    assert!(matches!(
        remote.backend.allocate_key_number("WRK".into()),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        remote.backend.reserve_next_key_number(0),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        remote
            .backend
            .put(make_task(1), None, cadet_core::PutOptions::default()),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        remote
            .backend
            .put(make_task(1), None, transfer_opts.clone()),
        Err(BackendError::Unsupported { .. })
    ));
    let dummy_rev = cadet_core::Revision::from_raw("r1");
    assert!(matches!(
        remote.backend.put(
            make_task(1),
            Some(dummy_rev.clone()),
            cadet_core::PutOptions {
                operation: cadet_core::WriteOperation::Claim,
                ..Default::default()
            }
        ),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        remote.backend.put(
            make_task(1),
            Some(dummy_rev.clone()),
            cadet_core::PutOptions {
                operation: cadet_core::WriteOperation::MoveUnchecked,
                ..Default::default()
            }
        ),
        Err(BackendError::Unsupported { .. })
    ));
    assert_eq!(state.writes_for("acct-alice"), 0);
    remote
        .backend
        .put(
            make_task(1),
            Some(dummy_rev),
            cadet_core::PutOptions::default(),
        )
        .unwrap();
    assert_eq!(state.writes_for("acct-alice"), 1);

    let (_home, state, remote) = setup(SourceCapabilities {
        transfer_in: true,
        ..SourceCapabilities::read_only()
    });
    assert!(remote.backend.allocate_key_number("WRK".into()).is_ok());
    assert!(remote.backend.reserve_next_key_number(0).is_ok());
    assert!(matches!(
        remote.backend.adopt_reserving_key(
            "note.md".into(),
            TaskUid::generate(),
            "WRK".into(),
            0,
            Timestamp::UNIX_EPOCH,
            None,
        ),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        remote
            .backend
            .put(make_task(1), None, cadet_core::PutOptions::default()),
        Err(BackendError::Unsupported { .. })
    ));
    remote
        .backend
        .put(make_task(1), None, transfer_opts)
        .unwrap();
    assert_eq!(state.writes_for("acct-alice"), 1);

    let (_home, ro_state, ro_remote) = setup(SourceCapabilities::read_only());
    assert!(matches!(
        ro_remote.backend.persist_high_water(1),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        ro_remote.backend.reserve_next_key_number(0),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        ro_remote.backend.adopt_reserving_key(
            "note.md".into(),
            TaskUid::generate(),
            "WRK".into(),
            0,
            Timestamp::UNIX_EPOCH,
            None,
        ),
        Err(BackendError::Unsupported { .. })
    ));
    assert_eq!(ro_state.writes_for("acct-alice"), 0);
}

#[test]
fn identity_preserves_account_wide_uid_across_project_moves_isolates_project_scoped_and_accounts_and_requires_index()
 {
    use cadet_sources::{ProviderTaskId, ProviderTaskRecord, map_provider_tasks};

    let err = map_provider_tasks(None, "binding", "alpha", "FIX", Vec::new()).unwrap_err();
    assert!(err.to_string().contains("index path"), "{err}");

    let moved = Arc::new(Mutex::new(false));
    let active_account = Arc::new(Mutex::new("acct-1".to_string()));
    let reverse_order = Arc::new(Mutex::new(false));
    let moved_srv = Arc::clone(&moved);
    let acct_srv = Arc::clone(&active_account);
    let rev_srv = Arc::clone(&reverse_order);

    let server = MockFixtureServer::start(move |_method, path, token| {
        if token != Some(FIXTURE_TOKEN) {
            return MockResponse::status(401, "bad token");
        }
        let acct = acct_srv.lock().unwrap().clone();
        if path == "/whoami" {
            return MockResponse::json(&FixtureWhoami {
                account_id: Some(acct),
            });
        }
        match path {
            p if p == "/projects" || p.starts_with("/projects?") => {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some(acct),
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
            "/projects/alpha/config" => {
                MockResponse::json(&sample_config_dto("Alpha", "ALP", &acct))
            }
            "/projects/beta/config" => MockResponse::json(&sample_config_dto("Beta", "BET", &acct)),
            p if p.starts_with("/projects/alpha/tasks") => {
                let mut tasks = vec![FixtureTaskDto {
                    id_scope: Some("project".into()),
                    ..sample_task_dto("1", "Scoped in Alpha", "todo", None, &[])
                }];
                if !*moved_srv.lock().unwrap() {
                    tasks.push(FixtureTaskDto {
                        id_scope: Some("account".into()),
                        ..sample_task_dto("moved-1", "Moving task", "todo", None, &[])
                    });
                }
                if *rev_srv.lock().unwrap() {
                    tasks.reverse();
                }
                MockResponse::json(&FixtureTasksPage {
                    account_id: Some(acct),
                    mode: "snapshot".into(),
                    tasks,
                    deleted_ids: Vec::new(),
                    next_cursor: None,
                    checkpoint: Some("a-1".into()),
                    partial_reason: None,
                })
            }
            p if p.starts_with("/projects/beta/tasks") => {
                let mut tasks = vec![FixtureTaskDto {
                    id_scope: Some("project".into()),
                    ..sample_task_dto("1", "Scoped in Beta", "todo", None, &[])
                }];
                if *moved_srv.lock().unwrap() {
                    tasks.push(FixtureTaskDto {
                        id_scope: Some("account".into()),
                        ..sample_task_dto("moved-1", "Moving task", "todo", None, &[])
                    });
                }
                MockResponse::json(&FixtureTasksPage {
                    account_id: Some(acct),
                    mode: "snapshot".into(),
                    tasks,
                    deleted_ids: Vec::new(),
                    next_cursor: None,
                    checkpoint: Some("b-1".into()),
                    partial_reason: None,
                })
            }
            _ => MockResponse::status(404, "not found"),
        }
    });

    let home1 = tempfile::tempdir().unwrap();
    let mut reg1 = Registry::load_from(home1.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::with_fixture();
    let checked = check_source_with_adapters(
        &reg1,
        "ext",
        fixture_source(&server.url, Some("acct-1")),
        Some(FIXTURE_TOKEN.into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg1, &checked, 1_000).unwrap();

    let alpha = reg1.source_project("ext", "alpha").unwrap();
    let beta = reg1.source_project("ext", "beta").unwrap();
    let read_project = |reg: &Registry, project: &Project| {
        let lock = reg.lock_tasks(project, |_| {}).unwrap();
        let opened = open_project_with_adapters(reg, project, &lock, None, &adapters).unwrap();
        opened.app.reconcile(2_000).unwrap();
        opened.app.cached_list().unwrap().tasks
    };

    let alpha_before = read_project(&reg1, &alpha);
    let beta_before = read_project(&reg1, &beta);
    let moved_in_alpha = alpha_before
        .iter()
        .find(|t| t.title == "Moving task")
        .unwrap()
        .clone();
    let scoped_alpha = alpha_before
        .iter()
        .find(|t| t.title == "Scoped in Alpha")
        .unwrap()
        .clone();
    let scoped_beta = beta_before
        .iter()
        .find(|t| t.title == "Scoped in Beta")
        .unwrap()
        .clone();
    // Equal project-scoped provider IDs ("1") in different projects get distinct TaskUids.
    assert_ne!(scoped_alpha.uid, scoped_beta.uid);

    // Moving the account-wide task from alpha to beta preserves its TaskUid while using beta's display key.
    *moved.lock().unwrap() = true;
    let beta_after = read_project(&reg1, &beta);
    let moved_in_beta = beta_after
        .iter()
        .find(|t| t.title == "Moving task")
        .unwrap();
    assert_eq!(moved_in_alpha.uid, moved_in_beta.uid);
    assert_eq!(moved_in_alpha.key.prefix, "ALP");
    assert_eq!(moved_in_beta.key.prefix, "BET");

    // Initial key allocation is deterministic regardless of enumeration order.
    *moved.lock().unwrap() = false;
    *reverse_order.lock().unwrap() = true;
    let home_rev = tempfile::tempdir().unwrap();
    let mut reg_rev = Registry::load_from(home_rev.path().to_path_buf()).unwrap();
    let checked_rev = check_source_with_adapters(
        &reg_rev,
        "ext",
        fixture_source(&server.url, Some("acct-1")),
        Some(FIXTURE_TOKEN.into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg_rev, &checked_rev, 1_000).unwrap();
    let alpha_rev = read_project(&reg_rev, &reg_rev.source_project("ext", "alpha").unwrap());
    let keys_normal: BTreeMap<_, _> = alpha_before
        .iter()
        .map(|t| (t.uid.clone(), t.key.clone()))
        .collect();
    let keys_reversed: BTreeMap<_, _> = alpha_rev
        .iter()
        .map(|t| (t.uid.clone(), t.key.clone()))
        .collect();
    assert_eq!(keys_normal, keys_reversed);

    // Switching to another account isolates BOTH AccountWide and ProjectScoped TaskUids.
    *active_account.lock().unwrap() = "acct-2".into();
    let home2 = tempfile::tempdir().unwrap();
    let mut reg2 = Registry::load_from(home2.path().to_path_buf()).unwrap();
    let checked2 = check_source_with_adapters(
        &reg2,
        "ext",
        fixture_source(&server.url, Some("acct-2")),
        Some(FIXTURE_TOKEN.into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg2, &checked2, 1_000).unwrap();
    let alpha_acct2 = read_project(&reg2, &reg2.source_project("ext", "alpha").unwrap());
    let moved_acct2 = alpha_acct2
        .iter()
        .find(|t| t.title == "Moving task")
        .unwrap();
    let scoped_acct2 = alpha_acct2
        .iter()
        .find(|t| t.title == "Scoped in Alpha")
        .unwrap();
    assert_ne!(moved_in_alpha.uid, moved_acct2.uid);
    assert_ne!(scoped_alpha.uid, scoped_acct2.uid);

    // Relationship targets respect explicit ProviderTaskId scopes as well.
    let index_path = home2.path().join("rel-index.db");
    let mapped = map_provider_tasks(
        Some(&index_path),
        "v1:7=account:7=fixture",
        "alpha",
        "REL",
        vec![
            ProviderTaskRecord {
                id: ProviderTaskId::account_wide("a-parent"),
                title: "Account parent".into(),
                state: "todo".into(),
                created: Timestamp::UNIX_EPOCH,
                updated: Timestamp::UNIX_EPOCH,
                due: None,
                priority: Priority::Normal,
                tags: Vec::new(),
                parent_id: None,
                depends_on: Vec::new(),
                fields: BTreeMap::new(),
                body: String::new(),
            },
            ProviderTaskRecord {
                id: ProviderTaskId::project_scoped("alpha", "p-child"),
                title: "Scoped child".into(),
                state: "todo".into(),
                created: Timestamp::UNIX_EPOCH,
                updated: Timestamp::UNIX_EPOCH,
                due: None,
                priority: Priority::Normal,
                tags: Vec::new(),
                parent_id: Some(ProviderTaskId::account_wide("a-parent")),
                depends_on: vec![ProviderTaskId::account_wide("a-parent")],
                fields: BTreeMap::new(),
                body: String::new(),
            },
        ],
    )
    .unwrap();
    assert_eq!(mapped[1].parent, Some(mapped[0].uid.clone()));
    assert_eq!(mapped[1].depends_on, vec![mapped[0].uid.as_str()]);
}

#[test]
fn legacy_outbox_entries_never_replay_after_account_identity_is_enabled() {
    struct OptionalAccountAdapter {
        state: Arc<MultiAccountState>,
    }

    impl SourceAdapter for OptionalAccountAdapter {
        fn descriptor(&self) -> AdapterDescriptor {
            AdapterDescriptor {
                kind: "cadet".into(),
                label: "Cadet optional-account test".into(),
                requires_url: true,
                default_url: None,
                requires_explicit_account: false,
                capabilities: SourceCapabilities::full(),
            }
        }

        fn validate_config(&self, _name: &str, _config: &SourceConfig) -> Result<(), SourceError> {
            Ok(())
        }

        fn connect(
            &self,
            ctx: ConnectContext<'_>,
            _warn: &dyn Fn(&str),
        ) -> Result<Arc<dyn SourceConnection>, SourceError> {
            Ok(Arc::new(OptionalAccountConnection {
                endpoint: ctx.config.endpoint().to_string(),
                state: Arc::clone(&self.state),
            }))
        }
    }

    struct OptionalAccountConnection {
        endpoint: String,
        state: Arc<MultiAccountState>,
    }

    impl SourceConnection for OptionalAccountConnection {
        fn kind(&self) -> &str {
            "cadet"
        }

        fn endpoint(&self) -> &str {
            &self.endpoint
        }

        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::full()
        }

        fn account_id(&self) -> Result<Option<String>, SourceError> {
            Ok(self
                .state
                .live_account_override
                .lock()
                .unwrap()
                .clone()
                .flatten())
        }

        fn discover(&self, _checkpoint: Option<&[u8]>) -> Result<SourceDiscovery, SourceError> {
            Ok(SourceDiscovery {
                account: self.account_id()?,
                server_version: None,
                projects: vec![DiscoveredProject {
                    id: "work".into(),
                    provider_id: "work".into(),
                    display_name: Some("Work".into()),
                    storage: None,
                    access: ProjectAccess::Listed,
                    capabilities: SourceCapabilities::full(),
                }],
                completeness: ListingCompleteness::Complete,
                checkpoint: Some(b"c1".to_vec()),
                capabilities: SourceCapabilities::full(),
                is_stored: false,
            })
        }

        fn open_project(
            &self,
            _project_id: &str,
            options: OpenProjectOptions,
        ) -> Result<Box<dyn SourceBackend>, SourceError> {
            let account = self.account_id()?.unwrap_or_else(|| "legacy".to_string());
            Ok(Box::new(PartialWritableBackend {
                account,
                binding_key: options.source_binding_key.unwrap_or_default(),
                state: Arc::clone(&self.state),
                caps: SourceCapabilities::full(),
            }))
        }
    }

    let state = MultiAccountState::new();
    let mut adapters = AdapterRegistry::empty();
    adapters.register(Arc::new(OptionalAccountAdapter {
        state: Arc::clone(&state),
    }));

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let url = "https://cadet.example";
    let checked = check_source_with_adapters(
        &reg,
        "studio",
        cadet_source(url),
        Some("tok-legacy".into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();

    let project = reg.source_project("studio", "work").unwrap();
    let legacy_target = outbox::target_for_registry(&reg, &project, &adapters).unwrap();
    assert!(legacy_target.is_legacy_endpoint());
    let ob = Outbox::open(home.path()).unwrap();
    let task = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("WRK", 0),
        title: "Legacy queued task".into(),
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
    outbox::enqueue_with_adapters(&ob, &reg, &project, TaskChange::create(task), &adapters)
        .unwrap();

    // Server enables explicit account identity without refreshing the local index first.
    *state.live_account_override.lock().unwrap() = Some(Some("acct-alice".into()));
    let step = outbox::sync_project_with_adapters(
        &ob,
        &legacy_target,
        Timestamp::UNIX_EPOCH,
        &adapters,
        QUIET,
    )
    .unwrap();
    assert_eq!(step, SyncStep::Progress);
    let problems = ob.problems().unwrap();
    assert_eq!(problems.len(), 1);
    assert!(
        problems[0].reason.contains("different account"),
        "{}",
        problems[0].reason
    );
    assert_eq!(state.writes_for("acct-alice"), 0);
    assert_eq!(state.writes_for("legacy"), 0);
}

#[test]
fn provider_or_account_token_mismatch_fails_before_any_http_request() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let requests = Arc::new(AtomicUsize::new(0));
    let req_srv = Arc::clone(&requests);
    let server = MockFixtureServer::start(move |_method, path, token| {
        req_srv.fetch_add(1, Ordering::SeqCst);
        let acct = match token {
            Some("tok-bob") => "acct-bob",
            _ => "acct-alice",
        };
        if path == "/whoami" {
            return MockResponse::json(&FixtureWhoami {
                account_id: Some(acct.into()),
            });
        }
        if path == "/projects" || path.starts_with("/projects?") {
            return MockResponse::json(&FixtureProjectsPage {
                account_id: Some(acct.into()),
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
            });
        }
        MockResponse::status(404, "not found")
    });

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::with_fixture();

    let checked = check_source_with_adapters(
        &reg,
        "ext",
        fixture_source(&server.url, None),
        Some("tok-alice".into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();

    let before = requests.load(Ordering::SeqCst);
    assert!(before > 0);

    let err_recheck_acct = check_source_with_adapters(
        &reg,
        "ext",
        fixture_source(&server.url, Some("acct-bob")),
        None,
        true,
        &adapters,
        QUIET,
    )
    .err()
    .expect("reusing alice token for bob must fail before connecting");
    assert!(
        matches!(err_recheck_acct, SourceError::NoToken(_)),
        "{err_recheck_acct}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), before);

    let err_recheck_provider = check_source_with_adapters(
        &reg,
        "ext",
        SourceConfig::cadet(&server.url),
        None,
        true,
        &adapters,
        QUIET,
    )
    .err()
    .expect("reusing fixture token for cadet source must fail before connecting");
    assert!(
        matches!(err_recheck_provider, SourceError::NoToken(_)),
        "{err_recheck_provider}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), before);

    std::fs::remove_file(reg.index_path()).unwrap();
    let _recreated = SqliteIndex::open(&reg.index_path()).unwrap();
    credentials::save_source_token_for_binding(
        home.path(),
        "ext",
        "fixture",
        &server.url,
        Some("acct-alice"),
        "tok-bob",
    )
    .unwrap();
    let err_after_cache_wipe = refresh_source_with_adapters(&reg, "ext", 2_000, &adapters, QUIET)
        .expect_err(
            "stored token bound_account must reject live account flip even after index wipe",
        );
    assert!(
        matches!(err_after_cache_wipe, SourceError::AccountMismatch(_)),
        "{err_after_cache_wipe}"
    );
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
fn legacy_empty_capabilities_fail_closed_offline_and_for_corrupt_or_blocked_projects() {
    let server_home = tempfile::tempdir().unwrap();
    create_local_db_project(server_home.path(), "work", "WRK");
    let cadet_srv = CadetTestServer::start(server_home.path());

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::default();
    let checked = check_source_with_adapters(
        &reg,
        "studio",
        SourceConfig::cadet(&cadet_srv.url),
        Some(CADET_TOKEN.into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();
    let project = reg.source_project("studio", "work").unwrap();

    simulate_legacy_empty_capabilities_refresh(&reg.index_path(), "studio", &cadet_srv.url, "work");

    assert_eq!(
        project_capabilities_with_adapters(&reg, &project, &adapters).unwrap(),
        SourceCapabilities::read_only()
    );
    let known = known_sources_with_adapters(&reg, &adapters).unwrap();
    assert_eq!(known[0].capabilities, SourceCapabilities::read_only());
    assert_eq!(
        known[0].projects[0].capabilities,
        SourceCapabilities::read_only()
    );

    let ob = Outbox::open(home.path()).unwrap();
    let task = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("WRK", 0),
        title: "Offline queued task".into(),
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
    assert!(
        outbox::enqueue_with_adapters(&ob, &reg, &project, TaskChange::create(task), &adapters)
            .is_err()
    );

    {
        let conn = rusqlite::Connection::open(reg.index_path()).unwrap();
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
    let corrupt_err =
        require_project_capability_with_adapters(&reg, &project, Capability::Create, &adapters)
            .unwrap_err();
    assert!(
        matches!(corrupt_err, SourceError::Unsupported(_)),
        "{corrupt_err}"
    );

    simulate_legacy_empty_capabilities_refresh(&reg.index_path(), "studio", &cadet_srv.url, "work");
    {
        let conn = rusqlite::Connection::open(reg.index_path()).unwrap();
        conn.execute(
            "UPDATE source_projects SET status = 'lost_access' WHERE source = 'studio' AND project = 'work'",
            [],
        )
        .unwrap();
    }
    let lost_err =
        require_project_capability_with_adapters(&reg, &project, Capability::Create, &adapters)
            .unwrap_err();
    assert!(matches!(lost_err, SourceError::AccessLost(_)), "{lost_err}");

    {
        let conn = rusqlite::Connection::open(reg.index_path()).unwrap();
        conn.execute(
            "UPDATE source_projects SET status = 'deleted' WHERE source = 'studio' AND project = 'work'",
            [],
        )
        .unwrap();
    }
    let deleted_err =
        require_project_capability_with_adapters(&reg, &project, Capability::Create, &adapters)
            .unwrap_err();
    assert!(
        matches!(deleted_err, SourceError::ProjectDeleted(_)),
        "{deleted_err}"
    );

    simulate_legacy_empty_capabilities_refresh(&reg.index_path(), "studio", &cadet_srv.url, "work");
    drop(cadet_srv);

    let offline_err =
        require_project_capability_with_adapters(&reg, &project, Capability::Create, &adapters)
            .unwrap_err();
    assert!(
        matches!(offline_err, SourceError::Unreachable(_)),
        "{offline_err}"
    );
    let create_err = cadet_sources::create_source_project_with_adapters(
        &reg,
        "studio",
        "offline",
        "[project]\nid = \"offline\"\nname = \"Offline\"\nprefix = \"OFF\"\n",
        false,
        &adapters,
        QUIET,
    )
    .expect_err("offline create must fail closed");
    assert!(
        matches!(create_err, SourceError::Unreachable(_)),
        "{create_err}"
    );
    assert_eq!(
        project_capabilities_with_adapters(&reg, &project, &adapters).unwrap(),
        SourceCapabilities::read_only()
    );
}

#[test]
fn legacy_empty_capabilities_recover_via_verified_listing_on_write_open_create_and_outbox_sync() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let server_home = tempfile::tempdir().unwrap();
    create_local_db_project(server_home.path(), "work", "WRK");
    let created_root = server_home.path().join("created");
    let cadet_srv = CadetTestServer::start_with_creation(server_home.path(), &created_root);

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::default();
    let checked = check_source_with_adapters(
        &reg,
        "studio",
        SourceConfig::cadet(&cadet_srv.url),
        Some(CADET_TOKEN.into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();
    let project = reg.source_project("studio", "work").unwrap();

    simulate_legacy_empty_capabilities_refresh(&reg.index_path(), "studio", &cadet_srv.url, "work");
    require_project_capability_with_adapters(&reg, &project, Capability::Create, &adapters)
        .unwrap();
    assert_eq!(
        project_capabilities_with_adapters(&reg, &project, &adapters).unwrap(),
        SourceCapabilities::full()
    );

    simulate_legacy_empty_capabilities_refresh(&reg.index_path(), "studio", &cadet_srv.url, "work");
    let lock = reg.lock_tasks(&project, |_| {}).unwrap();
    let opened = open_project_with_adapters(&reg, &project, &lock, None, &adapters).unwrap();
    assert_eq!(opened.capabilities, SourceCapabilities::full());
    let created = opened.app.add("Recovered via open").unwrap();
    assert_eq!(created.title, "Recovered via open");
    drop(opened);
    drop(lock);

    simulate_legacy_empty_capabilities_refresh(&reg.index_path(), "studio", &cadet_srv.url, "work");
    let created_proj = cadet_sources::create_source_project_with_adapters(
        &reg,
        "studio",
        "fresh",
        "[project]\nid = \"fresh\"\nname = \"Fresh\"\nprefix = \"FRS\"\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    assert_eq!(created_proj.id, "fresh");

    let ob = Outbox::open(home.path()).unwrap();
    let target = outbox::target_for_registry(&reg, &project, &adapters).unwrap();
    let queued_task = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("WRK", 0),
        title: "Recovered via outbox sync".into(),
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
    outbox::enqueue_with_adapters(
        &ob,
        &reg,
        &project,
        TaskChange::create(queued_task),
        &adapters,
    )
    .unwrap();

    simulate_legacy_empty_capabilities_refresh(&reg.index_path(), "studio", &cadet_srv.url, "work");
    for _ in 0..8 {
        if outbox::sync_project_with_adapters(&ob, &target, Timestamp::UNIX_EPOCH, &adapters, QUIET)
            .unwrap()
            == SyncStep::Idle
        {
            break;
        }
    }
    assert!(ob.problems().unwrap().is_empty());
    assert_eq!(
        project_capabilities_with_adapters(&reg, &project, &adapters).unwrap(),
        SourceCapabilities::full()
    );

    let fixture_requests = Arc::new(AtomicUsize::new(0));
    let req_srv = Arc::clone(&fixture_requests);
    let fixture_srv = MockFixtureServer::start(move |_method, path, _token| {
        req_srv.fetch_add(1, Ordering::SeqCst);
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
            _ => MockResponse::status(404, "not found"),
        }
    });
    let fixture_adapters = AdapterRegistry::with_fixture();
    let checked_fx = check_source_with_adapters(
        &reg,
        "ext",
        fixture_source(&fixture_srv.url, Some("acct-1")),
        Some(FIXTURE_TOKEN.into()),
        false,
        &fixture_adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked_fx, 1_500).unwrap();
    {
        let conn = rusqlite::Connection::open(reg.index_path()).unwrap();
        conn.execute(
            "UPDATE source_listings SET capabilities = '' WHERE source = 'ext'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE source_projects SET capabilities = '' WHERE source = 'ext'",
            [],
        )
        .unwrap();
    }
    let fx_project = reg.source_project("ext", "alpha").unwrap();
    let before_fx = fixture_requests.load(Ordering::SeqCst);
    assert!(matches!(
        require_project_capability_with_adapters(
            &reg,
            &fx_project,
            Capability::Create,
            &fixture_adapters,
        ),
        Err(SourceError::Unsupported(_))
    ));
    assert!(matches!(
        cadet_sources::create_source_project_with_adapters(
            &reg,
            "ext",
            "blocked",
            "[project]\nid = \"blocked\"\nname = \"Blocked\"\nprefix = \"BLK\"\n",
            false,
            &fixture_adapters,
            QUIET,
        ),
        Err(SourceError::Unsupported(_))
    ));
    assert_eq!(fixture_requests.load(Ordering::SeqCst), before_fx);
}

#[test]
fn hand_edited_explicit_account_source_without_account_fails_closed_until_bound() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let requests = Arc::new(AtomicUsize::new(0));
    let req_srv = Arc::clone(&requests);
    let server = MockFixtureServer::start(move |_method, path, token| {
        req_srv.fetch_add(1, Ordering::SeqCst);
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
            "/projects/alpha/config" => {
                MockResponse::json(&sample_config_dto("Alpha", "FIX", "acct-1"))
            }
            p if p == "/projects/alpha/tasks" || p.starts_with("/projects/alpha/tasks?") => {
                MockResponse::json(&FixtureTasksPage {
                    account_id: Some("acct-1".into()),
                    mode: "snapshot".into(),
                    tasks: vec![FixtureTaskDto {
                        provider_id: "item-1".into(),
                        id_scope: None,
                        title: "Read-only fixture task".into(),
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
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::with_fixture();

    reg.update(|reg| reg.put_source("ext", &fixture_source(&server.url, None), false))
        .unwrap();
    let project = reg.source_project("ext", "alpha").unwrap();

    assert_eq!(
        adapters.capabilities_for(&fixture_source(&server.url, None)),
        SourceCapabilities::read_only()
    );
    let known = known_sources_with_adapters(&reg, &adapters).unwrap();
    assert!(
        known[0]
            .config
            .as_ref()
            .unwrap_err()
            .contains("requires `account` in config.toml")
    );
    assert!(matches!(
        refresh_source_with_adapters(&reg, "ext", 1_000, &adapters, QUIET),
        Err(SourceError::Config(_))
    ));
    assert!(matches!(
        open_remote_with_adapters(&reg, &project, &adapters),
        Err(SourceError::Config(_))
    ));
    assert!(matches!(
        project_capabilities_with_adapters(&reg, &project, &adapters),
        Err(SourceError::Config(_))
    ));
    assert!(outbox::target_for_registry(&reg, &project, &adapters).is_err());
    assert_eq!(requests.load(Ordering::SeqCst), 0);

    cadet_sources::replace_source_token_with_adapters(
        &mut reg,
        "ext",
        FIXTURE_TOKEN.into(),
        2_000,
        &adapters,
        QUIET,
    )
    .unwrap();
    assert_eq!(
        reg.source("ext").unwrap().account.as_deref(),
        Some("acct-1")
    );
    let known_after = known_sources_with_adapters(&reg, &adapters).unwrap();
    assert!(known_after[0].config.is_ok());
    assert_eq!(known_after[0].projects.len(), 1);

    let lock = reg.lock_tasks(&project, |_| {}).unwrap();
    let opened = open_project_with_adapters(&reg, &project, &lock, None, &adapters).unwrap();
    opened.app.reconcile(2_500).unwrap();
    assert_eq!(opened.app.list(true).unwrap().len(), 1);
    drop(opened);
    drop(lock);

    {
        let conn = rusqlite::Connection::open(reg.index_path()).unwrap();
        let before_keys: i64 = conn
            .query_row("SELECT COUNT(*) FROM source_task_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before_keys, 1);
    }

    reg.update(|reg| reg.put_source("ext", &fixture_source(&server.url, None), true))
        .unwrap();
    cadet_sources::remove_source(&mut reg, "ext", |_, _| {}).unwrap();
    let conn = rusqlite::Connection::open(reg.index_path()).unwrap();
    let remaining_keys: i64 = conn
        .query_row("SELECT COUNT(*) FROM source_task_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining_keys, 0);
}

#[test]
fn unlisted_legacy_project_normalizes_empty_capabilities_on_complete_refresh() {
    let server_home = tempfile::tempdir().unwrap();
    create_local_db_project(server_home.path(), "work", "WRK");
    let cadet_srv = CadetTestServer::start(server_home.path());

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::default();
    let checked = check_source_with_adapters(
        &reg,
        "studio",
        SourceConfig::cadet(&cadet_srv.url),
        Some(CADET_TOKEN.into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();

    simulate_legacy_empty_capabilities_refresh(&reg.index_path(), "studio", &cadet_srv.url, "work");
    {
        let conn = rusqlite::Connection::open(reg.index_path()).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO source_projects (source, project, listed, storage)
             VALUES ('studio', 'retired', 1, 'sqlite')",
            [],
        )
        .unwrap();
    }

    refresh_source_with_adapters(&reg, "studio", 2_000, &adapters, QUIET).unwrap();
    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    assert!(
        !index
            .has_empty_capabilities_for_binding(
                "studio",
                "cadet",
                &cadet_srv.url,
                None,
                Some("retired"),
            )
            .unwrap()
    );
    let retired = reg.source_project("studio", "retired").unwrap();
    assert_eq!(
        project_capabilities_with_adapters(&reg, &retired, &adapters).unwrap(),
        SourceCapabilities::read_only()
    );
}

#[test]
fn fixture_delta_without_checkpoint_is_partial_and_page_two_auth_error_fails_closed() {
    let fail_projects_page_2 = Arc::new(Mutex::new(false));
    let fail_p2 = Arc::clone(&fail_projects_page_2);
    let server = MockFixtureServer::start(move |_method, path, _token| match path {
        "/whoami" => MockResponse::json(&FixtureWhoami {
            account_id: Some("acct-1".into()),
        }),
        "/projects" => MockResponse::json(&FixtureProjectsPage {
            account_id: Some("acct-1".into()),
            projects: vec![FixtureProjectItem {
                id: "alpha".into(),
                provider_id: "p-alpha".into(),
                name: Some("Alpha".into()),
                status: "listed".into(),
            }],
            next_cursor: Some("p2".into()),
            checkpoint: None,
            partial: false,
            partial_reason: None,
        }),
        "/projects?cursor=p2" => {
            if *fail_p2.lock().unwrap() {
                MockResponse::status(401, "expired")
            } else {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some("acct-1".into()),
                    projects: Vec::new(),
                    next_cursor: None,
                    checkpoint: Some("cp-1".into()),
                    partial: false,
                    partial_reason: None,
                })
            }
        }
        "/projects/alpha/config" => {
            MockResponse::json(&sample_config_dto("Alpha", "FIX", "acct-1"))
        }
        "/projects/alpha/tasks" => MockResponse::json(&FixtureTasksPage {
            account_id: Some("acct-1".into()),
            mode: "delta".into(),
            tasks: vec![FixtureTaskDto {
                provider_id: "item-1".into(),
                id_scope: None,
                title: "Delta without checkpoint".into(),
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
            checkpoint: None,
            partial_reason: None,
        }),
        _ => MockResponse::status(404, "not found"),
    });

    let home = tempfile::tempdir().unwrap();
    let reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::with_fixture();
    let cfg = fixture_source(&server.url, Some("acct-1"));
    let adapter = adapters.resolve("ext", &cfg).unwrap();
    let conn = adapter
        .connect(
            ConnectContext {
                registry: &reg,
                source_name: "ext",
                config: &cfg,
                token: credentials::Token::given(FIXTURE_TOKEN).unwrap(),
            },
            QUIET,
        )
        .unwrap();

    let backend = conn
        .open_project(
            "alpha",
            OpenProjectOptions {
                index_path: Some(reg.index_path()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(matches!(
        backend.allocate_key_number("FIX".into()),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        backend.remove_transfer(TaskKey::new("FIX", 1), TaskUid::generate()),
        Err(BackendError::Unsupported { .. })
    ));
    let cs = backend.scan(None).unwrap();
    assert!(matches!(cs, ChangeSet::Partial { .. }), "{cs:?}");

    *fail_projects_page_2.lock().unwrap() = true;
    let err = conn
        .discover(None)
        .expect_err("page-2 401 must fail with TokenRejected rather than partial");
    assert!(matches!(err, SourceError::TokenRejected(_)), "{err}");
}

#[test]
fn open_remote_fails_closed_on_unlisted_explicit_account_project_and_corrupt_index() {
    let state = MultiAccountState::new();
    let mut adapters = AdapterRegistry::default();
    adapters.register(Arc::new(PartialWritableAdapter {
        state: Arc::clone(&state),
        caps: SourceCapabilities::full(),
    }));

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let url = "https://unlisted.example";
    let cfg = SourceConfig {
        kind: "multi".into(),
        url: Some(url.into()),
        account: None,
        projects: None,
        exclude: Vec::new(),
        token_env: None,
        renames: BTreeMap::new(),
    };
    let checked = check_source_with_adapters(
        &reg,
        "acme",
        cfg,
        Some("tok-alice".into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();

    let listed = reg.source_project("acme", "work").unwrap();
    let opened_listed = open_remote_with_adapters(&reg, &listed, &adapters).unwrap();
    assert_eq!(opened_listed.capabilities, SourceCapabilities::full());

    let unlisted = reg.source_project("acme", "other").unwrap();
    let opened_unlisted = open_remote_with_adapters(&reg, &unlisted, &adapters).unwrap();
    assert_eq!(
        opened_unlisted.capabilities,
        SourceCapabilities::read_only()
    );

    std::fs::write(reg.index_path(), b"not-a-valid-sqlite-database").unwrap();
    let opened_corrupt = open_remote_with_adapters(&reg, &listed, &adapters).unwrap();
    assert_eq!(opened_corrupt.capabilities, SourceCapabilities::read_only());
}

#[test]
fn replace_source_token_rejects_account_switch_or_corrupt_index_when_config_account_stripped() {
    let server = MockFixtureServer::start(move |_method, path, token| {
        let acct = match token {
            Some("tok-bob") => "acct-bob",
            _ => "acct-alice",
        };
        match path {
            "/whoami" => MockResponse::json(&FixtureWhoami {
                account_id: Some(acct.into()),
            }),
            p if p == "/projects" || p.starts_with("/projects?") => {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some(acct.into()),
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
            _ => MockResponse::status(404, "not found"),
        }
    });

    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let adapters = AdapterRegistry::with_fixture();
    let checked = check_source_with_adapters(
        &reg,
        "ext",
        fixture_source(&server.url, None),
        Some("tok-alice".into()),
        false,
        &adapters,
        QUIET,
    )
    .unwrap();
    save_source(&mut reg, &checked, 1_000).unwrap();

    reg.update(|reg| reg.put_source("ext", &fixture_source(&server.url, None), true))
        .unwrap();
    let switch_err = cadet_sources::replace_source_token_with_adapters(
        &mut reg,
        "ext",
        "tok-bob".into(),
        2_000,
        &adapters,
        QUIET,
    )
    .expect_err("account switch must be rejected using index.db account_id even when config account stripped");
    assert!(
        matches!(switch_err, SourceError::AccountMismatch(_)),
        "{switch_err}"
    );
    assert_eq!(reg.source("ext").unwrap().account, None);

    std::fs::write(reg.index_path(), b"corrupt-index-bytes").unwrap();
    let corrupt_err = cadet_sources::replace_source_token_with_adapters(
        &mut reg,
        "ext",
        "tok-bob".into(),
        3_000,
        &adapters,
        QUIET,
    )
    .expect_err("corrupt index must abort before mutating config or credentials");
    assert!(
        matches!(corrupt_err, SourceError::Failed(_)),
        "{corrupt_err}"
    );
    assert_eq!(reg.source("ext").unwrap().account, None);
    let creds_text = std::fs::read_to_string(credentials::path(home.path())).unwrap();
    assert!(creds_text.contains("tok-alice"), "{creds_text}");
    assert!(!creds_text.contains("tok-bob"), "{creds_text}");
}
