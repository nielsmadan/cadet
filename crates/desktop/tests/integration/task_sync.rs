use crate::support::desk::{BASE, Desk, WORK, draft, find, form, today};
use crate::support::{Machines, Mode, TOKEN};
use cadet_app::{
    TaskChanges,
    outbox::{Outbox, ProblemResolution},
};
use cadet_core::{FieldValue, Priority, TaskUid};
use cadet_desktop::service::{CadetService, CreateOutcome, ProjectSnapshot, TagChange, TaskQueue};
use cadet_desktop::state::{NavTarget, Route};
use cadet_desktop::views::leave::Leave;
use cadet_registry::{BackendKind, Project, Registry};
use cadet_store_sqlite::TaskSummary;
use gpui::TestAppContext;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

fn ready(desk: &mut Desk) {
    desk.wait("the server’s workflow support", |window| {
        [WORK, BASE].iter().all(|id| {
            window
                .model()
                .project_snapshot(id)
                .and_then(|p| p.remote.as_ref())
                .is_some_and(|remote| matches!(remote.queue, TaskQueue::Ready(_)))
        })
    });
}

fn wait_saved(desk: &mut Desk, machines: &Machines, count: usize) {
    desk.wait("the changes saved on this machine", |window| {
        window.active_requests() == 0
            && Outbox::open(&machines.mac())
                .unwrap()
                .waiting_changes()
                .unwrap()
                .len()
                == count
    });
}

fn wait_drained(desk: &mut Desk, machines: &Machines) {
    // Saves and sends overlap, so any change first seen saved, sent or gone counts as progress.
    let seen = RefCell::new(BTreeSet::new());
    let drained = Cell::new(false);
    let started = Instant::now();
    while !drained.get() {
        assert!(
            started.elapsed() < Duration::from_secs(300),
            "the saved changes took too long to drain: {}",
            desk.describe()
        );
        desk.wait("a change to be saved, sent or removed", |window| {
            let waiting = Outbox::open(&machines.mac())
                .unwrap()
                .waiting_changes()
                .unwrap();
            drained.set(waiting.is_empty() && window.active_requests() == 0);
            let mut seen = seen.borrow_mut();
            let before = seen.len();
            let gone: Vec<_> = seen
                .iter()
                .filter(|(id, _)| waiting.iter().all(|change| change.id != *id))
                .map(|(id, _)| (id.clone(), None))
                .collect();
            seen.extend(gone);
            seen.extend(
                waiting
                    .into_iter()
                    .map(|change| (change.id, Some(change.can_take_back))),
            );
            drained.get() || seen.len() > before
        });
    }
}

fn point_orders_at(home: &Path, url: &str) {
    let mut registry = Registry::load_from(home.to_path_buf()).unwrap();
    registry.upsert_project(Project {
        id: "orders".into(),
        backend: BackendKind::Remote,
        url: Some(url.into()),
        remote_project: Some("work".into()),
        path: None,
        place: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    });
    registry.save().unwrap();
    cadet_sources::credentials::save_project_token(home, "orders", url, TOKEN).unwrap();
}

#[gpui::test]
fn an_explicit_remote_saves_offline_edits_and_binds_them_to_the_original_target(
    cx: &mut TestAppContext,
) {
    let mut machines = Machines::new();
    point_orders_at(&machines.mac(), &machines.url());
    let server = CadetService::new(machines.studio());
    let original = server
        .create_task("work", draft("Check orders"), today())
        .unwrap()
        .created;
    let mut desk = Desk::open(&machines, cx);
    desk.wait("the explicit entry to support background saving", |view| {
        view.model()
            .project_snapshot("orders")
            .and_then(|p| p.remote.as_ref())
            .is_some_and(|r| r.queue.enabled())
    });
    let task = desk.wait_task("orders", "Check orders");
    desk.open_task(&task);
    machines.stop();
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Check orders by Friday", window, cx)
        });
        view.commit_detail_title(window, cx);
        assert!(find(view, "orders", "Check orders by Friday").is_some());
    });
    wait_saved(&mut desk, &machines, 1);
    desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
    assert!(desk.cx.windows().is_empty());
    drop(desk);
    let mut desk = Desk::open(&machines, cx);
    desk.wait_task("orders", "Check orders by Friday");
    desk.open_task(&task);
    assert_eq!(
        desk.read(|view| view.detail_editor().unwrap().detail.task.title.clone()),
        "Check orders by Friday"
    );

    machines.restart();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    wait_saved(&mut desk, &machines, 0);
    assert_eq!(
        server
            .load_task_detail("work", &original.uid)
            .unwrap()
            .task
            .title,
        "Check orders by Friday"
    );
    assert_eq!(machines.creates.load(Ordering::SeqCst), 1);

    machines.stop();
    desk.act(|view, _, cx| view.request_move_task(task.clone(), "doing".into(), cx));
    wait_saved(&mut desk, &machines, 1);
    let queue = Outbox::open(&machines.mac()).unwrap();
    let waiting = queue.waiting_changes().unwrap().remove(0);
    desk.type_title("Unsent draft for original orders");
    assert!(desk.read(|view| view.detail_has_unsaved_edits()));
    let replacement = Machines::new();
    let replacement_server = CadetService::new(replacement.studio());
    std::fs::write(
        replacement.root().join("work/WRK-1.md"),
        machines.work_files()[0].replace("Check orders by Friday", "Different orders"),
    )
    .unwrap();
    point_orders_at(&machines.mac(), &replacement.url());
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    desk.wait_task("orders", "Different orders");
    desk.wait("the old target problem", |_| {
        queue.problems().unwrap().iter().any(|issue| {
            issue.project == waiting.project && issue.reason.contains("has changed its target")
        })
    });
    assert_eq!(desk.task("orders", "Different orders").uid, original.uid);
    assert_eq!(desk.typed_title(), "Unsent draft for original orders");
    desk.act(|view, window, cx| view.commit_detail_title(window, cx));
    desk.wait("the stale draft to be refused", |view| {
        view.model()
            .transient_toast
            .as_ref()
            .is_some_and(|toast| toast.contains("changed its target"))
    });
    assert_eq!(desk.typed_title(), "Unsent draft for original orders");
    assert_eq!(
        replacement_server
            .load_task_detail("work", &original.uid)
            .unwrap()
            .task
            .state,
        "todo"
    );
    assert_eq!(replacement.creates.load(Ordering::SeqCst), 0);
}

#[gpui::test]
fn a_direct_save_checks_the_entry_even_before_the_window_refreshes(cx: &mut TestAppContext) {
    let original = Machines::legacy();
    let replacement = Machines::new();
    let old_server = CadetService::new(original.studio());
    let new_server = CadetService::new(replacement.studio());
    let task = old_server
        .create_task("work", draft("Check orders"), today())
        .unwrap()
        .created;
    std::fs::write(
        replacement.root().join("work/WRK-1.md"),
        &original.work_files()[0],
    )
    .unwrap();
    point_orders_at(&original.mac(), &original.url());

    let mut desk = Desk::open(&original, cx);
    desk.wait("the explicit entry to require direct writes", |view| {
        view.model()
            .project_snapshot("orders")
            .and_then(|p| p.remote.as_ref())
            .is_some_and(|remote| matches!(remote.queue, TaskQueue::Unsupported))
    });
    let row = desk.wait_task("orders", "Check orders");
    assert_eq!(row.uid, task.uid);
    desk.open_task(&row);
    desk.type_title("Draft for the original server");
    point_orders_at(&original.mac(), &replacement.url());
    desk.act(|view, window, cx| view.commit_detail_title(window, cx));
    desk.wait("the direct save to settle", |view| {
        view.active_requests() == 0
    });
    assert!(
        desk.toast().contains("changed its target"),
        "{}",
        desk.toast()
    );
    assert_eq!(desk.typed_title(), "Draft for the original server");
    assert_eq!(
        new_server
            .load_task_detail("work", &task.uid)
            .unwrap()
            .task
            .title,
        "Check orders"
    );
    assert_eq!(replacement.creates.load(Ordering::SeqCst), 0);
}

#[gpui::test]
fn a_local_save_failure_restores_the_row_and_keeps_the_typed_title(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    service
        .create_task("own", draft("Pick up samples"), today())
        .unwrap();
    let mut desk = Desk::open(&machines, cx);
    let task = desk.wait_task("own", "Pick up samples");
    desk.open_task(&task);
    let directory = machines.root().join("own");
    let permissions = std::fs::metadata(&directory).unwrap().permissions();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
    let mut shown = false;
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Pick up chilled samples", window, cx)
        });
        view.commit_detail_title(window, cx);
        shown = find(view, "own", "Pick up chilled samples").is_some();
    });
    desk.wait("the local failure", |view| view.active_requests() == 0);
    std::fs::set_permissions(&directory, permissions).unwrap();
    assert!(shown);
    assert_eq!(desk.task("own", "Pick up samples").uid, task.uid);
    assert_eq!(desk.typed_title(), "Pick up chilled samples");
    assert!(desk.read(|view| {
        view.model()
            .transient_toast
            .as_ref()
            .is_some_and(|toast| toast.contains("Permission denied"))
    }));
}

#[gpui::test]
fn offline_window_changes_survive_closing_and_use_the_same_task_identity(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    let file = machines.root().join("work/project.toml");
    let config = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        format!("{config}\n[[fields]]\nname = \"packed\"\ntype = \"bool\"\n"),
    )
    .unwrap();
    machines.stop();
    machines.restart();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let existing = desk.task(WORK, "first of work");
    let server = CadetService::new(machines.studio());
    let to_delete = server
        .create_task("work", draft("delete from the list"), today())
        .unwrap();
    desk.act(|window, _, cx| window.request_refresh_workspace(cx));
    desk.wait_task(WORK, "delete from the list");
    let delete = desk.task(WORK, "delete from the list");
    machines.stop();

    let mut created = None;
    desk.act(|view, window, cx| {
        view.select_nav(NavTarget::Project(WORK.into()), window, cx);
        view.request_create_task(WORK.into(), draft("pack lunch"), cx);
        let task = find(view, WORK, "pack lunch").expect("visible in the request turn");
        assert_eq!(task.key.number, 0);
        view.request_triage_update(
            task.clone(),
            TaskChanges {
                priority: Some(Priority::High),
                due: Some(Some("2026-08-12".into())),
                ..Default::default()
            },
            cx,
        );
        view.request_tag_change(
            task.clone(),
            TagChange {
                add: vec!["trip".into()],
                remove: Vec::new(),
            },
            cx,
        );
        view.request_move_task(task.clone(), "doing".into(), cx);
        view.request_delete_task(delete, cx);
        let row = view.model().detail_row(&task).unwrap();
        assert_eq!(
            (
                row.summary.state.as_str(),
                row.summary.priority,
                row.summary.due.as_deref()
            ),
            ("doing", Priority::High, Some("2026-08-12"))
        );
        assert_eq!(row.summary.tags, ["trip"]);
        assert!(find(view, WORK, "delete from the list").is_none());
        created = Some(task);
    });
    let created = created.unwrap();
    desk.open_task(&created);
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("pack lunch and water", window, cx)
        });
        view.commit_detail_title(window, cx);
        view.set_detail_body_editing(true, window, cx);
    });
    desk.cx.simulate_input("Bring a reusable bottle.");
    desk.act(|view, window, cx| {
        view.commit_detail_body(true, window, cx);
        view.set_detail_bool_field("packed", true, window, cx);
        view.request_add_prerequisite(existing.uid.clone(), cx);
        view.request_parent_change(created.clone(), None, Some(existing.uid.clone()), cx);
    });
    wait_saved(&mut desk, &machines, 10);
    assert!(desk.read(|view| {
        let row = view.model().detail_row(&created).unwrap();
        !row.is_eligible && row.waits[0].uid == existing.uid
    }));
    desk.click("detail-add-sub-task");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    let form = desk.read(|view| view.quick_create_view().unwrap());
    desk.cx.update(|window, cx| {
        form.update(cx, |form, cx| {
            form.title_input().update(cx, |input, cx| {
                input.set_value("Wash the bottle", window, cx);
            })
        });
    });
    desk.keys("cmd-enter");
    let child = desk.wait_task(WORK, "Wash the bottle");
    desk.wait("the new sub-task form to close", |view| {
        view.quick_create_view().is_none()
    });
    desk.act(|view, _, cx| {
        let row = view.model().detail_row(&child).unwrap();
        assert_eq!(row.summary.parent, TaskUid::parse(&created.uid));
        view.request_complete_task(child.clone(), cx);
        assert!(view.model().detail_row(&child).unwrap().is_terminal);
    });
    wait_saved(&mut desk, &machines, 12);

    desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
    assert!(
        desk.cx.windows().is_empty(),
        "dirty editor: {}; leave dialog: {:?}; {}",
        desk.read(|view| view.detail_has_unsaved_edits()),
        desk.view.read_with(&desk.cx, |view, cx| view
            .leave_dialog()
            .map(|dialog| dialog.read(cx).step().clone())),
        desk.describe()
    );
    drop(desk);
    let mut reopened = Desk::open(&machines, cx);
    let shown = reopened.wait_task(WORK, "pack lunch and water");
    assert_eq!(
        (shown.uid.as_str(), shown.key.number),
        (created.uid.as_str(), 0)
    );
    reopened.open_task(&shown);
    assert!(reopened.read(|view| {
        let row = view.model().detail_row(&child).unwrap();
        row.is_terminal && row.summary.parent == TaskUid::parse(&created.uid)
    }));
    assert_eq!(
        reopened.read(|view| {
            let task = &view.detail_editor().unwrap().detail.task;
            (
                task.depends_on.clone(),
                task.parent.clone(),
                task.body.clone(),
                task.fields.get("packed").cloned(),
            )
        }),
        (
            vec![existing.uid.clone()],
            TaskUid::parse(&existing.uid),
            "Bring a reusable bottle.".into(),
            Some(FieldValue::Bool(true))
        )
    );
    machines.restart();
    reopened.act(|view, _, cx| view.request_refresh_workspace(cx));
    wait_saved(&mut reopened, &machines, 0);
    reopened.wait("the assigned number on the open page", |view| {
        matches!(&view.model().route, Route::Detail(task) if task.uid == created.uid && task.key.number > 0)
    });
    let tasks = server.load_project("work", today()).unwrap().tasks;
    assert_eq!(
        tasks
            .iter()
            .map(|row| row.summary.uid.as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        [
            created.uid.as_str(),
            existing.uid.as_str(),
            child.uid.as_str()
        ]
        .into()
    );
    assert_ne!(created.uid, to_delete.created.uid);
    assert_eq!(machines.work_files().len(), 3);
    let written = server.load_task_detail("work", &created.uid).unwrap().task;
    assert_eq!(written.title, "pack lunch and water");
    assert_eq!(written.body.trim(), "Bring a reusable bottle.");
    assert_eq!(written.fields.get("packed"), Some(&FieldValue::Bool(true)));
    assert_eq!(written.priority, Priority::High);
    assert_eq!(written.due.as_deref(), Some("2026-08-12"));
    assert_eq!(written.tags, ["trip"]);
    assert_eq!(written.state, "doing");
    assert_eq!(written.parent, TaskUid::parse(&existing.uid));
    assert_eq!(written.depends_on, [existing.uid]);
    let written_child = server.load_task_detail("work", &child.uid).unwrap().task;
    assert_eq!(written_child.state, "done");
    assert_eq!(written_child.parent, Some(written.uid));
    assert_eq!(machines.creates.load(Ordering::SeqCst), 12);
}

#[gpui::test]
fn a_silent_project_does_not_delay_other_projects_or_window_actions(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    for mode in [Mode::Serve, Mode::Delayed] {
        let (title, state) = if mode == Mode::Serve {
            ("quick", "doing")
        } else {
            ("slow", "done")
        };
        machines.set_mode(mode);
        if mode == Mode::Delayed {
            let requests = machines.requests.load(Ordering::SeqCst);
            desk.act(|view, _, cx| view.request_refresh_workspace(cx));
            desk.wait_for(
                "a request at the delayed server",
                Duration::from_secs(2),
                |_| machines.requests.load(Ordering::SeqCst) > requests,
            );
        }
        let started = Instant::now();
        let task = desk.task(WORK, "first of work");
        desk.act(|view, _, cx| {
            view.request_move_task(task.clone(), state.into(), cx);
            assert_eq!(view.model().detail_row(&task).unwrap().summary.state, state);
        });
        let elapsed = started.elapsed();
        eprintln!("{title} server: state shown in {elapsed:?}");
        assert!(elapsed < Duration::from_secs(2));
        if mode == Mode::Serve {
            wait_saved(&mut desk, &machines, 0);
        }
    }

    machines.set_mode(Mode::WorkPutHeld);
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    desk.wait("the silent project to accept a write", |_| {
        machines.faults.silent.load(Ordering::SeqCst) > 0
    });
    desk.act(|view, _, cx| {
        view.request_create_task(BASE.into(), draft("independent project"), cx);
        assert!(find(view, BASE, "independent project").is_some());
        view.request_refresh_workspace(cx);
    });
    desk.wait_for(
        "the independent project to receive its number",
        Duration::from_secs(8),
        |view| find(view, BASE, "independent project").is_some_and(|task| task.key.number > 0),
    );
    machines.stop();
    assert_eq!(machines.creates.load(Ordering::SeqCst), 3);
}

#[gpui::test]
fn a_foreground_refresh_cannot_hide_a_number_assigned_afterwards(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    machines.set_mode(Mode::WorkPutHeld);
    desk.act(|view, _, cx| {
        view.request_create_task(WORK.into(), draft("Print shipping labels"), cx);
    });
    let task = desk.wait_task(WORK, "Print shipping labels");
    assert_eq!(task.key.number, 0);
    desk.open_task(&task);
    desk.wait("the pending create request to reach the gateway", |_| {
        machines.faults.silent.load(Ordering::SeqCst) == 1
    });
    let cached_at = |view: &cadet_desktop::window::CadetWindow| {
        view.model()
            .project_snapshot(WORK)
            .and_then(|p| p.remote.as_ref()?.synced_ms)
    };
    let previous = desk.read(cached_at);
    desk.act(|view, _, cx| view.request_refresh_project(WORK, cx));
    desk.wait(
        "the foreground read to finish while the write waits",
        |view| cached_at(view) > previous,
    );
    machines.set_mode(Mode::Serve);
    desk.wait_for("the assigned number without another refresh", Duration::from_secs(3), |view| {
        matches!(&view.model().route, Route::Detail(open) if open.uid == task.uid && open.key.number > 0)
    });
    assert_eq!(machines.creates.load(Ordering::SeqCst), 2);
}

#[gpui::test]
fn a_dirty_editor_keeps_its_original_base_across_project_refresh(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let task = desk.task(WORK, "first of work");
    desk.open_task(&task);
    desk.type_title("my draft");
    machines.edit_work_file("first of work", "written by someone else");
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    desk.wait("the external change in the dirty editor", |view| {
        view.detail_editor()
            .is_some_and(|editor| editor.conflict.is_some())
    });
    desk.act(|view, window, cx| view.commit_detail_title(window, cx));
    desk.wait("the saved draft behind the conflict icon", |_| {
        Outbox::open(&machines.mac())
            .unwrap()
            .problems()
            .unwrap()
            .iter()
            .any(|issue| {
                issue
                    .change
                    .after()
                    .is_some_and(|task| task.title == "my draft")
            })
    });
    assert!(machines.work_files()[0].contains("written by someone else"));
}

#[gpui::test]
fn task_sync_can_take_back_a_change_and_wake_a_paused_project(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    machines.set_mode(Mode::WorkBusy);
    desk.act(|view, _, cx| {
        view.request_create_task(WORK.into(), draft("withdraw this order"), cx);
        view.request_create_task(WORK.into(), draft("send this order"), cx);
    });
    wait_saved(&mut desk, &machines, 2);
    let queue = Outbox::open(&machines.mac()).unwrap();
    let change = queue
        .waiting_changes()
        .unwrap()
        .into_iter()
        .find(|change| change.change.task().title == "withdraw this order")
        .unwrap();
    assert!(change.can_take_back);
    let future =
        jiff::Timestamp::from_millisecond(jiff::Timestamp::now().as_millisecond() + 30_000)
            .unwrap();
    desk.wait("the long artificial pause", |_| {
        cadet_sources::outbox::sync_project(&queue, &change.project, future, &|_| {})
            .is_ok_and(|step| matches!(step, cadet_app::outbox::SyncStep::Blocked { .. }))
    });
    desk.wait_control("titlebar-sync-status");
    desk.click("titlebar-sync-status");
    desk.wait_control(&format!("take-back-{}", change.id.as_str()));
    desk.click(&format!("take-back-{}", change.id.as_str()));
    desk.wait("a withdrawal to leave the workspace", |view| {
        find(view, WORK, "withdraw this order").is_none()
    });
    machines.set_mode(Mode::Serve);
    desk.click("sync-try-studio/work");
    desk.wait_for(
        "the paused edit to settle",
        Duration::from_secs(5),
        |view| find(view, WORK, "send this order").is_some_and(|task| task.key.number > 0),
    );
    assert_eq!(machines.work_files().len(), 2);
}

fn save_order_unseen_by_window(desk: &mut Desk, machines: &Machines) -> String {
    machines.set_mode(Mode::WorkBusy);
    let view = desk.view.clone();
    desk.cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.request_create_task(WORK.into(), draft("late order"), cx);
        })
    });
    let queue = Outbox::open(&machines.mac()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Some(change) = queue.waiting_changes().unwrap().first() {
            return format!("take-back-{}", change.id.as_str());
        }
        assert!(Instant::now() < deadline, "the order was never saved");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui::test]
fn a_saved_change_offers_its_control_once_the_window_hears_of_it(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let take_back = save_order_unseen_by_window(&mut desk, &machines);
    assert_eq!(desk.control_bounds("titlebar-sync-status"), None);
    desk.wait_control("titlebar-sync-status");
    desk.click("titlebar-sync-status");
    desk.wait_control(&take_back);
}

#[gpui::test]
#[should_panic(expected = "timed out waiting for the unheard change (`take-back-")]
fn a_control_for_a_change_the_window_never_hears_of_times_out(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let elsewhere = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let own = save_order_unseen_by_window(&mut desk, &machines);
    let mut other = Desk::with_source(&elsewhere, cx);
    ready(&mut other);
    let unheard = save_order_unseen_by_window(&mut other, &elsewhere);
    desk.wait_control("titlebar-sync-status");
    desk.click("titlebar-sync-status");
    desk.wait_control(&own);
    desk.wait_control_for("the unheard change", &unheard, Duration::from_millis(500));
}

#[gpui::test]
fn using_mine_while_refreshing_keeps_the_other_fields(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let task = desk.task(WORK, "first of work");
    let server = CadetService::new(machines.studio());
    server
        .change_task(
            "work",
            &task.uid,
            TaskChanges {
                title: Some("fresh title".into()),
                priority: Some(Priority::Low),
                ..Default::default()
            },
            &Default::default(),
            today(),
        )
        .unwrap();

    desk.act(|view, _, cx| {
        view.request_triage_update(
            task.clone(),
            TaskChanges {
                priority: Some(Priority::High),
                ..Default::default()
            },
            cx,
        )
    });
    desk.wait("the conflict to be projected", |view| {
        view.model()
            .detail_row(&task)
            .is_some_and(|row| row.summary.priority == Priority::Low)
            && Outbox::open(&machines.mac())
                .unwrap()
                .problems()
                .unwrap()
                .len()
                == 1
    });
    let issue = Outbox::open(&machines.mac())
        .unwrap()
        .problems()
        .unwrap()
        .remove(0);
    desk.click("titlebar-sync-status");
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    desk.click(&format!("sync-retry-{}", issue.id.as_str()));
    wait_saved(&mut desk, &machines, 0);
    desk.wait("both edits", |view| {
        view.model().detail_row(&task).is_some_and(|row| {
            row.summary.priority == Priority::High && row.summary.title == "fresh title"
        })
    });
    let written = server.load_task_detail("work", &task.uid).unwrap().task;
    assert_eq!(
        (written.title.as_str(), written.priority),
        ("fresh title", Priority::High)
    );
}

#[gpui::test]
fn use_mine_checks_the_value_shown_in_the_comparison(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let task = desk.task(WORK, "first of work");
    let server = CadetService::new(machines.studio());
    let set_title = |title: &str| {
        server
            .change_task(
                "work",
                &task.uid,
                TaskChanges {
                    title: Some(title.into()),
                    ..Default::default()
                },
                &Default::default(),
                today(),
            )
            .unwrap()
    };
    set_title("First server title");
    desk.act(|view, _, cx| {
        view.request_triage_update(
            task.clone(),
            TaskChanges {
                title: Some("My title".into()),
                ..Default::default()
            },
            cx,
        )
    });
    let queue = Outbox::open(&machines.mac()).unwrap();
    desk.wait_task(WORK, "First server title");
    let issue = queue.problems().unwrap().remove(0);
    desk.click("titlebar-sync-status");
    set_title("Newer server title");
    desk.click(&format!("sync-retry-{}", issue.id.as_str()));
    desk.wait_task(WORK, "Newer server title");
    let next = queue.problems().unwrap().remove(0);
    assert_ne!(next.id, issue.id);
    assert_eq!(next.retry_action, Some(ProblemResolution::UseMine));
    assert_eq!(
        server
            .load_task_detail("work", &task.uid)
            .unwrap()
            .task
            .title,
        "Newer server title"
    );
}

#[gpui::test]
fn when_the_server_knows_of_a_new_child_the_problem_offers_close_anyway(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let parent = desk.task(WORK, "first of work");
    let server = CadetService::new(machines.studio());
    let mut child = draft("unseen child");
    child.parent = TaskUid::parse(&parent.uid);
    server.create_task("work", child, today()).unwrap();

    desk.act(|view, _, cx| {
        view.request_complete_task(parent.clone(), cx);
        assert_eq!(
            view.model().detail_row(&parent).unwrap().summary.state,
            "done"
        );
    });
    desk.wait("the close question from the server", |_| {
        Outbox::open(&machines.mac())
            .unwrap()
            .problems()
            .unwrap()
            .iter()
            .any(|issue| issue.retry_action == Some(ProblemResolution::CloseAnyway))
    });
    let issue = Outbox::open(&machines.mac())
        .unwrap()
        .problems()
        .unwrap()
        .remove(0);
    desk.wait_control("titlebar-sync-status");
    desk.click("titlebar-sync-status");
    desk.wait_control(&format!("sync-retry-{}", issue.id.as_str()));
    desk.click(&format!("sync-retry-{}", issue.id.as_str()));
    desk.wait("the forced close to reach the server", |_| {
        server
            .load_task_detail("work", &parent.uid)
            .unwrap()
            .task
            .state
            == "done"
    });
    wait_saved(&mut desk, &machines, 0);
}

#[gpui::test]
fn an_offline_move_asks_for_its_hold_reason_before_saving(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    let config_file = machines.root().join("work/project.toml");
    let config = std::fs::read_to_string(&config_file).unwrap().replace(
        "states = [\"todo\", \"doing\", \"done\"]",
        "states = [\"todo\", \"doing\", \"blocked\", \"done\"]",
    );
    std::fs::write(&config_file, format!("{config}\n[rules]\nrequire_hold_reason = true\n\n[[fields]]\nname = \"hold_reason\"\ntype = \"str\"\n")).unwrap();
    machines.stop();
    machines.restart();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let task = desk.task(WORK, "first of work");
    machines.stop();
    desk.act(|view, _, cx| view.request_move_task(task.clone(), "blocked".into(), cx));
    assert_eq!(
        desk.read(|view| view
            .model()
            .detail_row(&task)
            .unwrap()
            .summary
            .state
            .clone()),
        "todo"
    );
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    desk.cx.simulate_input("Waiting for the delivery slip");
    desk.click("hold-reason-save");
    wait_saved(&mut desk, &machines, 1);
    let reason = FieldValue::Str("Waiting for the delivery slip".into());
    assert!(desk.read(|view| {
        let row = view.model().detail_row(&task).unwrap();
        row.summary.state == "blocked" && row.summary.fields.get("hold_reason") == Some(&reason)
    }));
    machines.restart();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    wait_saved(&mut desk, &machines, 0);
    let task = CadetService::new(machines.studio())
        .load_task_detail("work", &task.uid)
        .unwrap()
        .task;
    assert_eq!(task.state, "blocked");
    assert_eq!(task.fields.get("hold_reason"), Some(&reason));
}

#[gpui::test]
fn crashed_window_process(cx: &mut TestAppContext) {
    let Some(home) = std::env::var_os("CADET_WINDOW_CRASH_TEST_HOME").map(PathBuf::from) else {
        return;
    };
    let mut desk = Desk::open_home(home.clone(), cx);
    ready(&mut desk);
    desk.act(|view, _, cx| {
        view.request_create_task(WORK.into(), draft("saved across crash"), cx);
    });
    desk.wait("the queued create on disk", |view| {
        find(view, WORK, "saved across crash").is_some()
            && Outbox::open(&home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .len()
                == 1
    });
    std::fs::write(home.join("ready-to-stop-window"), "ready").unwrap();
    let (release, hold) = std::sync::mpsc::channel::<()>();
    let _ = hold.recv_timeout(Duration::from_secs(12));
    drop(release);
}

#[gpui::test]
fn a_real_window_process_can_die_before_the_request_or_before_its_answer(cx: &mut TestAppContext) {
    for arrived in [false, true] {
        let mut machines = Machines::new();
        let mut desk = Desk::with_source(&machines, cx);
        ready(&mut desk);
        desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
        assert!(desk.cx.windows().is_empty());
        drop(desk);
        machines.set_mode(if arrived {
            Mode::CreateUnanswered
        } else {
            Mode::Held
        });
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "task_sync::crashed_window_process",
                "--test-threads=4",
            ])
            .env("CADET_WINDOW_CRASH_TEST_HOME", machines.mac())
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let reached = loop {
            let ready = machines.mac().join("ready-to-stop-window").exists();
            let written = machines
                .work_files()
                .iter()
                .any(|text| text.contains("saved across crash"));
            if ready && written == arrived {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::park_timeout(Duration::from_millis(5));
        };
        let killed = child.kill();
        let status = child.wait().unwrap();
        assert!(
            reached,
            "child did not reach the crash boundary (arrived={arrived})"
        );
        killed.unwrap();
        assert!(!status.success());
        assert_eq!(
            machines.faults.task_puts_arrived.load(Ordering::SeqCst),
            1 + usize::from(arrived)
        );

        machines.stop();
        machines.set_mode(Mode::Serve);
        machines.restart();
        let mut desk = Desk::open(&machines, cx);
        desk.wait_task(WORK, "saved across crash");
        desk.act(|view, _, cx| view.request_refresh_workspace(cx));
        wait_saved(&mut desk, &machines, 0);
        desk.wait("the same new task with a number", |view| {
            find(view, WORK, "saved across crash").is_some_and(|task| task.key.number > 0)
        });
        assert_eq!(
            machines
                .work_files()
                .iter()
                .filter(|text| text.contains("saved across crash"))
                .count(),
            1
        );
        assert_eq!(machines.creates.load(Ordering::SeqCst), 2);
        desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
        assert!(desk.cx.windows().is_empty());
    }
}

#[gpui::test]
fn mixes_window_actions_with_lost_answers_until_the_server_and_list_agree(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let initial = desk.task(WORK, "first of work");
    let mut expected = std::collections::BTreeMap::new();
    let mut random = 17_u64;
    machines.set_mode(Mode::WorkBusy);
    for n in 0..15 {
        random = random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let number = (random >> 25) % 4;
        let title = format!("order {n}");
        let priority = [
            Priority::High,
            Priority::Low,
            Priority::Normal,
            Priority::High,
        ][number as usize]
            .clone();
        let done = number == 0;
        let tags = vec![format!("batch-{number}")];
        desk.act(|view, _, cx| {
            view.request_create_task(WORK.into(), draft(&title), cx);
            let task = find(view, WORK, &title).unwrap();
            view.request_triage_update(
                task.clone(),
                TaskChanges {
                    priority: Some(priority.clone()),
                    ..Default::default()
                },
                cx,
            );
            view.request_tag_change(
                task.clone(),
                TagChange {
                    add: tags.clone(),
                    remove: Vec::new(),
                },
                cx,
            );
            if done {
                view.request_complete_task(task.clone(), cx);
            }
            let row = view.model().detail_row(&task).unwrap();
            assert_eq!(row.summary.tags, tags);
            assert_eq!(row.summary.priority, priority);
            assert_eq!(row.is_terminal, done);
            expected.insert(task.uid, (title, priority, tags, done));
        });
    }
    desk.act(|view, _, cx| {
        view.request_delete_task(initial, cx);
    });
    desk.wait("the project to report busy", |_| {
        machines.faults.busy.load(Ordering::SeqCst) > 0
    });
    machines.set_mode(Mode::LoseWriteAnswer);
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    desk.wait("a successful write whose answer was lost", |_| {
        machines.faults.lost.load(Ordering::SeqCst) > 0
    });
    machines.set_mode(Mode::Serve);
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    wait_drained(&mut desk, &machines);
    let show = |snapshot: cadet_desktop::service::ProjectSnapshot| {
        snapshot
            .tasks
            .into_iter()
            .map(|row| {
                (
                    row.summary.uid,
                    (
                        row.summary.title,
                        row.summary.priority,
                        row.summary.tags,
                        row.is_terminal,
                    ),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let actual = CadetService::new(machines.studio())
        .load_project("work", today())
        .unwrap();
    assert_eq!(show(actual), expected);
    assert_eq!(
        desk.read(|view| show(view.model().project_snapshot(WORK).unwrap().clone())),
        expected
    );
    assert_eq!(
        Outbox::open(&machines.mac())
            .unwrap()
            .problems()
            .unwrap()
            .len(),
        0
    );
}

#[gpui::test]
fn a_deleted_task_surfaces_a_problem_and_drop_requires_confirmation(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let task = desk.task(WORK, "first of work");
    CadetService::new(machines.studio())
        .delete_task("work", &task.uid, today())
        .unwrap();
    desk.act(|view, _, cx| {
        view.request_triage_update(
            task.clone(),
            TaskChanges {
                priority: Some(Priority::High),
                ..Default::default()
            },
            cx,
        );
        assert_eq!(
            view.model().detail_row(&task).unwrap().summary.priority,
            Priority::High
        );
    });
    desk.wait("the deleted-task problem", |_| {
        Outbox::open(&machines.mac())
            .unwrap()
            .problems()
            .unwrap()
            .iter()
            .any(|issue| {
                issue.reason == "the task was deleted on the server"
                    && issue.change.task().uid.as_str() == task.uid
                    && issue.retry_action.is_none()
            })
    });
    desk.wait("the task to leave the list", |view| {
        view.model().detail_row(&task).is_none()
    });
    desk.click("titlebar-sync-status");
    let id = Outbox::open(&machines.mac())
        .unwrap()
        .problems()
        .unwrap()
        .remove(0)
        .id;
    desk.click(&format!("sync-drop-{}", id.as_str()));
    assert_eq!(
        Outbox::open(&machines.mac())
            .unwrap()
            .problems()
            .unwrap()
            .len(),
        1
    );
    desk.click("sync-confirm-drop");
    desk.wait("confirmed drop", |_| {
        Outbox::open(&machines.mac())
            .unwrap()
            .problems()
            .unwrap()
            .is_empty()
    });
}

struct IdentityServer {
    _dir: tempfile::TempDir,
    server_home: PathBuf,
    client_home: PathBuf,
    addr: std::net::SocketAddr,
    requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    revoked_tokens: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    legacy_404_identity: bool,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

const ID_ALICE_TOK_1: &str = "desktop-sync-alice-tok-1";
const ID_ALICE_TOK_2: &str = "desktop-sync-alice-tok-2";
const ID_BOB_TOK: &str = "desktop-sync-bob-tok-3";
const ID_BOT_TOK: &str = "desktop-sync-bot-tok-4";

impl IdentityServer {
    fn start() -> Self {
        Self::start_with_mode(false)
    }

    fn start_legacy_404() -> Self {
        Self::start_with_mode(true)
    }

    fn start_with_mode(legacy_404_identity: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let server_home = root.join("server-home");
        let work_dir = root.join("work");
        let client_home = root.join("client-home");
        std::fs::create_dir_all(&server_home).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&client_home).unwrap();

        std::fs::write(
            work_dir.join("project.toml"),
            "[project]\nid = \"work\"\nname = \"Work\"\nprefix = \"WRK\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
        std::fs::write(
            server_home.join("config.toml"),
            format!(
                "default = \"work\"\n\n[projects.work]\npath = \"{}\"\nbackend = \"markdown\"\n",
                work_dir.display()
            ),
        )
        .unwrap();

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let revoked_tokens =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let mut srv = Self {
            _dir: dir,
            server_home,
            client_home,
            addr,
            requests,
            revoked_tokens,
            legacy_404_identity,
            shutdown: None,
            thread: None,
        };
        srv.restart();
        srv
    }

    fn revoke_token(&self, token: &str) {
        self.revoked_tokens
            .lock()
            .unwrap()
            .insert(token.to_string());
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

    fn restart(&mut self) {
        self.stop();
        let addr = self.addr;
        let server_home = self.server_home.clone();
        let requests = std::sync::Arc::clone(&self.requests);
        let revoked_tokens = std::sync::Arc::clone(&self.revoked_tokens);
        let legacy_404_identity = self.legacy_404_identity;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let policy = cadet_server::auth::IdentitiesPolicy {
                    retired: vec![],
                    identities: vec![
                        cadet_server::auth::IdentityRule {
                            id: "alice".into(),
                            kind: cadet_server::auth::ActorKind::Individual,
                            token_envs: vec!["TOK_A1".into(), "TOK_A2".into()],
                        },
                        cadet_server::auth::IdentityRule {
                            id: "bob".into(),
                            kind: cadet_server::auth::ActorKind::Individual,
                            token_envs: vec!["TOK_B".into()],
                        },
                        cadet_server::auth::IdentityRule {
                            id: "ci-bot".into(),
                            kind: cadet_server::auth::ActorKind::Automated,
                            token_envs: vec!["TOK_BOT".into()],
                        },
                    ],
                };
                let auth = cadet_server::auth::AuthRegistry::from_policy(
                    Some(TOKEN),
                    &policy,
                    |k| match k {
                        "TOK_A1" => Some(ID_ALICE_TOK_1.into()),
                        "TOK_A2" => Some(ID_ALICE_TOK_2.into()),
                        "TOK_B" => Some(ID_BOB_TOK.into()),
                        "TOK_BOT" => Some(ID_BOT_TOK.into()),
                        _ => None,
                    },
                )
                .unwrap();
                let storage = std::sync::Arc::new(
                    cadet_server::storage::configured::ConfiguredStorage::open(server_home, None)
                        .unwrap(),
                );
                let router = cadet_server::http::build_router(
                    cadet_server::http::AppState::with_auth(storage, auth, 2 << 20),
                )
                .layer(axum::middleware::from_fn(
                    move |req: axum::extract::Request, next: axum::middleware::Next| {
                        let requests = std::sync::Arc::clone(&requests);
                        let revoked_tokens = std::sync::Arc::clone(&revoked_tokens);
                        async move {
                            use axum::response::IntoResponse as _;
                            requests.fetch_add(1, Ordering::SeqCst);
                            let revoked = req
                                .headers()
                                .get(axum::http::header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                .and_then(|v| v.strip_prefix("Bearer "))
                                .is_some_and(|tok| revoked_tokens.lock().unwrap().contains(tok));
                            if revoked {
                                return (
                                    axum::http::StatusCode::UNAUTHORIZED,
                                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                                    r#"{"code":"unauthorized","message":"token revoked"}"#,
                                )
                                    .into_response();
                            }
                            if legacy_404_identity && req.uri().path() == "/v1/identity" {
                                return (
                                    axum::http::StatusCode::NOT_FOUND,
                                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                                    r#"{"code":"not_found","message":"route not found"}"#,
                                )
                                    .into_response();
                            }
                            next.run(req).await
                        }
                    },
                ));
                let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
                ready_tx.send(()).unwrap();
                tokio::select! {
                    _ = async { axum::serve(listener, router).await } => {}
                    _ = shutdown_rx => {}
                }
            });
            rt.shutdown_background();
        });
        ready_rx.recv().unwrap();
        self.shutdown = Some(shutdown_tx);
        self.thread = Some(thread);
    }

    // An attempt locks its project before it reads the token, and can outlive the window.
    fn wait_for_sends_to_end(&self) {
        let locks: Vec<_> = std::fs::read_dir(self.client_home.join("outbox"))
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                let name = entry.file_name().into_string().unwrap();
                name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .map(|entry| std::fs::File::open(entry.path()).unwrap())
            .collect();
        assert!(!locks.is_empty(), "no project lock in the outbox");
        let started = Instant::now();
        for lock in locks {
            while let Err(error) = lock.try_lock() {
                assert!(
                    matches!(error, std::fs::TryLockError::WouldBlock),
                    "{error}"
                );
                assert!(
                    started.elapsed() < Duration::from_secs(25),
                    "timed out waiting for the closed window to stop sending"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn open_desk(&self, cx: &mut TestAppContext) -> Desk {
        use gpui::{AppContext as _, VisualTestContext};
        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let config = cadet_desktop::DesktopConfig {
            cadet_home: self.client_home.clone(),
            enable_global_hotkeys: false,
            enable_watcher: false,
            watcher_poll_interval: None,
        };
        let mut slot = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| {
                let mut win = cadet_desktop::window::CadetWindow::new(config, window, cx);
                win.set_today_override(Some(today()));
                win
            });
            slot = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        Desk {
            view: slot.unwrap(),
            cx: VisualTestContext::from_window(window.into(), cx),
        }
    }
}

impl Drop for IdentityServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[gpui::test]
fn named_source_individual_identity_edits_restart_deliver_and_refuse_identity_change(
    cx: &mut TestAppContext,
) {
    use cadet_desktop::remote::{Secret, SourceForm};

    let mut srv = IdentityServer::start();
    let server_svc = CadetService::new(srv.server_home.clone());
    let created = server_svc
        .create_task("work", draft("Initial named task"), today())
        .unwrap()
        .created;

    let client_svc = CadetService::new(srv.client_home.clone());
    client_svc
        .save_source(
            SourceForm {
                name: "team".into(),
                kind: cadet_registry::CADET_SOURCE.into(),
                url: srv.url(),
                account: None,
                token: Some(Secret::new(ID_ALICE_TOK_1)),
                token_env: None,
                projects: None,
                exclude: Vec::new(),
                replace: false,
            },
            &|_| {},
        )
        .unwrap();

    let mut desk = srv.open_desk(cx);
    desk.wait("named source ready as alice", |w| {
        w.model()
            .project_snapshot("team/work")
            .and_then(|p| p.remote.as_ref())
            .is_some_and(|r| r.queue.enabled())
            && find(w, "team/work", "Initial named task").is_some()
            && w.active_requests() == 0
    });

    let project = Registry::load_from(srv.client_home.clone())
        .unwrap()
        .source_project("team", "work")
        .unwrap();
    let alice_target = cadet_sources::outbox::target_for_identity(&project, Some("alice")).unwrap();
    let bob_target = cadet_sources::outbox::target_for_identity(&project, Some("bob")).unwrap();
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot("team/work")
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .queue
                .target()
                .cloned()
        }),
        Some(alice_target.clone())
    );

    let task = desk.task("team/work", "Initial named task");
    desk.open_task(&task);
    srv.stop();

    let requests_while_stopped = srv.requests.load(Ordering::SeqCst);
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Alice offline edit", window, cx)
        });
        view.commit_detail_title(window, cx);
    });
    desk.wait("alice edit saved in alice outbox", |w| {
        w.active_requests() == 0
            && find(w, "team/work", "Alice offline edit").is_some()
            && Outbox::open(&srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .iter()
                .any(|c| c.project == alice_target)
    });
    desk.cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    assert_eq!(srv.requests.load(Ordering::SeqCst), requests_while_stopped);

    desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
    drop(desk);

    let mut desk = srv.open_desk(cx);
    desk.wait("offline restart projects alice edit", |w| {
        find(w, "team/work", "Alice offline edit").is_some()
    });
    desk.open_task(&task);
    assert_eq!(
        desk.read(|w| w.detail_editor().unwrap().detail.task.title.clone()),
        "Alice offline edit"
    );
    assert_eq!(srv.requests.load(Ordering::SeqCst), requests_while_stopped);

    cadet_sources::credentials::save_source_token(
        &srv.client_home,
        "team",
        &srv.url(),
        ID_ALICE_TOK_2,
    )
    .unwrap();
    srv.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("alice rotated token delivers edit", |w| {
        w.active_requests() == 0
            && Outbox::open(&srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .is_empty()
    });
    assert_eq!(
        server_svc
            .load_task_detail("work", &created.uid)
            .unwrap()
            .task
            .title,
        "Alice offline edit"
    );

    srv.stop();
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Alice refused under bob", window, cx)
        });
        view.commit_detail_title(window, cx);
    });
    desk.wait("second alice edit queued", |w| {
        w.active_requests() == 0
            && Outbox::open(&srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .len()
                == 1
    });
    desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
    drop(desk);

    cadet_sources::credentials::save_source_token(&srv.client_home, "team", &srv.url(), ID_BOB_TOK)
        .unwrap();
    srv.wait_for_sends_to_end();
    srv.restart();
    let mut desk = srv.open_desk(cx);
    desk.wait("identity switch refuses alice edit and binds bob", |w| {
        Outbox::open(&srv.client_home)
            .unwrap()
            .problems()
            .unwrap()
            .iter()
            .any(|p| {
                p.project == alice_target
                    && p.reason
                        .contains("source `team` now authenticates as identity `bob`")
            })
            && w.model()
                .project_snapshot("team/work")
                .and_then(|p| p.remote.as_ref())
                .and_then(|r| r.queue.target())
                == Some(&bob_target)
            && find(w, "team/work", "Alice offline edit").is_some()
            && find(w, "team/work", "Alice refused under bob").is_none()
            && w.active_requests() == 0
    });
    assert_eq!(
        server_svc
            .load_task_detail("work", &created.uid)
            .unwrap()
            .task
            .title,
        "Alice offline edit"
    );
    desk.wait_control("titlebar-sync-status");
    desk.click("titlebar-sync-status");
    let refused_id = Outbox::open(&srv.client_home)
        .unwrap()
        .problems()
        .unwrap()
        .into_iter()
        .find(|p| p.project == alice_target)
        .unwrap()
        .id;
    desk.wait_control(&format!("sync-drop-{}", refused_id.as_str()));
    desk.click(&format!("sync-drop-{}", refused_id.as_str()));
    desk.click("sync-confirm-drop");
    desk.wait("refused problem dropped from sync page", |_| {
        Outbox::open(&srv.client_home)
            .unwrap()
            .problems()
            .unwrap()
            .is_empty()
    });
}

#[gpui::test]
fn explicit_remote_individual_identity_edits_restart_deliver_and_refuse_identity_change(
    cx: &mut TestAppContext,
) {
    let mut srv = IdentityServer::start();
    let server_svc = CadetService::new(srv.server_home.clone());
    let created = server_svc
        .create_task("work", draft("Initial explicit task"), today())
        .unwrap()
        .created;

    let mut reg = Registry::load_from(srv.client_home.clone()).unwrap();
    let orders = Project {
        id: "orders".into(),
        backend: BackendKind::Remote,
        url: Some(srv.url()),
        remote_project: Some("work".into()),
        path: None,
        place: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    };
    reg.upsert_project(orders.clone());
    reg.save().unwrap();
    cadet_sources::credentials::save_project_token(
        &srv.client_home,
        "orders",
        &srv.url(),
        ID_ALICE_TOK_1,
    )
    .unwrap();

    let alice_target = cadet_sources::outbox::target_for_identity(&orders, Some("alice")).unwrap();
    let bob_target = cadet_sources::outbox::target_for_identity(&orders, Some("bob")).unwrap();

    let mut desk = srv.open_desk(cx);
    desk.wait("explicit remote ready as alice", |w| {
        w.model()
            .project_snapshot("orders")
            .and_then(|p| p.remote.as_ref())
            .and_then(|r| r.queue.target())
            == Some(&alice_target)
            && find(w, "orders", "Initial explicit task").is_some()
            && w.active_requests() == 0
    });

    let task = desk.task("orders", "Initial explicit task");
    desk.open_task(&task);
    srv.stop();

    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Explicit alice offline", window, cx)
        });
        view.commit_detail_title(window, cx);
    });
    desk.wait("explicit edit queued under alice", |w| {
        w.active_requests() == 0
            && Outbox::open(&srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .iter()
                .any(|c| c.project == alice_target)
    });
    desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
    drop(desk);

    let mut desk = srv.open_desk(cx);
    desk.wait("offline restart projects explicit alice edit", |w| {
        find(w, "orders", "Explicit alice offline").is_some()
    });
    desk.open_task(&task);
    assert_eq!(
        desk.read(|w| w.detail_editor().unwrap().detail.task.title.clone()),
        "Explicit alice offline"
    );

    cadet_sources::credentials::save_project_token(
        &srv.client_home,
        "orders",
        &srv.url(),
        ID_ALICE_TOK_2,
    )
    .unwrap();
    srv.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("explicit rotated alice token delivers", |w| {
        w.active_requests() == 0
            && Outbox::open(&srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .is_empty()
    });
    assert_eq!(
        server_svc
            .load_task_detail("work", &created.uid)
            .unwrap()
            .task
            .title,
        "Explicit alice offline"
    );

    srv.stop();
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Explicit refused under bob", window, cx)
        });
        view.commit_detail_title(window, cx);
    });
    desk.wait("second explicit edit queued", |w| {
        w.active_requests() == 0
            && Outbox::open(&srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .len()
                == 1
    });
    desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
    drop(desk);

    cadet_sources::credentials::save_project_token(
        &srv.client_home,
        "orders",
        &srv.url(),
        ID_BOB_TOK,
    )
    .unwrap();
    srv.wait_for_sends_to_end();
    srv.restart();
    let mut desk = srv.open_desk(cx);
    desk.wait(
        "explicit identity change refuses alice and binds bob",
        |w| {
            Outbox::open(&srv.client_home)
                .unwrap()
                .problems()
                .unwrap()
                .iter()
                .any(|p| {
                    p.project == alice_target
                        && p.reason
                            .contains("remote project `orders` now authenticates as identity `bob`")
                })
                && w.model()
                    .project_snapshot("orders")
                    .and_then(|p| p.remote.as_ref())
                    .and_then(|r| r.queue.target())
                    == Some(&bob_target)
                && find(w, "orders", "Explicit alice offline").is_some()
                && find(w, "orders", "Explicit refused under bob").is_none()
                && w.active_requests() == 0
        },
    );
    assert_eq!(
        server_svc
            .load_task_detail("work", &created.uid)
            .unwrap()
            .task
            .title,
        "Explicit alice offline"
    );
}

#[gpui::test]
fn live_source_save_switches_identity_and_shared_token_without_restart(cx: &mut TestAppContext) {
    use cadet_desktop::remote::{Secret, SourceForm};

    let mut srv = IdentityServer::start();
    let server_svc = CadetService::new(srv.server_home.clone());
    let created = server_svc
        .create_task("work", draft("Live switch base"), today())
        .unwrap()
        .created;

    let url = srv.url();
    let form_with = |token: &str, replace: bool| SourceForm {
        name: "team".into(),
        kind: cadet_registry::CADET_SOURCE.into(),
        url: url.clone(),
        account: None,
        token: Some(Secret::new(token)),
        token_env: None,
        projects: None,
        exclude: Vec::new(),
        replace,
    };

    let client_svc = CadetService::new(srv.client_home.clone());
    client_svc
        .save_source(form_with(ID_ALICE_TOK_1, false), &|_| {})
        .unwrap();

    let project = Registry::load_from(srv.client_home.clone())
        .unwrap()
        .source_project("team", "work")
        .unwrap();
    let alice_target = cadet_sources::outbox::target_for_identity(&project, Some("alice")).unwrap();
    let bob_target = cadet_sources::outbox::target_for_identity(&project, Some("bob")).unwrap();
    let shared_target = cadet_sources::outbox::target(&project).unwrap();

    let mut desk = srv.open_desk(cx);
    desk.wait("live desk bound to alice", |w| {
        w.model()
            .project_snapshot("team/work")
            .and_then(|p| p.remote.as_ref())
            .and_then(|r| r.queue.target())
            == Some(&alice_target)
            && find(w, "team/work", "Live switch base").is_some()
            && w.active_requests() == 0
    });

    let task = desk.task("team/work", "Live switch base");
    desk.open_task(&task);
    srv.stop();
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Alice live queued", window, cx)
        });
        view.commit_detail_title(window, cx);
    });
    desk.wait("alice edit waiting", |w| {
        w.active_requests() == 0
            && Outbox::open(&srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .iter()
                .any(|c| c.project == alice_target)
    });

    srv.revoke_token(ID_ALICE_TOK_1);
    srv.restart();
    let bob_form = form_with(ID_BOB_TOK, true);
    desk.act(|w, _, cx| {
        let _ = w.request_save_source(bob_form, cx);
    });
    desk.wait(
        "live switch from alice to bob refuses alice and binds bob",
        |w| {
            w.model()
                .project_snapshot("team/work")
                .and_then(|p| p.remote.as_ref())
                .and_then(|r| r.queue.target())
                == Some(&bob_target)
                && Outbox::open(&srv.client_home)
                    .unwrap()
                    .problems()
                    .unwrap()
                    .iter()
                    .any(|p| {
                        p.project == alice_target
                            && p.reason
                                .contains("source `team` now authenticates as identity `bob`")
                    })
                && w.active_requests() == 0
        },
    );
    assert_eq!(
        server_svc
            .load_task_detail("work", &created.uid)
            .unwrap()
            .task
            .title,
        "Live switch base"
    );
    let alice_problem = Outbox::open(&srv.client_home)
        .unwrap()
        .problems()
        .unwrap()
        .pop()
        .unwrap();
    Outbox::open(&srv.client_home)
        .unwrap()
        .resolve(
            &alice_problem.id,
            cadet_app::outbox::ProblemResolution::Drop,
        )
        .unwrap();

    desk.open_task(&task);
    srv.stop();
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Bob live queued", window, cx)
        });
        view.commit_detail_title(window, cx);
    });
    desk.wait("bob edit waiting", |w| {
        w.active_requests() == 0
            && Outbox::open(&srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .iter()
                .any(|c| c.project == bob_target)
    });

    srv.revoke_token(ID_BOB_TOK);
    srv.restart();
    let shared_form = form_with(TOKEN, true);
    desk.act(|w, _, cx| {
        let _ = w.request_save_source(shared_form, cx);
    });
    desk.wait(
        "live switch from bob to shared refuses bob and binds shared",
        |w| {
            w.model()
                .project_snapshot("team/work")
                .and_then(|p| p.remote.as_ref())
                .and_then(|r| r.queue.target())
                == Some(&shared_target)
                && Outbox::open(&srv.client_home)
                    .unwrap()
                    .problems()
                    .unwrap()
                    .iter()
                    .any(|p| {
                        p.project == bob_target
                            && p.reason
                                .contains("now authenticates with a shared or unidentified login")
                    })
                && w.active_requests() == 0
        },
    );
    let bob_problem = Outbox::open(&srv.client_home)
        .unwrap()
        .problems()
        .unwrap()
        .pop()
        .unwrap();
    Outbox::open(&srv.client_home)
        .unwrap()
        .resolve(&bob_problem.id, cadet_app::outbox::ProblemResolution::Drop)
        .unwrap();

    desk.open_task(&task);
    srv.stop();
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Shared live queued", window, cx)
        });
        view.commit_detail_title(window, cx);
    });
    desk.wait("shared edit waiting", |w| {
        w.active_requests() == 0
            && Outbox::open(&srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .iter()
                .any(|c| c.project == shared_target)
    });

    srv.revoke_token(TOKEN);
    srv.restart();
    let alice_form = form_with(ID_ALICE_TOK_2, true);
    desk.act(|w, _, cx| {
        let _ = w.request_save_source(alice_form, cx);
    });
    desk.wait(
        "live switch from shared to alice refuses shared and binds alice",
        |w| {
            w.model()
                .project_snapshot("team/work")
                .and_then(|p| p.remote.as_ref())
                .and_then(|r| r.queue.target())
                == Some(&alice_target)
                && Outbox::open(&srv.client_home)
                    .unwrap()
                    .problems()
                    .unwrap()
                    .iter()
                    .any(|p| {
                        p.project == shared_target
                            && p.reason.contains("does not match the earlier shared login")
                    })
                && w.active_requests() == 0
        },
    );
    assert_eq!(
        server_svc
            .load_task_detail("work", &created.uid)
            .unwrap()
            .task
            .title,
        "Live switch base"
    );
}

#[gpui::test]
fn automated_identity_and_older_server_without_identity_endpoint_bind_and_sync(
    cx: &mut TestAppContext,
) {
    use cadet_desktop::remote::{Secret, SourceForm};

    let mut bot_srv = IdentityServer::start();
    let bot_server_svc = CadetService::new(bot_srv.server_home.clone());
    let bot_created = bot_server_svc
        .create_task("work", draft("Bot initial"), today())
        .unwrap()
        .created;
    CadetService::new(bot_srv.client_home.clone())
        .save_source(
            SourceForm {
                name: "team".into(),
                kind: cadet_registry::CADET_SOURCE.into(),
                url: bot_srv.url(),
                account: None,
                token: Some(Secret::new(ID_BOT_TOK)),
                token_env: None,
                projects: None,
                exclude: Vec::new(),
                replace: false,
            },
            &|_| {},
        )
        .unwrap();
    let bot_project = Registry::load_from(bot_srv.client_home.clone())
        .unwrap()
        .source_project("team", "work")
        .unwrap();
    let bot_target =
        cadet_sources::outbox::target_for_identity(&bot_project, Some("ci-bot")).unwrap();

    let mut desk = bot_srv.open_desk(cx);
    desk.wait("automated identity bound", |w| {
        w.model()
            .project_snapshot("team/work")
            .and_then(|p| p.remote.as_ref())
            .and_then(|r| r.queue.target())
            == Some(&bot_target)
            && w.active_requests() == 0
    });
    let bot_task = desk.task("team/work", "Bot initial");
    desk.open_task(&bot_task);
    bot_srv.stop();
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Bot offline edit", window, cx)
        });
        view.commit_detail_title(window, cx);
    });
    desk.wait("bot offline edit queued", |w| {
        w.active_requests() == 0
            && Outbox::open(&bot_srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .iter()
                .any(|c| c.project == bot_target)
    });
    desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
    drop(desk);

    bot_srv.restart();
    let mut desk = bot_srv.open_desk(cx);
    desk.wait("bot edit delivered after restart", |w| {
        w.active_requests() == 0
            && Outbox::open(&bot_srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .is_empty()
    });
    assert_eq!(
        bot_server_svc
            .load_task_detail("work", &bot_created.uid)
            .unwrap()
            .task
            .title,
        "Bot offline edit"
    );
    desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
    drop(desk);

    let mut legacy_srv = IdentityServer::start_legacy_404();
    let legacy_server_svc = CadetService::new(legacy_srv.server_home.clone());
    let legacy_created = legacy_server_svc
        .create_task("work", draft("Legacy initial"), today())
        .unwrap()
        .created;
    CadetService::new(legacy_srv.client_home.clone())
        .save_source(
            SourceForm {
                name: "team".into(),
                kind: cadet_registry::CADET_SOURCE.into(),
                url: legacy_srv.url(),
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
    let legacy_project = Registry::load_from(legacy_srv.client_home.clone())
        .unwrap()
        .source_project("team", "work")
        .unwrap();
    let legacy_target = cadet_sources::outbox::target(&legacy_project).unwrap();

    let mut desk = legacy_srv.open_desk(cx);
    desk.wait("older 404 identity server binds shared target", |w| {
        w.model()
            .project_snapshot("team/work")
            .and_then(|p| p.remote.as_ref())
            .and_then(|r| r.queue.target())
            == Some(&legacy_target)
            && w.active_requests() == 0
    });
    let legacy_task = desk.task("team/work", "Legacy initial");
    desk.open_task(&legacy_task);
    legacy_srv.stop();
    desk.act(|view, window, cx| {
        let title = view.detail_editor().unwrap().title_input.clone();
        title.update(cx, |title, cx| {
            title.set_value("Legacy offline edit", window, cx)
        });
        view.commit_detail_title(window, cx);
    });
    desk.wait("legacy offline edit queued", |w| {
        w.active_requests() == 0
            && Outbox::open(&legacy_srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .iter()
                .any(|c| c.project == legacy_target)
    });
    desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
    drop(desk);

    legacy_srv.restart();
    let mut desk = legacy_srv.open_desk(cx);
    desk.wait("legacy edit delivered after restart", |w| {
        w.active_requests() == 0
            && Outbox::open(&legacy_srv.client_home)
                .unwrap()
                .waiting_changes()
                .unwrap()
                .is_empty()
    });
    assert_eq!(
        legacy_server_svc
            .load_task_detail("work", &legacy_created.uid)
            .unwrap()
            .task
            .title,
        "Legacy offline edit"
    );
}

#[gpui::test]
fn cli_credential_changes_clear_active_target_before_offline_desktop_startup(
    cx: &mut TestAppContext,
) {
    use cadet_desktop::remote::{Secret, SourceForm};

    let mut srv = IdentityServer::start();
    let server_svc = CadetService::new(srv.server_home.clone());
    server_svc
        .create_task("work", draft("Credential clear check"), today())
        .unwrap();

    CadetService::new(srv.client_home.clone())
        .save_source(
            SourceForm {
                name: "team".into(),
                kind: cadet_registry::CADET_SOURCE.into(),
                url: srv.url(),
                account: None,
                token: Some(Secret::new(ID_ALICE_TOK_1)),
                token_env: None,
                projects: None,
                exclude: Vec::new(),
                replace: false,
            },
            &|_| {},
        )
        .unwrap();
    let mut reg = Registry::load_from(srv.client_home.clone()).unwrap();
    let orders = Project {
        id: "orders".into(),
        backend: BackendKind::Remote,
        url: Some(srv.url()),
        remote_project: Some("work".into()),
        path: None,
        place: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    };
    reg.upsert_project(orders.clone());
    reg.save().unwrap();
    cadet_sources::credentials::save_project_token(
        &srv.client_home,
        "orders",
        &srv.url(),
        ID_ALICE_TOK_1,
    )
    .unwrap();

    let team_project = reg.source_project("team", "work").unwrap();
    let team_alice =
        cadet_sources::outbox::target_for_identity(&team_project, Some("alice")).unwrap();
    let orders_alice = cadet_sources::outbox::target_for_identity(&orders, Some("alice")).unwrap();

    let mut desk = srv.open_desk(cx);
    desk.wait("both named and explicit bound to alice", |w| {
        w.model()
            .project_snapshot("team/work")
            .and_then(|p| p.remote.as_ref())
            .and_then(|r| r.queue.target())
            == Some(&team_alice)
            && w.model()
                .project_snapshot("orders")
                .and_then(|p| p.remote.as_ref())
                .and_then(|r| r.queue.target())
                == Some(&orders_alice)
            && w.active_requests() == 0
    });
    desk.act(|view, window, cx| view.leave(Leave::CloseWindow, window, cx));
    drop(desk);

    let mut reg = Registry::load_from(srv.client_home.clone()).unwrap();
    cadet_sources::replace_source_token(&mut reg, "team", ID_BOB_TOK.into(), 50, &|_| {}).unwrap();
    cadet_sources::outbox::clear_explicit_project_active_target(&srv.client_home, "orders")
        .unwrap();
    cadet_sources::credentials::save_project_token(
        &srv.client_home,
        "orders",
        &srv.url(),
        ID_BOB_TOK,
    )
    .unwrap();
    srv.stop();

    let mut desk = srv.open_desk(cx);
    desk.wait(
        "offline restart stays unbound after token replacement",
        |w| {
            w.model().project_snapshot("team/work").is_some()
                && w.model().project_snapshot("orders").is_some()
                && w.active_requests() == 0
        },
    );
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot("team/work")
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .queue
                .clone()
        }),
        cadet_desktop::service::TaskQueue::Unknown
    );
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot("orders")
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .queue
                .clone()
        }),
        cadet_desktop::service::TaskQueue::Unknown
    );
}

struct DirectSave {
    _machines: Machines,
    service: CadetService,
    created: CreateOutcome,
}

fn direct_save() -> DirectSave {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    service.save_source(form(&machines), &|_| {}).unwrap();
    service.load_project(WORK, today()).unwrap();
    let mut input = draft("Draw a map");
    input.tags = vec!["paper".into()];
    let created = service.create_task(WORK, input, today()).unwrap();
    DirectSave {
        _machines: machines,
        service,
        created,
    }
}

fn saved_row<'a>(snapshot: &'a ProjectSnapshot, uid: &str) -> &'a TaskSummary {
    &snapshot
        .tasks
        .iter()
        .find(|row| row.summary.uid == uid)
        .unwrap()
        .summary
}

#[test]
fn a_direct_save_returns_the_recorded_queue_with_the_saved_task() {
    let saved = direct_save();
    let (snapshot, uid) = (&saved.created.snapshot, &saved.created.created.uid);
    let detail = saved.service.load_cached_detail(WORK, uid).unwrap();
    assert!(detail.outbox_target.is_some());
    assert_eq!(snapshot.outbox_target(), detail.outbox_target);
    assert!(detail.matches_snapshot(snapshot));
    let row = saved_row(snapshot, uid);
    assert_eq!(row.title, "Draw a map");
    assert_eq!(row.tags, ["paper"]);
}

#[test]
fn a_direct_edit_after_a_direct_save_returns_the_edited_task() {
    let saved = direct_save();
    let uid = &saved.created.created.uid;
    let queued = |snapshot: &ProjectSnapshot| {
        snapshot
            .remote
            .as_ref()
            .unwrap()
            .queue
            .task(&TaskUid::parse(uid).unwrap())
            .unwrap()
            .clone()
    };
    let changes = TaskChanges {
        title: Some("Draw a large map".into()),
        ..Default::default()
    };
    let edited = saved
        .service
        .update_task(
            WORK,
            uid,
            &cadet_core::revision(&queued(&saved.created.snapshot)),
            changes,
            today(),
        )
        .unwrap();
    assert!(edited.detail.matches_snapshot(&edited.snapshot));
    assert_eq!(saved_row(&edited.snapshot, uid).title, "Draw a large map");
    assert_eq!(
        cadet_core::revision(&queued(&edited.snapshot)),
        edited.detail.revision
    );
}

#[test]
fn direct_changes_return_the_recorded_queue() {
    let saved = direct_save();
    let service = &saved.service;
    let uid = &saved.created.created.uid;
    let target = saved.created.snapshot.outbox_target();
    assert!(target.is_some());
    let other = service
        .create_task(WORK, draft("Buy paper"), today())
        .unwrap()
        .created;
    let depends = service
        .add_dependency(WORK, uid, &other.key.to_string(), today())
        .unwrap();
    assert!(depends.detail.matches_snapshot(&depends.snapshot));
    assert_eq!(depends.snapshot.outbox_target(), target, "dependency");
    let moved = service
        .move_task(WORK, &other.uid, "doing", today())
        .unwrap();
    assert!(moved.detail.unwrap().matches_snapshot(&moved.snapshot));
    assert_eq!(moved.snapshot.outbox_target(), target, "state");
    let left = service.delete_task(WORK, uid, today()).unwrap();
    assert_eq!(left.outbox_target(), target, "delete");
}

struct UnreadQueue {
    machines: Machines,
    desk: Desk,
    queue: Outbox,
    page: cadet_desktop::service::TaskRef,
    target: cadet_app::outbox::OutboxProject,
}

impl UnreadQueue {
    // The page knows where its changes go. The refresh that tells the window is held.
    fn open(cx: &mut TestAppContext) -> Self {
        let machines = Machines::new();
        let service = CadetService::new(machines.mac());
        service.save_source(form(&machines), &|_| {}).unwrap();
        let page = service
            .create_task(WORK, draft("Draw a map"), today())
            .unwrap()
            .created;
        let target = service
            .load_project(WORK, today())
            .unwrap()
            .outbox_target()
            .unwrap();
        let queue = Outbox::open(&machines.mac()).unwrap();
        queue.clear_active_targets_for_source("studio").unwrap();
        machines.set_mode(Mode::Held);
        let mut desk = Desk::open(&machines, cx);
        desk.wait_task(WORK, "Draw a map");
        queue.record_project_target(&target, true).unwrap();
        desk.open_task(&page);
        let unread = Self {
            machines,
            desk,
            queue,
            page,
            target,
        };
        assert_eq!(unread.shown_target(), None);
        assert_eq!(
            unread
                .desk
                .read(|w| w.detail_editor().unwrap().detail.outbox_target.clone()),
            Some(unread.target.clone())
        );
        unread
    }

    fn shown_target(&self) -> Option<cadet_app::outbox::OutboxProject> {
        self.desk
            .read(|w| w.model().project_snapshot(WORK).unwrap().outbox_target())
    }

    fn save_title(&mut self, title: &str) {
        self.desk.type_title(title);
        self.desk
            .act(|w, window, cx| w.commit_detail_title(window, cx));
    }

    fn wait_queue_read(&mut self) {
        let target = self.target.clone();
        self.desk.wait("the queue to be read", |w| {
            w.active_requests() == 0
                && w.model().project_snapshot(WORK).unwrap().outbox_target() == Some(target.clone())
        });
    }
}

#[gpui::test]
fn a_change_is_saved_before_the_window_has_read_the_queue(cx: &mut TestAppContext) {
    let mut unread = UnreadQueue::open(cx);
    let page = unread.page.clone();
    unread
        .desk
        .act(|w, _, cx| w.request_move_task(page, "done".into(), cx));
    unread.machines.set_mode(Mode::Serve);
    unread.wait_queue_read();
    assert!(unread.machines.work_files()[0].contains("done"));
}

#[gpui::test]
fn a_second_edit_follows_a_save_the_queue_did_not_know_of(cx: &mut TestAppContext) {
    let mut unread = UnreadQueue::open(cx);
    let puts = Arc::clone(&unread.machines.faults);
    let before = puts.task_puts_arrived.load(Ordering::SeqCst);
    unread.save_title("Draw a large map");
    unread.machines.set_mode(Mode::WorkPutHeld);
    unread.desk.wait("the first save to arrive", |_| {
        puts.task_puts_arrived.load(Ordering::SeqCst) > before
    });
    unread.save_title("Draw a small map");
    unread.machines.set_mode(Mode::Serve);
    let machines = &unread.machines;
    unread.desk.wait("the second title to be saved", |w| {
        w.active_requests() == 0 && machines.work_files()[0].contains("Draw a small map")
    });
    assert!(unread.queue.problems().unwrap().is_empty());
}

#[gpui::test]
fn a_change_refused_for_a_waiting_one_keeps_its_text_and_can_be_sent_again(
    cx: &mut TestAppContext,
) {
    let mut unread = UnreadQueue::open(cx);
    let mut other = unread
        .desk
        .read(|w| w.detail_editor().unwrap().detail.task.clone());
    other.uid = TaskUid::generate();
    other.title = "Buy paper".into();
    unread.desk.type_title("Draw a large map");
    let (queue, target) = (&unread.queue, &unread.target);
    // In one step, as the window reads the queue by itself once it hears of the waiting change.
    unread.desk.act(|w, window, cx| {
        queue
            .enqueue(target, cadet_app::outbox::TaskChange::create(other))
            .unwrap();
        w.commit_detail_title(window, cx);
    });
    unread.machines.set_mode(Mode::WorkBusy);
    unread.wait_queue_read();
    assert!(
        unread.desk.toast().contains("still waiting to be sent"),
        "{}",
        unread.desk.toast()
    );
    assert_eq!(unread.desk.typed_title(), "Draw a large map");
    unread
        .desk
        .act(|w, window, cx| w.commit_detail_title(window, cx));
    wait_saved(&mut unread.desk, &unread.machines, 2);
}
