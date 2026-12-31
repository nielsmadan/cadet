use crate::support::Machines;
use crate::support::desk::{Desk, WORK, draft, form, today};
use cadet_app::TaskChanges;
use cadet_core::{Capability, DependencyLink, TaskUid};
use cadet_desktop::DesktopConfig;
use cadet_desktop::remote::{ProblemKind, Secret, SourceForm};
use cadet_desktop::service::{CadetService, CadetWorker, CreateDraft, ServiceError, TagChange};
use cadet_desktop::shortcuts::CommandContext;
use cadet_desktop::state::{NavTarget, Route};
use cadet_desktop::window::CadetWindow;
use cadet_sources::fixture_adapter::mock_server::{MockFixtureServer, MockResponse};
use cadet_sources::fixture_adapter::{
    FixtureProjectConfigDto, FixtureProjectItem, FixtureProjectsPage, FixtureTaskDto,
    FixtureTasksPage, FixtureWhoami,
};
use cadet_sources::{AdapterRegistry, ListingCompleteness};
use gpui::{AnyWindowHandle, AppContext as _, TestAppContext, VisualTestContext};
use gpui_component::Root;
use std::path::PathBuf;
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

fn open_desk_with_adapters(
    cadet_home: PathBuf,
    adapters: AdapterRegistry,
    cx: &mut TestAppContext,
) -> Desk {
    cx.executor().allow_parking();
    cx.update(gpui_component::init);
    let config = DesktopConfig {
        cadet_home: cadet_home.clone(),
        enable_global_hotkeys: false,
        enable_watcher: false,
        watcher_poll_interval: None,
    };
    let worker = CadetWorker::with_adapters(cadet_home, adapters);
    let mut slot = None;
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| {
            let mut win = CadetWindow::new_with_worker(config, Some(worker), window, cx);
            win.set_today_override(Some(today()));
            win
        });
        slot = Some(view.clone());
        Root::new(view, window, cx)
    });
    let handle: AnyWindowHandle = window.into();
    let mut desk = Desk {
        view: slot.unwrap(),
        cx: VisualTestContext::from_window(handle, cx),
    };
    desk.wait("local project loaded", |w| {
        w.model().project_snapshot("own").is_some()
    });
    desk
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

    let mut desk = open_desk_with_adapters(machines.mac(), adapters.clone(), cx);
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
        Capability::Edit,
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
        Capability::Edit,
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

    let mut desk = open_desk_with_adapters(machines.mac(), adapters, cx);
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

    let mut desk = open_desk_with_adapters(machines.mac(), adapters, cx);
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
