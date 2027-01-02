use crate::support::Machines;
use crate::support::desk::{Desk, WORK, draft, form, today};
use cadet_app::TaskChanges;
use cadet_core::{Capability, DependencyLink, TaskUid};
use cadet_desktop::remote::{ProblemKind, Secret, SourceForm};
use cadet_desktop::service::{CadetService, CreateDraft, ServiceError, TagChange};
use cadet_desktop::shortcuts::CommandContext;
use cadet_desktop::state::{NavTarget, Route};
use cadet_sources::fixture_adapter::mock_server::{MockFixtureServer, MockResponse};
use cadet_sources::fixture_adapter::{
    FixtureProjectConfigDto, FixtureProjectItem, FixtureProjectsPage, FixtureTaskDto,
    FixtureTasksPage, FixtureWhoami,
};
use cadet_sources::{AdapterRegistry, ListingCompleteness};
use gpui::TestAppContext;
use std::sync::{Arc, Mutex};

const FIXTURE_TOKEN: &str = "synthetic-desktop-fixture-token";

fn fixture_form(url: &str) -> SourceForm {
    SourceForm {
        name: "readonly".into(),
        kind: "fixture".into(),
        url: url.into(),
        account: Some("acct-1".into()),
        token: Some(Secret::new(FIXTURE_TOKEN)),
        token_env: None,
        projects: None,
        exclude: Vec::new(),
        replace: false,
    }
}

#[cfg(not(feature = "fixture-adapter"))]
#[test]
fn default_desktop_service_rejects_fixture_adapter() {
    let dir = tempfile::tempdir().unwrap();
    let service = CadetService::new(dir.path().to_path_buf());
    let err = service
        .save_source(fixture_form("http://127.0.0.1:9"), &|_| {})
        .unwrap_err();
    assert_eq!(err.kind, ProblemKind::Config);
    assert!(err.detail.contains("unknown type `fixture`"), "{err:?}");
}

#[gpui::test]
fn desktop_runs_cadet_and_fixture_side_by_side_and_gates_edits_with_zero_requests(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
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
                tasks: vec![FixtureTaskDto {
                    provider_id: "ext-1".into(),
                    id_scope: None,
                    title: "Read-only external task".into(),
                    state: "todo".into(),
                    created: "2026-08-01T10:00:00Z".into(),
                    updated: "2026-08-02T10:00:00Z".into(),
                    due: None,
                    priority: "high".into(),
                    tags: vec!["external".into()],
                    parent_id: None,
                    depends_on: Vec::new(),
                    body: "External task body".into(),
                }],
                deleted_ids: Vec::new(),
                next_cursor: None,
                checkpoint: Some("t-1".into()),
                partial_reason: None,
            }),
            _ => MockResponse::status(404, "not found"),
        }
    });

    let adapters = AdapterRegistry::with_fixture();
    let service = CadetService::with_adapters(machines.mac(), adapters.clone());
    service.save_source(form(&machines), &|_| {}).unwrap();
    service
        .save_source(fixture_form(&fixture_srv.url), &|_| {})
        .unwrap();
    service
        .create_task(WORK, draft("Cadet writable task"), today())
        .unwrap();

    let mut desk = Desk::open_with_adapters(machines.mac(), adapters.clone(), cx);
    desk.wait("both sources synced", |w| {
        w.model().project_snapshot(WORK).is_some_and(|p| {
            p.tasks
                .iter()
                .any(|t| t.summary.title == "Cadet writable task")
        }) && w
            .model()
            .project_snapshot("readonly/alpha")
            .is_some_and(|p| {
                p.tasks
                    .iter()
                    .any(|t| t.summary.title == "Read-only external task")
            })
            && w.active_requests() == 0
    });

    desk.read(|w| {
        let model = w.model();
        assert!(!model.is_read_only(WORK));
        assert!(model.is_read_only("readonly/alpha"));
        assert!(
            model
                .edit_block("readonly/alpha")
                .unwrap_or_default()
                .contains("read-only")
        );
        assert!(model.edit_block(WORK).is_none());
        assert!(model.project_is_cadet_remote(WORK));
        assert!(!model.project_is_cadet_remote("readonly/alpha"));
        assert!(
            model
                .source_state("studio")
                .unwrap()
                .source
                .server_version
                .is_some()
        );
        assert_eq!(
            model
                .project_snapshot(WORK)
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .storage,
            Some(cadet_sources::StorageKind::Markdown)
        );
        assert_eq!(
            model
                .source_state("readonly")
                .unwrap()
                .source
                .server_version,
            None
        );
        assert_eq!(
            model
                .project_snapshot("readonly/alpha")
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .storage,
            None
        );
    });

    let ro_task = desk.task("readonly/alpha", "Read-only external task");
    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project("readonly/alpha".into()), window, cx);
    });
    desk.read(|w| {
        let ctx = CommandContext::from_model(w.model(), "");
        let focused = ctx.focused_task.expect("read-only task focused");
        assert!(!focused.capabilities.supports(Capability::ChangeState));
        assert!(!focused.capabilities.supports(Capability::Edit));
        assert!(!focused.capabilities.supports(Capability::Delete));
    });

    fixture_srv.clear_requests();
    let ro_task_for_ui = ro_task.clone();
    desk.act(move |w, window, cx| {
        assert_eq!(
            w.request_create_task("readonly/alpha".into(), draft("Blocked create"), cx),
            0
        );
        w.request_complete_task(ro_task_for_ui.clone(), cx);
        w.request_move_task(ro_task_for_ui.clone(), "doing".into(), cx);
        assert_eq!(w.request_delete_task(ro_task_for_ui.clone(), cx), 0);
        w.request_triage_update(
            ro_task_for_ui.clone(),
            TaskChanges {
                title: Some("Blocked edit".into()),
                ..Default::default()
            },
            cx,
        );
        w.request_parent_change(ro_task_for_ui.clone(), None, None, cx);
        w.open_state_picker(window, cx);
        w.open_delete_confirm(Some(ro_task_for_ui), window, cx);
    });
    desk.wait("no in-flight requests", |w| w.active_requests() == 0);
    assert_eq!(
        fixture_srv.request_count(),
        0,
        "list-view disabled edits must send zero requests: {:?}",
        fixture_srv.requests()
    );

    desk.open_task(&ro_task);
    desk.wait("detail settled", |w| w.active_requests() == 0);
    let ro_uid = TaskUid::parse(&ro_task.uid).unwrap();
    let stored_link = DependencyLink::source("readonly", ro_uid.clone()).canonical();
    desk.read(|w| {
        assert_eq!(w.model().route, Route::Detail(ro_task.clone()));
        assert!(
            w.detail_editor()
                .is_some_and(|editor| editor.detail.task.uid == ro_uid)
        );
    });
    fixture_srv.clear_requests();
    let ro_task_for_detail = ro_task.clone();
    let ro_uid_for_ui = ro_task.uid.clone();
    let stored_link_for_ui = stored_link.clone();
    desk.act(move |w, _, cx| {
        assert_eq!(w.model().route, Route::Detail(ro_task_for_detail));
        w.request_add_prerequisite(ro_uid_for_ui.clone(), cx);
        w.request_remove_prerequisite(ro_uid_for_ui.clone(), cx);
        w.request_remove_stored_prerequisite(stored_link_for_ui, cx);
    });
    desk.wait("no in-flight requests", |w| w.active_requests() == 0);
    assert_eq!(
        fixture_srv.request_count(),
        0,
        "detail-view disabled edits must send zero requests: {:?}",
        fixture_srv.requests()
    );

    let detail = service
        .load_cached_detail("readonly/alpha", &ro_task.uid)
        .unwrap();
    assert_service_unsupported(
        service.create_task("readonly/alpha", CreateDraft::default(), today()),
        Capability::Create,
    );
    assert_service_unsupported(
        service.update_task(
            "readonly/alpha",
            &ro_task.uid,
            &detail.revision,
            TaskChanges {
                title: Some("Blocked".into()),
                ..Default::default()
            },
            today(),
        ),
        Capability::EditTitle,
    );
    assert_service_unsupported(
        service.change_task(
            "readonly/alpha",
            &ro_task.uid,
            TaskChanges::default(),
            &TagChange {
                add: vec!["x".into()],
                remove: Vec::new(),
            },
            today(),
        ),
        Capability::EditTags,
    );
    assert_service_unsupported(
        service.move_task("readonly/alpha", &ro_task.uid, "doing", today()),
        Capability::ChangeState,
    );
    assert_service_unsupported(
        service.complete_task("readonly/alpha", &ro_task.uid, today()),
        Capability::ChangeState,
    );
    assert_service_unsupported(
        service.delete_task("readonly/alpha", &ro_task.uid, today()),
        Capability::Delete,
    );
    assert_service_unsupported(
        service.add_dependency("readonly/alpha", &ro_task.uid, &ro_task.uid, today()),
        Capability::ChangeDependencies,
    );
    assert_service_unsupported(
        service.remove_dependency("readonly/alpha", &ro_task.uid, &ro_task.uid, today()),
        Capability::ChangeDependencies,
    );
    assert_service_unsupported(
        service.remove_dependency("readonly/alpha", &ro_task.uid, &stored_link, today()),
        Capability::ChangeDependencies,
    );
    assert_eq!(
        fixture_srv.request_count(),
        0,
        "disabled edits must send zero requests: {:?}",
        fixture_srv.requests()
    );
    assert_eq!(fixture_srv.write_request_count(), 0);
    if let Ok(ob) = cadet_app::outbox::Outbox::open(&machines.mac()) {
        assert!(
            ob.waiting_changes().unwrap().is_empty(),
            "disabled edits must queue zero outbox changes"
        );
    }
}

fn assert_service_unsupported<T>(res: Result<T, ServiceError>, expected: Capability) {
    match res {
        Err(ServiceError::Remote {
            problem,
            may_be_saved: false,
        }) => {
            assert_eq!(problem.kind, ProblemKind::Unsupported, "{problem:?}");
            assert!(
                problem.detail.contains(expected.label()),
                "expected capability `{}` in `{}`",
                expected.label(),
                problem.detail
            );
        }
        Err(other) => panic!("expected Unsupported({expected:?}), got Err({other:?})"),
        Ok(_) => panic!("expected Unsupported({expected:?}), got Ok(_)"),
    }
}

#[gpui::test]
fn desktop_preserves_cache_on_partial_or_failed_refresh_and_shows_distinct_states(
    cx: &mut TestAppContext,
) {
    #[derive(Clone, Copy)]
    enum Mode {
        Healthy,
        Partial,
        Down,
        LostAndDeleted,
    }
    let mode = Arc::new(Mutex::new(Mode::Healthy));
    let mode_srv = Arc::clone(&mode);
    let fixture_srv = MockFixtureServer::start(move |_method, path, token| {
        if token != Some(FIXTURE_TOKEN) {
            return MockResponse::status(401, "bad token");
        }
        let current = *mode_srv.lock().unwrap();
        if path == "/whoami" {
            return match current {
                Mode::Down => MockResponse::status(503, "down"),
                _ => MockResponse::json(&FixtureWhoami {
                    account_id: Some("acct-1".into()),
                }),
            };
        }
        match (current, path) {
            (Mode::Healthy, p) if p == "/projects" || p.starts_with("/projects?") => {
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
            (Mode::Partial, p)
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
                    partial_reason: Some("truncated listing".into()),
                })
            }
            (Mode::Down, _) => MockResponse::status(503, "down"),
            (Mode::LostAndDeleted, p)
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
            (_, "/projects/beta/config") => MockResponse::json(&FixtureProjectConfigDto {
                account_id: Some("acct-1".into()),
                name: "Beta".into(),
                prefix: "BET".into(),
                states: vec!["todo".into(), "done".into()],
                initial: "todo".into(),
                terminal: vec!["done".into()],
            }),
            (_, p) if p.starts_with("/projects/alpha/tasks") => {
                MockResponse::json(&FixtureTasksPage {
                    account_id: Some("acct-1".into()),
                    mode: "snapshot".into(),
                    tasks: vec![FixtureTaskDto {
                        provider_id: "ext-1".into(),
                        id_scope: None,
                        title: "Alpha cached task".into(),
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
            (_, p) if p.starts_with("/projects/beta/tasks") => {
                MockResponse::json(&FixtureTasksPage {
                    account_id: Some("acct-1".into()),
                    mode: "snapshot".into(),
                    tasks: Vec::new(),
                    deleted_ids: Vec::new(),
                    next_cursor: None,
                    checkpoint: Some("b-1".into()),
                    partial_reason: None,
                })
            }
            _ => MockResponse::status(404, "not found"),
        }
    });

    let machines = Machines::new();
    let adapters = AdapterRegistry::with_fixture();
    let service = CadetService::with_adapters(machines.mac(), adapters.clone());
    service
        .save_source(fixture_form(&fixture_srv.url), &|_| {})
        .unwrap();

    let mut desk = Desk::open_with_adapters(machines.mac(), adapters, cx);
    desk.wait("fixture tasks cached", |w| {
        w.model()
            .project_snapshot("readonly/alpha")
            .is_some_and(|p| p.tasks.len() == 1)
            && w.active_requests() == 0
    });

    *mode.lock().unwrap() = Mode::Partial;
    desk.act(|w, _, cx| w.request_refresh_source("readonly", cx));
    desk.wait("partial refresh applied", |w| {
        w.model()
            .source_state("readonly")
            .is_some_and(|s| s.source.completeness.is_partial())
            && w.active_requests() == 0
    });
    desk.read(|w| {
        assert_eq!(
            w.model()
                .source_state("readonly")
                .unwrap()
                .source
                .completeness,
            ListingCompleteness::Partial {
                reason: Some("truncated listing".into()),
            }
        );
        assert!(w.model().project_snapshot("readonly/beta").is_some());
        assert_eq!(
            w.model()
                .project_snapshot("readonly/alpha")
                .unwrap()
                .tasks
                .len(),
            1
        );
    });

    *mode.lock().unwrap() = Mode::Down;
    desk.act(|w, _, cx| w.request_refresh_source("readonly", cx));
    desk.wait("failed refresh reported", |w| {
        w.model().source_state("readonly").is_some_and(|s| {
            s.problem
                .as_ref()
                .is_some_and(|p| p.kind == ProblemKind::Unreachable)
        }) && w.active_requests() == 0
    });
    desk.read(|w| {
        assert_eq!(
            w.model()
                .project_snapshot("readonly/alpha")
                .unwrap()
                .tasks
                .len(),
            1
        );
    });

    *mode.lock().unwrap() = Mode::LostAndDeleted;
    desk.act(|w, _, cx| w.request_refresh_source("readonly", cx));
    desk.wait("distinct access states applied", |w| {
        w.model().remote_problem("readonly/alpha").map(|p| p.kind) == Some(ProblemKind::AccessLost)
            && w.model().remote_problem("readonly/beta").map(|p| p.kind)
                == Some(ProblemKind::ProjectDeleted)
            && w.active_requests() == 0
    });
    desk.read(|w| {
        assert_eq!(
            w.model()
                .project_snapshot("readonly/alpha")
                .unwrap()
                .tasks
                .len(),
            1
        );
    });
}

#[test]
fn cadet_post_write_authoritative_refresh_and_refresh_failure_fallback() {
    use crate::support::{TOKEN, write_project};
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::middleware::{Next, from_fn};
    use axum::response::IntoResponse as _;
    use cadet_registry::BackendKind;
    use cadet_server::http::{AppState, build_router};
    use cadet_server::storage::configured::ConfiguredStorage;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::oneshot;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let studio = root.join("studio");
    let client = root.join("client");
    write_project(
        &studio,
        "work",
        "WRK",
        BackendKind::LocalDb,
        &root.join("work.db"),
    );

    let fail_next_scan = Arc::new(AtomicBool::new(false));
    let fail_scan_mw = Arc::clone(&fail_next_scan);
    let storage = Arc::new(ConfiguredStorage::open(studio, None).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let router = build_router(AppState::new(storage, TOKEN.into(), 2 << 20)).layer(
                from_fn(move |request: Request, next: Next| {
                    let fail = Arc::clone(&fail_scan_mw);
                    async move {
                        if request.method() == axum::http::Method::GET
                            && request.uri().path().ends_with("/scan")
                            && fail.swap(false, Ordering::SeqCst)
                        {
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                "scan temporarily unavailable",
                            )
                                .into_response();
                        }
                        next.run(request).await
                    }
                }),
            );
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            ready_tx.send(()).unwrap();
            tokio::select! {
                _ = async { axum::serve(listener, router).await } => {}
                _ = stop_rx => {}
            }
        });
    });
    ready_rx.recv().unwrap();

    let service = CadetService::new(client);
    service
        .save_source(
            SourceForm {
                name: "studio".into(),
                kind: "cadet".into(),
                url: format!("http://{addr}"),
                account: None,
                token: Some(Secret::new(TOKEN)),
                token_env: None,
                projects: None,
                exclude: Vec::new(),
                replace: false,
            },
            &|_| {},
        )
        .unwrap();

    let created = service
        .create_task(WORK, draft("Initial title"), today())
        .unwrap();
    let uid = created.created.uid.as_str().to_string();
    let initial_detail = service.load_cached_detail(WORK, &uid).unwrap();
    let rev1 = initial_detail.revision.clone();
    assert_eq!(initial_detail.task.title, "Initial title");

    let updated = service
        .update_task(
            WORK,
            &uid,
            &rev1,
            TaskChanges {
                title: Some("Authoritative title".into()),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    assert!(
        !updated
            .warnings
            .iter()
            .any(|w| w.contains("could not be refreshed")),
        "{:?}",
        updated.warnings
    );
    assert_eq!(
        service.load_cached_detail(WORK, &uid).unwrap().task.title,
        "Authoritative title"
    );

    let rev2 = updated.detail.revision.clone();
    fail_next_scan.store(true, Ordering::SeqCst);
    let updated_after_fail = service
        .update_task(
            WORK,
            &uid,
            &rev2,
            TaskChanges {
                title: Some("Saved despite scan failure".into()),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    assert!(
        updated_after_fail
            .warnings
            .iter()
            .any(|w| w.contains("could not be refreshed")),
        "expected refresh warning, got {:?}",
        updated_after_fail.warnings
    );
    assert_eq!(
        updated_after_fail.written.title,
        "Saved despite scan failure"
    );
    assert_eq!(
        service.load_cached_detail(WORK, &uid).unwrap().task.title,
        "Saved despite scan failure"
    );
    assert!(
        updated_after_fail
            .snapshot
            .tasks
            .iter()
            .any(|t| t.summary.title == "Saved despite scan failure")
    );

    let _ = stop_tx.send(());
    handle.join().unwrap();
}

#[gpui::test]
fn desktop_fails_closed_on_account_switch_and_preserves_cached_tasks(cx: &mut TestAppContext) {
    let account = Arc::new(Mutex::new("acct-1".to_string()));
    let account_srv = Arc::clone(&account);
    let fixture_srv = MockFixtureServer::start(move |_method, path, token| {
        if token != Some(FIXTURE_TOKEN) {
            return MockResponse::status(401, "bad token");
        }
        let acct = account_srv.lock().unwrap().clone();
        match path {
            "/whoami" => MockResponse::json(&FixtureWhoami {
                account_id: Some(acct),
            }),
            p if p == "/projects" || p.starts_with("/projects?") => {
                MockResponse::json(&FixtureProjectsPage {
                    account_id: Some(acct),
                    projects: vec![FixtureProjectItem {
                        id: "alpha".into(),
                        provider_id: "p-alpha".into(),
                        name: Some("Alpha".into()),
                        status: "listed".into(),
                    }],
                    next_cursor: None,
                    checkpoint: Some("cp-acct-1".into()),
                    partial: false,
                    partial_reason: None,
                })
            }
            "/projects/alpha/config" => MockResponse::json(&FixtureProjectConfigDto {
                account_id: Some(acct),
                name: "Alpha".into(),
                prefix: "FIX".into(),
                states: vec!["todo".into(), "done".into()],
                initial: "todo".into(),
                terminal: vec!["done".into()],
            }),
            p if p.starts_with("/projects/alpha/tasks") => MockResponse::json(&FixtureTasksPage {
                account_id: Some(acct),
                mode: "snapshot".into(),
                tasks: vec![FixtureTaskDto {
                    provider_id: "ext-acct-1".into(),
                    id_scope: None,
                    title: "Account-scoped task".into(),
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
                checkpoint: Some("t-acct-1".into()),
                partial_reason: None,
            }),
            _ => MockResponse::status(404, "not found"),
        }
    });

    let machines = Machines::new();
    let adapters = AdapterRegistry::with_fixture();
    let service = CadetService::with_adapters(machines.mac(), adapters.clone());
    service
        .save_source(fixture_form(&fixture_srv.url), &|_| {})
        .unwrap();

    let mut desk = Desk::open_with_adapters(machines.mac(), adapters, cx);
    desk.wait("fixture account task cached", |w| {
        w.model()
            .project_snapshot("readonly/alpha")
            .is_some_and(|p| {
                p.tasks
                    .iter()
                    .any(|t| t.summary.title == "Account-scoped task")
            })
            && w.active_requests() == 0
    });

    *account.lock().unwrap() = "acct-2".into();
    desk.act(|w, _, cx| w.request_refresh_source("readonly", cx));
    desk.wait("account mismatch reported", |w| {
        w.model().source_state("readonly").is_some_and(|s| {
            s.problem
                .as_ref()
                .is_some_and(|p| p.kind == ProblemKind::AccountMismatch)
        }) && w.active_requests() == 0
    });
    desk.read(|w| {
        assert!(
            w.model()
                .project_snapshot("readonly/alpha")
                .is_some_and(|p| {
                    p.tasks
                        .iter()
                        .any(|t| t.summary.title == "Account-scoped task")
                })
        );
    });
    let refresh_err = service
        .refresh_source("readonly", today(), &|_| {})
        .unwrap_err();
    assert_eq!(refresh_err.kind, ProblemKind::AccountMismatch);
    assert_service_unsupported(
        service.create_task("readonly/alpha", draft("Blocked after switch"), today()),
        Capability::Create,
    );
    if let Ok(ob) = cadet_app::outbox::Outbox::open(&machines.mac()) {
        assert!(ob.waiting_changes().unwrap().is_empty());
    }
}

#[test]
fn desktop_recovers_legacy_empty_capabilities_and_refuses_writes_offline() {
    use crate::support::{TOKEN, write_project};
    use cadet_registry::BackendKind;
    use cadet_server::http::{AppState, build_router};
    use cadet_server::storage::configured::ConfiguredStorage;
    use std::net::TcpListener;
    use tokio::sync::oneshot;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let studio = root.join("studio");
    let client = root.join("client");
    write_project(
        &studio,
        "work",
        "WRK",
        BackendKind::LocalDb,
        &root.join("work.db"),
    );

    let storage = Arc::new(ConfiguredStorage::open(studio, None).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    listener.set_nonblocking(true).unwrap();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let router = build_router(AppState::new(storage, TOKEN.into(), 2 << 20));
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            ready_tx.send(()).unwrap();
            tokio::select! {
                _ = async { axum::serve(listener, router).await } => {}
                _ = stop_rx => {}
            }
        });
    });
    ready_rx.recv().unwrap();

    let service = CadetService::new(client.clone());
    service
        .save_source(
            SourceForm {
                name: "studio".into(),
                kind: "cadet".into(),
                url: url.clone(),
                account: None,
                token: Some(Secret::new(TOKEN)),
                token_env: None,
                projects: None,
                exclude: Vec::new(),
                replace: false,
            },
            &|_| {},
        )
        .unwrap();
    service
        .create_task(WORK, draft("Seed task"), today())
        .unwrap();

    let inject_legacy_empty = || {
        let conn = rusqlite::Connection::open(client.join("index.db")).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO source_projects (source, project, listed, storage) VALUES ('studio', 'work', 1, 'sqlite')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO source_listings (source, url, synced_ms, server_version) VALUES ('studio', ?1, 2000, '0.1.9')",
            [url.as_str()],
        )
        .unwrap();
    };

    inject_legacy_empty();
    let ws_before = service.load_workspace(today());
    let work_before = ws_before
        .projects
        .iter()
        .find(|p| p.project.id == WORK)
        .unwrap();
    assert!(
        work_before
            .remote
            .as_ref()
            .unwrap()
            .capabilities
            .is_read_only()
    );
    assert!(
        work_before
            .tasks
            .iter()
            .any(|t| t.summary.title == "Seed task")
    );

    let recovered = service
        .create_task(WORK, draft("Recovered online write"), today())
        .unwrap();
    assert!(
        recovered
            .snapshot
            .tasks
            .iter()
            .any(|t| t.summary.title == "Recovered online write")
    );
    let ws_after = service.load_workspace(today());
    let work_after = ws_after
        .projects
        .iter()
        .find(|p| p.project.id == WORK)
        .unwrap();
    assert!(
        !work_after
            .remote
            .as_ref()
            .unwrap()
            .capabilities
            .is_read_only()
    );

    inject_legacy_empty();
    let _ = stop_tx.send(());
    handle.join().unwrap();

    let ws_offline = service.load_workspace(today());
    let work_offline = ws_offline
        .projects
        .iter()
        .find(|p| p.project.id == WORK)
        .unwrap();
    assert!(
        work_offline
            .remote
            .as_ref()
            .unwrap()
            .capabilities
            .is_read_only()
    );
    assert!(
        work_offline
            .tasks
            .iter()
            .any(|t| t.summary.title == "Recovered online write")
    );
    let err = service
        .create_task(WORK, draft("Offline blocked write"), today())
        .unwrap_err();
    match err {
        ServiceError::Remote {
            problem,
            may_be_saved: false,
        } => {
            assert_eq!(problem.kind, ProblemKind::Unreachable, "{problem:?}");
        }
        other => panic!("expected unreachable fail-closed error, got {other:?}"),
    }
    if let Ok(ob) = cadet_app::outbox::Outbox::open(&client) {
        assert!(ob.waiting_changes().unwrap().is_empty());
    }
}

mod shared_account_switch {
    use super::*;
    use cadet_core::{
        Backend, BackendError, ChangeSet, Cursor, Observed, Priority, ProjectConfig, PutOptions,
        Revision, Snapshot, SourceCapabilities, Task, TaskKey, TaskUid, Workflow, revision,
    };
    use cadet_registry::SourceConfig;
    use cadet_sources::{
        AdapterDescriptor, ConnectContext, DiscoveredProject, OpenProjectOptions, ProjectAccess,
        SourceAdapter, SourceBackend, SourceConnection, SourceDiscovery, SourceError,
    };
    use std::collections::BTreeMap;

    pub const SHARED_URL: &str = "http://127.0.0.1:49152";
    pub const TOKEN_A: &str = "synthetic-acct-a-token";
    pub const TOKEN_B: &str = "synthetic-acct-b-token";

    struct AccountState {
        title: String,
        body: String,
        writes: Vec<(String, String)>,
    }

    pub struct SharedAccounts {
        uid: TaskUid,
        accounts: Mutex<BTreeMap<String, AccountState>>,
    }

    impl SharedAccounts {
        pub fn new() -> Self {
            let accounts = ["acct-a", "acct-b"]
                .into_iter()
                .map(|acct| {
                    (
                        acct.to_string(),
                        AccountState {
                            title: "Shared title".to_string(),
                            body: "Shared body".to_string(),
                            writes: Vec::new(),
                        },
                    )
                })
                .collect();
            Self {
                uid: TaskUid::derived(&["synthetic-shared-task", "alpha", "ext-1"]),
                accounts: Mutex::new(accounts),
            }
        }

        fn config() -> ProjectConfig {
            ProjectConfig {
                id: "alpha".into(),
                name: "Alpha".into(),
                prefix: "SHR".into(),
                prefix_aliases: Vec::new(),
                include: Vec::new(),
                exclude: Vec::new(),
                workflow: Workflow {
                    states: vec!["todo".into(), "done".into()],
                    initial: "todo".into(),
                    terminal: vec!["done".into()],
                    transitions: BTreeMap::new(),
                },
                priorities: Default::default(),
                defaults: Default::default(),
                fields: Vec::new(),
                require_hold_reason: false,
            }
        }

        fn task_for(&self, account: &str) -> Task {
            let guard = self.accounts.lock().unwrap();
            let state = &guard[account];
            let ts: jiff::Timestamp = "2026-08-01T10:00:00Z".parse().unwrap();
            Task {
                uid: self.uid.clone(),
                key: TaskKey::new("SHR", 1),
                title: state.title.clone(),
                state: "todo".into(),
                created: ts,
                updated: ts,
                due: None,
                priority: Priority::Normal,
                tags: Vec::new(),
                renumbered_from: None,
                possible_duplicate_of: None,
                depends_on: Vec::new(),
                parent: None,
                fields: BTreeMap::new(),
                body: state.body.clone(),
            }
        }

        pub fn title_writes(&self, account: &str) -> Vec<String> {
            self.accounts.lock().unwrap()[account]
                .writes
                .iter()
                .map(|(title, _)| title.clone())
                .collect()
        }

        pub fn writes(&self, account: &str) -> Vec<(String, String)> {
            self.accounts.lock().unwrap()[account].writes.clone()
        }
    }

    pub struct SameIdAccountAdapter {
        shared: Arc<SharedAccounts>,
        allow_outbox: bool,
    }

    impl SameIdAccountAdapter {
        pub fn new(shared: Arc<SharedAccounts>, allow_outbox: bool) -> Self {
            Self {
                shared,
                allow_outbox,
            }
        }

        fn caps(allow_outbox: bool) -> SourceCapabilities {
            SourceCapabilities {
                edit: true,
                outbox: allow_outbox,
                ..SourceCapabilities::read_only()
            }
        }
    }

    impl SourceAdapter for SameIdAccountAdapter {
        fn descriptor(&self) -> AdapterDescriptor {
            AdapterDescriptor {
                kind: "accttest".into(),
                label: "Account Switch Test".into(),
                requires_url: true,
                default_url: None,
                requires_explicit_account: true,
                capabilities: Self::caps(self.allow_outbox),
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
            let account = ctx
                .config
                .account
                .as_deref()
                .filter(|acct| matches!(*acct, "acct-a" | "acct-b"))
                .ok_or_else(|| SourceError::TokenRejected("bad account".into()))?;
            Ok(Arc::new(SameIdAccountConn {
                shared: Arc::clone(&self.shared),
                account: account.into(),
                endpoint: ctx.config.endpoint().to_string(),
                allow_outbox: self.allow_outbox,
            }))
        }
    }

    #[derive(Clone)]
    struct SameIdAccountConn {
        shared: Arc<SharedAccounts>,
        account: String,
        endpoint: String,
        allow_outbox: bool,
    }

    impl SourceConnection for SameIdAccountConn {
        fn kind(&self) -> &str {
            "accttest"
        }

        fn endpoint(&self) -> &str {
            &self.endpoint
        }

        fn capabilities(&self) -> SourceCapabilities {
            SameIdAccountAdapter::caps(self.allow_outbox)
        }

        fn account_id(&self) -> Result<Option<String>, SourceError> {
            Ok(Some(self.account.clone()))
        }

        fn discover(&self, _checkpoint: Option<&[u8]>) -> Result<SourceDiscovery, SourceError> {
            let caps = SameIdAccountAdapter::caps(self.allow_outbox);
            Ok(SourceDiscovery {
                account: Some(self.account.clone()),
                server_version: None,
                projects: vec![DiscoveredProject {
                    id: "alpha".into(),
                    provider_id: "alpha".into(),
                    display_name: Some("Alpha".into()),
                    storage: None,
                    access: ProjectAccess::Listed,
                    capabilities: caps,
                }],
                completeness: ListingCompleteness::Complete,
                checkpoint: None,
                capabilities: caps,
                is_stored: false,
            })
        }

        fn open_project(
            &self,
            _project_id: &str,
            _options: OpenProjectOptions,
        ) -> Result<Box<dyn SourceBackend>, SourceError> {
            Ok(Box::new(SameIdAccountBackend { conn: self.clone() }))
        }
    }

    #[derive(Clone)]
    struct SameIdAccountBackend {
        conn: SameIdAccountConn,
    }

    impl SourceBackend for SameIdAccountBackend {
        fn source_capabilities(&self) -> SourceCapabilities {
            SameIdAccountAdapter::caps(self.conn.allow_outbox)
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

        fn clone_backend(&self) -> Option<Box<dyn SourceBackend>> {
            Some(Box::new(self.clone()))
        }

        fn connection(&self) -> Option<Arc<dyn SourceConnection>> {
            Some(Arc::new(self.conn.clone()))
        }

        fn into_backend(self: Box<Self>) -> Box<dyn Backend> {
            self
        }
    }

    impl Backend for SameIdAccountBackend {
        fn capabilities(&self) -> SourceCapabilities {
            SameIdAccountAdapter::caps(self.conn.allow_outbox)
        }

        fn load_project(&self) -> Result<ProjectConfig, BackendError> {
            Ok(SharedAccounts::config())
        }

        fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
            Err(BackendError::Unsupported {
                capability: "updating project configuration".into(),
            })
        }

        fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
            let task = self.conn.shared.task_for(&self.conn.account);
            Ok((task.uid == uid).then_some(task))
        }

        fn put(
            &self,
            task: Task,
            expected: Option<Revision>,
            _options: PutOptions,
        ) -> Result<Revision, BackendError> {
            let current = self.conn.shared.task_for(&self.conn.account);
            if expected.as_ref() != Some(&revision(&current)) {
                return Err(BackendError::RevisionMismatch);
            }
            let mut accounts = self.conn.shared.accounts.lock().unwrap();
            let state = accounts.get_mut(&self.conn.account).unwrap();
            state.title = task.title.clone();
            state.body = task.body.clone();
            state.writes.push((task.title.clone(), task.body.clone()));
            drop(accounts);
            let updated = self.conn.shared.task_for(&self.conn.account);
            Ok(revision(&updated))
        }

        fn delete(&self, _uid: TaskUid, _expected: Option<Revision>) -> Result<(), BackendError> {
            Err(BackendError::Unsupported {
                capability: "deleting tasks".into(),
            })
        }

        fn adopt(
            &self,
            _path: String,
            _uid: TaskUid,
            _key: TaskKey,
            _now: jiff::Timestamp,
            _possible_duplicate_of: Option<TaskUid>,
        ) -> Result<Task, BackendError> {
            Err(BackendError::Unsupported {
                capability: "adopting tasks".into(),
            })
        }

        fn scan(&self, _since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
            let task = self.conn.shared.task_for(&self.conn.account);
            let observed = vec![Observed {
                path: task.uid.as_str().to_string(),
                uid: Some(task.uid.clone()),
                revision: revision(&task),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            }];
            let tasks = [(task.uid.as_str().to_string(), task)]
                .into_iter()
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
                cursor: None,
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
    }

    pub fn source_form(account: &str, token: &str, replace: bool) -> SourceForm {
        SourceForm {
            name: "acctsrc".into(),
            kind: "accttest".into(),
            url: SHARED_URL.into(),
            account: Some(account.into()),
            token: Some(Secret::new(token)),
            token_env: None,
            projects: None,
            exclude: Vec::new(),
            replace,
        }
    }
}

#[gpui::test]
fn desktop_refuses_open_editor_save_after_account_switch_with_same_endpoint_project_task_and_revision(
    cx: &mut TestAppContext,
) {
    use shared_account_switch::{
        SameIdAccountAdapter, SharedAccounts, TOKEN_A, TOKEN_B, source_form,
    };

    let shared = Arc::new(SharedAccounts::new());
    let mut adapters = AdapterRegistry::default();
    adapters.register(Arc::new(SameIdAccountAdapter::new(
        Arc::clone(&shared),
        false,
    )));

    let machines = Machines::new();
    let service = CadetService::with_adapters(machines.mac(), adapters.clone());
    service
        .save_source(source_form("acct-a", TOKEN_A, false), &|_| {})
        .unwrap();

    let mut desk = Desk::open_with_adapters(machines.mac(), adapters.clone(), cx);
    desk.wait("account A task loaded", |w| {
        w.model()
            .project_snapshot("acctsrc/alpha")
            .is_some_and(|p| p.tasks.iter().any(|t| t.summary.title == "Shared title"))
            && w.active_requests() == 0
    });

    let task_a = desk.task("acctsrc/alpha", "Shared title");
    desk.open_task(&task_a);
    desk.wait("detail editor loaded for A", |w| {
        w.detail_editor().is_some() && w.active_requests() == 0
    });
    let binding_a = desk
        .read(|w| w.detail_editor().unwrap().detail.binding.clone())
        .expect("detail editor carries account A binding");
    assert!(binding_a.contains("acct-a"), "{binding_a}");

    desk.type_title("Old edit from A");
    assert!(desk.read(|w| w.detail_editor().unwrap().title_dirty));

    service
        .save_source(source_form("acct-b", TOKEN_B, true), &|_| {})
        .unwrap();

    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("worker refusal settled", |w| w.active_requests() == 0);
    let toast1 = desk
        .read(|w| w.model().transient_toast.clone())
        .expect("visible refusal toast");
    assert!(toast1.contains("changed its target"), "{toast1}");
    assert!(shared.title_writes("acct-a").is_empty());
    assert!(shared.title_writes("acct-b").is_empty());

    desk.act(|w, _, cx| w.dismiss_toast(cx));
    assert!(desk.read(|w| w.model().transient_toast.is_none()));

    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("workspace reloaded to B", |w| {
        w.model()
            .project_snapshot("acctsrc/alpha")
            .and_then(|p| p.binding())
            .is_some_and(|b| b.contains("acct-b"))
            && w.active_requests() == 0
    });
    assert_eq!(
        desk.read(|w| w.detail_editor().unwrap().detail.binding.clone()),
        Some(binding_a),
        "background reload must not rebind a dirty open editor to account B"
    );

    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("UI refusal settled", |w| w.active_requests() == 0);
    let toast2 = desk
        .read(|w| w.model().transient_toast.clone())
        .expect("visible refusal toast after reload");
    assert!(toast2.contains("changed its target"), "{toast2}");
    assert!(shared.title_writes("acct-a").is_empty());
    assert!(shared.title_writes("acct-b").is_empty());

    desk.act(|w, window, cx| {
        w.discard_detail_title(window, cx);
        w.pop_detail(window, cx);
    });
    let task_b = desk.task("acctsrc/alpha", "Shared title");
    desk.open_task(&task_b);
    desk.wait("detail editor loaded fresh for B", |w| {
        w.detail_editor()
            .and_then(|e| e.detail.binding.as_deref())
            .is_some_and(|b| b.contains("acct-b"))
            && w.active_requests() == 0
    });
    desk.type_title("Fresh edit for B");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("fresh edit for B saved", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.title == "Fresh edit for B" && !e.title_dirty)
    });
    assert!(shared.title_writes("acct-a").is_empty());
    assert_eq!(shared.title_writes("acct-b"), vec!["Fresh edit for B"]);
}

#[gpui::test]
fn desktop_refuses_queued_open_editor_save_after_account_switch_with_zero_outbox_changes(
    cx: &mut TestAppContext,
) {
    use shared_account_switch::{
        SameIdAccountAdapter, SharedAccounts, TOKEN_A, TOKEN_B, source_form,
    };

    let shared = Arc::new(SharedAccounts::new());
    let mut adapters = AdapterRegistry::default();
    adapters.register(Arc::new(SameIdAccountAdapter::new(
        Arc::clone(&shared),
        true,
    )));

    let machines = Machines::new();
    let service = CadetService::with_adapters(machines.mac(), adapters.clone());
    service
        .save_source(source_form("acct-a", TOKEN_A, false), &|_| {})
        .unwrap();

    let mut desk = Desk::open_with_adapters(machines.mac(), adapters.clone(), cx);
    desk.wait("outbox ready for account A", |w| {
        w.model()
            .project_snapshot("acctsrc/alpha")
            .and_then(|p| p.outbox_target())
            .is_some()
            && w.active_requests() == 0
    });

    let task_a = desk.task("acctsrc/alpha", "Shared title");
    desk.open_task(&task_a);
    desk.wait("queued detail editor loaded for A", |w| {
        w.detail_editor()
            .is_some_and(|e| e.detail.outbox_target.is_some())
            && w.active_requests() == 0
    });
    desk.type_title("Old queued edit from A");

    service
        .save_source(source_form("acct-b", TOKEN_B, true), &|_| {})
        .unwrap();

    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("queued pre-refresh refusal settled", |w| {
        w.active_requests() == 0
    });
    assert!(
        desk.toast().contains("changed its target"),
        "{}",
        desk.toast()
    );
    assert!(shared.writes("acct-a").is_empty());
    assert!(shared.writes("acct-b").is_empty());
    let ob = cadet_app::outbox::Outbox::open(&machines.mac()).unwrap();
    assert!(ob.waiting_changes().unwrap().is_empty());

    desk.act(|w, _, cx| w.dismiss_toast(cx));
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("workspace refreshed with outbox target for B", |w| {
        w.model()
            .project_snapshot("acctsrc/alpha")
            .and_then(|p| p.binding())
            .is_some_and(|b| b.contains("acct-b"))
            && w.model()
                .project_snapshot("acctsrc/alpha")
                .and_then(|p| p.outbox_target())
                .is_some()
            && w.active_requests() == 0
    });

    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("queued post-refresh UI refusal settled", |w| {
        w.active_requests() == 0
    });
    assert!(
        desk.toast().contains("changed its target"),
        "{}",
        desk.toast()
    );
    assert!(shared.writes("acct-a").is_empty());
    assert!(shared.writes("acct-b").is_empty());
    assert!(ob.waiting_changes().unwrap().is_empty());

    desk.act(|w, window, cx| {
        w.discard_detail_title(window, cx);
        w.pop_detail(window, cx);
    });
    let task_b = desk.task("acctsrc/alpha", "Shared title");
    desk.open_task(&task_b);
    desk.wait("detail editor reopened for B", |w| {
        w.detail_editor()
            .and_then(|e| e.detail.binding.as_deref())
            .is_some_and(|b| b.contains("acct-b"))
            && w.active_requests() == 0
    });
    desk.type_title("Fresh queued edit for B");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("fresh queued edit for B saved", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.title == "Fresh queued edit for B" && !e.title_dirty)
    });
    assert!(shared.writes("acct-a").is_empty());
    assert!(
        shared.title_writes("acct-b") == vec!["Fresh queued edit for B"]
            || !ob.waiting_changes().unwrap().is_empty()
    );
}

#[gpui::test]
fn desktop_does_not_rebind_clean_open_editor_on_account_switch_refresh(cx: &mut TestAppContext) {
    use shared_account_switch::{
        SameIdAccountAdapter, SharedAccounts, TOKEN_A, TOKEN_B, source_form,
    };

    let shared = Arc::new(SharedAccounts::new());
    let mut adapters = AdapterRegistry::default();
    adapters.register(Arc::new(SameIdAccountAdapter::new(
        Arc::clone(&shared),
        false,
    )));

    let machines = Machines::new();
    let service = CadetService::with_adapters(machines.mac(), adapters.clone());
    service
        .save_source(source_form("acct-a", TOKEN_A, false), &|_| {})
        .unwrap();

    let mut desk = Desk::open_with_adapters(machines.mac(), adapters.clone(), cx);
    desk.wait("account A task loaded", |w| {
        w.model()
            .project_snapshot("acctsrc/alpha")
            .is_some_and(|p| p.tasks.iter().any(|t| t.summary.title == "Shared title"))
            && w.active_requests() == 0
    });

    let task_a = desk.task("acctsrc/alpha", "Shared title");
    desk.open_task(&task_a);
    desk.wait("clean detail editor loaded for A", |w| {
        w.detail_editor().is_some() && w.active_requests() == 0
    });
    desk.act(|w, window, cx| w.set_detail_body_editing(true, window, cx));
    let binding_a = desk
        .read(|w| w.detail_editor().unwrap().detail.binding.clone())
        .expect("clean editor binding for A");
    assert!(desk.read(|w| !w.detail_editor().unwrap().is_dirty()));
    assert!(desk.read(|w| w.detail_editor().unwrap().body_editing()));

    service
        .save_source(source_form("acct-b", TOKEN_B, true), &|_| {})
        .unwrap();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait(
        "workspace refreshed to B while clean editor stays open",
        |w| {
            w.model()
                .project_snapshot("acctsrc/alpha")
                .and_then(|p| p.binding())
                .is_some_and(|b| b.contains("acct-b"))
                && w.active_requests() == 0
        },
    );

    assert_eq!(
        desk.read(|w| w.detail_editor().unwrap().detail.binding.clone()),
        Some(binding_a),
        "clean open editor must not silently rebind to account B"
    );

    desk.type_title("Typed into un-rebound editor");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("save from clean-turned-dirty editor refused", |w| {
        w.active_requests() == 0
    });
    assert!(
        desk.toast().contains("changed its target"),
        "{}",
        desk.toast()
    );
    assert!(shared.writes("acct-a").is_empty());
    assert!(shared.writes("acct-b").is_empty());
}

#[gpui::test]
fn desktop_refuses_open_editor_save_after_cadet_server_identity_switch(cx: &mut TestAppContext) {
    use crate::support::{TOKEN, write_project};
    use cadet_registry::BackendKind;
    use cadet_server::auth::{ActorKind, AuthRegistry, IdentitiesPolicy, IdentityRule};
    use cadet_server::http::{AppState, build_router};
    use cadet_server::storage::configured::ConfiguredStorage;
    use std::net::TcpListener;
    use tokio::sync::oneshot;

    const ALICE_TOK: &str = "synthetic-cadet-alice-tok";
    const BOB_TOK: &str = "synthetic-cadet-bob-tok";

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let studio = root.join("studio");
    write_project(
        &studio,
        "work",
        "WRK",
        BackendKind::LocalDb,
        &root.join("work.db"),
    );

    let policy = IdentitiesPolicy {
        retired: Vec::new(),
        identities: vec![
            IdentityRule {
                id: "alice".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["ALICE_TOK".into()],
            },
            IdentityRule {
                id: "bob".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["BOB_TOK".into()],
            },
        ],
    };
    let auth = AuthRegistry::from_policy(Some(TOKEN), &policy, |key| match key {
        "ALICE_TOK" => Some(ALICE_TOK.into()),
        "BOB_TOK" => Some(BOB_TOK.into()),
        _ => None,
    })
    .unwrap();
    let storage = Arc::new(ConfiguredStorage::open(studio.clone(), None).unwrap());
    let server_service = CadetService::new(studio);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    listener.set_nonblocking(true).unwrap();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let router = build_router(AppState::with_auth(storage, auth, 2 << 20));
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            ready_tx.send(()).unwrap();
            tokio::select! {
                _ = async { axum::serve(listener, router).await } => {}
                _ = stop_rx => {}
            }
        });
    });
    ready_rx.recv().unwrap();

    let machines = Machines::new();
    let client = machines.mac();
    let source_for = |token: &str, replace: bool| SourceForm {
        name: "idstudio".into(),
        kind: "cadet".into(),
        url: url.clone(),
        account: None,
        token: Some(Secret::new(token)),
        token_env: None,
        projects: None,
        exclude: Vec::new(),
        replace,
    };
    let alice_target =
        cadet_app::outbox::OutboxProject::for_identity("idstudio", &url, Some("alice"), "work")
            .unwrap();
    let bob_target =
        cadet_app::outbox::OutboxProject::for_identity("idstudio", &url, Some("bob"), "work")
            .unwrap();

    let service = CadetService::new(client.clone());
    service
        .save_source(source_for(ALICE_TOK, false), &|_| {})
        .unwrap();
    service
        .create_task("idstudio/work", draft("Identity shared title"), today())
        .unwrap();

    let mut desk = Desk::open_home(client.clone(), cx);
    desk.wait("alice task and outbox target ready", |w| {
        w.model()
            .project_snapshot("idstudio/work")
            .is_some_and(|p| {
                p.outbox_target().as_ref() == Some(&alice_target)
                    && p.tasks
                        .iter()
                        .any(|t| t.summary.title == "Identity shared title")
            })
            && w.active_requests() == 0
    });

    let task = desk.task("idstudio/work", "Identity shared title");
    desk.open_task(&task);
    desk.wait("detail editor loaded for alice", |w| {
        w.detail_editor()
            .is_some_and(|e| e.detail.outbox_target.as_ref() == Some(&alice_target))
            && w.active_requests() == 0
    });
    desk.type_title("Stale alice edit");

    service
        .save_source(source_for(BOB_TOK, true), &|_| {})
        .unwrap();

    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("pre-refresh refusal for alice->bob", |w| {
        w.active_requests() == 0
    });
    assert!(
        desk.toast().contains("changed its target"),
        "{}",
        desk.toast()
    );
    let ob = cadet_app::outbox::Outbox::open(&client).unwrap();
    assert!(ob.waiting_changes().unwrap().is_empty());
    assert_eq!(
        server_service
            .load_task_detail("work", &task.uid)
            .unwrap()
            .task
            .title,
        "Identity shared title"
    );

    desk.act(|w, _, cx| w.dismiss_toast(cx));
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("workspace refreshed to bob identity", |w| {
        w.model()
            .project_snapshot("idstudio/work")
            .and_then(|p| p.outbox_target())
            .as_ref()
            == Some(&bob_target)
            && w.active_requests() == 0
    });

    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("post-refresh refusal for alice->bob", |w| {
        w.active_requests() == 0
    });
    assert!(
        desk.toast().contains("changed its target"),
        "{}",
        desk.toast()
    );
    assert!(ob.waiting_changes().unwrap().is_empty());
    assert_eq!(
        server_service
            .load_task_detail("work", &task.uid)
            .unwrap()
            .task
            .title,
        "Identity shared title"
    );

    desk.act(|w, window, cx| {
        w.discard_detail_title(window, cx);
        w.pop_detail(window, cx);
    });
    let task_bob = desk.task("idstudio/work", "Identity shared title");
    desk.open_task(&task_bob);
    desk.wait("detail editor reopened for bob", |w| {
        w.detail_editor()
            .is_some_and(|e| e.detail.outbox_target.as_ref() == Some(&bob_target))
            && w.active_requests() == 0
    });
    desk.type_title("Fresh bob edit");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("fresh bob edit synced", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.title == "Fresh bob edit" && !e.title_dirty)
    });

    let _ = stop_tx.send(());
    handle.join().unwrap();
}

#[gpui::test]
fn remote_undo_gates_read_only_fixture_adapter_with_zero_requests(cx: &mut TestAppContext) {
    use cadet_store_sqlite::{
        DiscoveredProjectRecord, DiscoveryRecord, SavedListingCompleteness, SavedProjectStatus,
        SqliteIndex,
    };

    let machines = Machines::new();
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
                tasks: vec![FixtureTaskDto {
                    provider_id: "ext-1".into(),
                    id_scope: None,
                    title: "Read-only external task".into(),
                    state: "todo".into(),
                    created: "2026-08-01T10:00:00Z".into(),
                    updated: "2026-08-02T10:00:00Z".into(),
                    due: None,
                    priority: "high".into(),
                    tags: Vec::new(),
                    parent_id: None,
                    depends_on: Vec::new(),
                    body: String::new(),
                }],
                deleted_ids: Vec::new(),
                next_cursor: None,
                checkpoint: Some("t-1".into()),
                partial_reason: None,
            }),
            _ => MockResponse::status(404, "not found"),
        }
    });

    let adapters = AdapterRegistry::with_fixture();
    let service = CadetService::with_adapters(machines.mac(), adapters.clone());
    service
        .save_source(fixture_form(&fixture_srv.url), &|_| {})
        .unwrap();

    let mut desk = Desk::open_with_adapters(machines.mac(), adapters, cx);
    desk.wait("fixture synced", |w| {
        w.model()
            .project_snapshot("readonly/alpha")
            .is_some_and(|p| {
                !p.can_undo
                    && p.tasks
                        .iter()
                        .any(|t| t.summary.title == "Read-only external task")
            })
            && w.active_requests() == 0
    });

    fixture_srv.clear_requests();
    desk.read(|w| {
        assert!(
            w.model()
                .undo_block("readonly/alpha")
                .is_some_and(|msg| msg.contains("read-only"))
        );
    });
    desk.act(|w, _, cx| {
        w.request_undo_project("readonly/alpha".into(), cx);
    });
    desk.wait("no in-flight requests after read-only undo attempt", |w| {
        w.active_requests() == 0 && w.undo_dialog().is_none()
    });
    assert!(desk.toast().contains("read-only"), "{}", desk.toast());
    assert_eq!(fixture_srv.request_count(), 0);

    match service.undo_project("readonly/alpha", None, today()) {
        Err(ServiceError::Remote {
            problem,
            may_be_saved: false,
        }) => {
            assert_eq!(problem.kind, ProblemKind::Unsupported, "{problem:?}");
            assert!(problem.detail.contains("remote undo"), "{problem:?}");
        }
        other => panic!("expected unsupported error for fixture undo, got {other:?}"),
    }
    assert_eq!(fixture_srv.request_count(), 0);

    let record_status = |status: SavedProjectStatus| {
        let index = SqliteIndex::open(&machines.mac().join("index.db")).unwrap();
        index
            .record_discovery(DiscoveryRecord {
                source: "readonly",
                provider: "fixture",
                url: &fixture_srv.url,
                account_id: Some("acct-1"),
                server_version: None,
                capabilities: cadet_core::SourceCapabilities::read_only(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: Some(b"cp-2"),
                projects: &[DiscoveredProjectRecord {
                    id: "alpha".into(),
                    storage: None,
                    status,
                    provider_id: Some("p-alpha".into()),
                    display_name: Some("Alpha".into()),
                    capabilities: cadet_core::SourceCapabilities::read_only(),
                }],
                now_ms: 9_000,
            })
            .unwrap();
    };

    record_status(SavedProjectStatus::LostAccess);
    match service.undo_project("readonly/alpha", None, today()) {
        Err(ServiceError::Remote {
            problem,
            may_be_saved: false,
        }) => {
            assert_eq!(problem.kind, ProblemKind::AccessLost, "{problem:?}");
            assert!(problem.detail.contains("lost access"), "{problem:?}");
        }
        other => panic!("expected AccessLost for fixture undo, got {other:?}"),
    }
    assert_eq!(fixture_srv.request_count(), 0);

    record_status(SavedProjectStatus::Deleted);
    match service.undo_project("readonly/alpha", None, today()) {
        Err(ServiceError::Remote {
            problem,
            may_be_saved: false,
        }) => {
            assert_eq!(problem.kind, ProblemKind::ProjectDeleted, "{problem:?}");
            assert!(problem.detail.contains("deleted"), "{problem:?}");
        }
        other => panic!("expected ProjectDeleted for fixture undo, got {other:?}"),
    }
    assert_eq!(fixture_srv.request_count(), 0);
}

#[gpui::test]
fn remote_undo_gates_todoist_adapter_with_zero_requests(cx: &mut TestAppContext) {
    use cadet_sources::todoist::fake::FakeTodoist;

    let machines = Machines::new();
    let fake = FakeTodoist::start("synthetic-todoist-desktop-undo-token", "u-undo");
    fake.first_snapshot();
    let adapters = fake.adapters();
    let service = CadetService::with_adapters(machines.mac(), adapters.clone());
    service
        .save_source(
            SourceForm {
                name: "todo".into(),
                kind: "todoist".into(),
                url: fake.url().into(),
                account: Some("u-undo".into()),
                token: Some(Secret::new("synthetic-todoist-desktop-undo-token")),
                token_env: None,
                projects: None,
                exclude: Vec::new(),
                replace: false,
            },
            &|_| {},
        )
        .unwrap();

    let mut desk = Desk::open_with_adapters(machines.mac(), adapters, cx);
    desk.wait("todoist synced", |w| {
        w.model()
            .project_snapshot("todo/p-A")
            .is_some_and(|p| !p.can_undo && !p.tasks.is_empty())
            && w.active_requests() == 0
    });

    fake.take_asked();
    desk.read(|w| {
        assert!(w.model().undo_block("todo/p-A").is_some());
    });
    desk.act(|w, _, cx| {
        w.request_undo_project("todo/p-A".into(), cx);
    });
    desk.wait("no in-flight requests after todoist undo attempt", |w| {
        w.active_requests() == 0 && w.undo_dialog().is_none()
    });
    assert!(!desk.toast().is_empty());
    assert_eq!(fake.take_asked(), Vec::<String>::new());

    match service.undo_project("todo/p-A", None, today()) {
        Err(ServiceError::Remote {
            problem,
            may_be_saved: false,
        }) => {
            assert_eq!(problem.kind, ProblemKind::Unsupported, "{problem:?}");
            assert!(problem.detail.contains("remote undo"), "{problem:?}");
        }
        other => panic!("expected unsupported error for todoist undo, got {other:?}"),
    }
    assert_eq!(fake.take_asked(), Vec::<String>::new());
}
