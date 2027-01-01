use crate::support::desk::{BASE, Desk, WORK, draft, form, today};
use crate::support::{Machines, Mode, write_project};
use cadet_app::outbox::Outbox;
use cadet_core::TaskUid;
use cadet_desktop::service::{CadetService, TaskQueue, TaskRef};
use cadet_desktop::state::{NavTarget, Route};
use cadet_registry::BackendKind;
use gpui::TestAppContext;
use gpui_component::WindowExt as _;

fn create(service: &CadetService, project: &str, title: &str, parent: Option<&TaskRef>) -> TaskRef {
    let mut input = draft(title);
    input.parent = parent.map(|p| TaskUid::parse(&p.uid).unwrap());
    service
        .create_task(project, input, today())
        .unwrap()
        .created
}

fn wait_progress(desk: &mut Desk, task: &TaskRef, label: &str) {
    desk.wait_for(
        &format!("the updated count {label}"),
        std::time::Duration::from_secs(5),
        |w| {
            w.model()
                .detail_row(task)
                .and_then(|row| row.progress)
                .is_some_and(|p| p.label() == label)
        },
    );
}

fn wait_dialog(desk: &mut Desk) {
    desk.wait("the worker response", |w| w.active_requests() == 0);
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    assert!(
        desk.cx.update(|window, cx| window.has_active_dialog(cx)),
        "{}",
        desk.describe()
    );
}

fn wait_page(desk: &mut Desk, target: &TaskRef) {
    desk.wait("the linked page", |w| {
        w.detail_editor()
            .is_some_and(|e| e.matches(&target.project_id, &target.uid))
    });
}

fn create_on_page(desk: &mut Desk, parent: &TaskRef, title: &str, remove: bool) -> TaskRef {
    desk.click("detail-add-sub-task");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    let form = desk.read(|w| w.quick_create_view().unwrap());
    form.read_with(&desk.cx, |f, _| {
        assert_eq!(f.selected_project_id(), parent.project_id);
        assert_eq!(f.parent().unwrap().uid.as_str(), parent.uid);
    });
    if remove {
        desk.click("create-remove-parent");
        assert!(form.read_with(&desk.cx, |f, _| f.parent().is_none()));
    }
    desk.cx.simulate_input(title);
    desk.keys("cmd-enter");
    let child = desk.wait_task(&parent.project_id, title);
    desk.wait("the form to close", |w| w.quick_create_view().is_none());
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    child
}

fn exercise_links(desk: &mut Desk, parent: &TaskRef) {
    desk.open_task(parent);
    let child = create_on_page(desk, parent, "Draw a map", false);
    wait_progress(desk, parent, "0 of 1");
    desk.wait("the child on the task page", |w| {
        w.detail_editor()
            .unwrap()
            .detail
            .hierarchy
            .sub_tasks
            .iter()
            .any(|c| c.uid == child.uid)
    });
    desk.click(&format!("detail-link-{}", child.uid));
    wait_page(desk, &child);
    desk.click(&format!("detail-link-{}", parent.uid));
    wait_page(desk, parent);
    let other = create_on_page(desk, parent, "Buy paper", true);
    assert!(desk.read(|w| {
        w.model()
            .detail_row(&other)
            .unwrap()
            .summary
            .parent
            .is_none()
    }));
    desk.click(&format!("detail-remove-sub-task-{}", child.uid));
    desk.wait_for(
        "the child to be detached",
        std::time::Duration::from_secs(5),
        |w| {
            w.model()
                .detail_row(&child)
                .unwrap()
                .summary
                .parent
                .is_none()
                && w.model().detail_row(parent).unwrap().progress.is_none()
                && w.detail_editor()
                    .unwrap()
                    .detail
                    .hierarchy
                    .sub_tasks
                    .is_empty()
        },
    );
    desk.open_task(&child);
    desk.click("detail-set-parent");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    desk.cx.simulate_input(&parent.key.to_string());
    desk.keys("enter");
    desk.wait_for(
        "the parent to be saved",
        std::time::Duration::from_secs(5),
        |w| {
            w.detail_editor()
                .unwrap()
                .detail
                .task
                .parent
                .as_ref()
                .is_some_and(|p| p.as_str() == parent.uid)
        },
    );
    wait_progress(desk, parent, "0 of 1");
    if parent.project_id == "own" {
        assert!(desk.read(|w| w.detail_editor().unwrap().detail.file_path.is_some()));
    }
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    desk.click("detail-remove-parent");
    desk.wait("the parent to be removed", |w| {
        w.detail_editor().unwrap().detail.task.parent.is_none()
    });
}

#[gpui::test]
fn local_page_adds_opens_and_detaches_sub_tasks(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    let parent = create(&service, "own", "Prepare a guide", None);
    for n in 2..=10 {
        let candidate = create(&service, "own", &format!("Draft {n}"), None);
        if n == 10 {
            service
                .change_task(
                    "own",
                    &candidate.uid,
                    cadet_app::TaskChanges {
                        due: Some(Some("2025-01-01".into())),
                        ..Default::default()
                    },
                    &Default::default(),
                    today(),
                )
                .unwrap();
        }
    }
    let mut desk = Desk::open(&machines, cx);
    exercise_links(&mut desk, &parent);
}

#[gpui::test]
fn server_page_adds_opens_and_detaches_sub_tasks(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let parent = desk.task(WORK, "first of work");
    exercise_links(&mut desk, &parent);
}

fn exercise_progress(desk: &mut Desk, root: &TaskRef, child: &TaskRef, leaf: &TaskRef) {
    wait_progress(desk, root, "0 of 2");
    desk.act(|w, window, cx| w.select_nav(NavTarget::Project(root.project_id.clone()), window, cx));
    desk.cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    let count = Box::leak(format!("sub-task-count-{}", root.uid).into_boxed_str());
    assert!(desk.cx.debug_bounds(count).is_some());
    desk.open_task(root);
    desk.click(&format!("detail-link-{}", child.uid));
    wait_page(desk, child);
    desk.click(&format!("detail-link-{}", leaf.uid));
    wait_page(desk, leaf);
    desk.keys("x");
    wait_progress(desk, root, "1 of 2");
    wait_progress(desk, child, "1 of 1");
    desk.click(&format!("detail-link-{}", child.uid));
    wait_page(desk, child);
    desk.keys("x");
    wait_progress(desk, root, "2 of 2");
    assert_eq!(
        desk.read(|w| w.model().detail_row(root).unwrap().summary.state),
        "todo"
    );
}

#[gpui::test]
fn local_counts_follow_a_grandchild_in_another_project(cx: &mut TestAppContext) {
    let machines = Machines::new();
    write_project(
        &machines.mac(),
        "other",
        "OTH",
        BackendKind::LocalDb,
        &machines.root().join("other.db"),
    );
    let service = CadetService::new(machines.mac());
    let root = create(&service, "own", "Prepare a guide", None);
    let child = create(&service, "other", "Draw a map", Some(&root));
    let leaf = create(&service, "own", "Check the route", Some(&child));
    let reg = cadet_registry::Registry::load_from(machines.mac()).unwrap();
    std::fs::remove_file(reg.index_path()).unwrap();
    let mut desk = Desk::open(&machines, cx);
    exercise_progress(&mut desk, &root, &child, &leaf);
}

#[gpui::test]
fn server_counts_follow_a_grandchild_in_another_project(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.studio());
    let root = create(&service, "work", "Prepare a guide", None);
    let child = create(&service, "base", "Draw a map", Some(&root));
    create(&service, "work", "Check the route", Some(&child));
    let mut desk = Desk::with_source(&machines, cx);
    let root = desk.task(WORK, "Prepare a guide");
    let child = desk.task(BASE, "Draw a map");
    let leaf = desk.task(WORK, "Check the route");
    exercise_progress(&mut desk, &root, &child, &leaf);
}

#[gpui::test]
fn every_close_route_asks_before_the_parent_moves(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let config = machines.root().join("own/project.toml");
    let text = std::fs::read_to_string(&config)
        .unwrap()
        .replace(
            "terminal = [\"done\"]",
            "terminal = [\"done\", \"archived\"]",
        )
        .replace(
            "states = [\"todo\", \"doing\", \"done\"]",
            "states = [\"todo\", \"doing\", \"done\", \"archived\"]",
        );
    std::fs::write(config, text).unwrap();
    let service = CadetService::new(machines.mac());
    let parent = create(&service, "own", "Prepare a guide", None);
    let child = create(&service, "own", "Draw a map", Some(&parent));
    let mut desk = Desk::open(&machines, cx);
    desk.act(|w, window, cx| w.select_task_row(parent.clone(), false, window, cx));
    let question =
        Box::leak(format!("close-question-Open sub-tasks: {} (todo)", child.key).into_boxed_str());
    let cancel = |desk: &mut Desk| {
        wait_dialog(desk);
        assert!(desk.cx.debug_bounds(question).is_some());
        desk.click("close-cancel");
        desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
        assert_eq!(
            desk.read(|w| w.model().detail_row(&parent).unwrap().summary.state),
            "todo"
        );
    };
    desk.click(&format!("task-status-own-{}", parent.uid));
    cancel(&mut desk);
    desk.keys("x");
    cancel(&mut desk);
    desk.keys("s");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    desk.click("state-opt-done");
    cancel(&mut desk);
    desk.open_task(&parent);
    desk.keys("x");
    cancel(&mut desk);
    desk.keys("s");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    desk.click("state-opt-archived");
    wait_dialog(&mut desk);
    desk.click("close-anyway");
    desk.wait("the parent to close", |w| {
        w.model().detail_row(&parent).unwrap().summary.state == "archived"
    });
    assert!(!desk.read(|w| w.model().detail_row(&child).unwrap().is_terminal));
}

#[gpui::test]
fn server_confirmation_and_delete_refusal_use_the_saved_children(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let parent = desk.task(WORK, "first of work");
    let service = CadetService::new(machines.mac());
    let child = create(&service, WORK, "Draw a map", Some(&parent));
    desk.act(|w, _, cx| w.request_refresh_project(WORK, cx));
    wait_progress(&mut desk, &parent, "0 of 1");
    desk.open_task(&parent);
    desk.click("detail-delete-btn");
    wait_dialog(&mut desk);
    desk.click("delete-confirm-btn");
    let queue = Outbox::open(&machines.mac()).unwrap();
    desk.wait("the delete refusal", |_| {
        !queue.problems().unwrap().is_empty()
    });
    let issue = queue.problems().unwrap().remove(0);
    assert!(issue.reason.contains(&child.key.to_string()));
    assert_eq!(issue.change.task().uid.as_str(), parent.uid);
    desk.wait_task(WORK, "first of work");
    desk.open_task(&parent);
    desk.keys("x");
    wait_dialog(&mut desk);
    desk.click("close-anyway");
    desk.wait("the parent to close", |w| {
        w.model().detail_row(&parent).unwrap().is_terminal
    });
    assert!(!desk.read(|w| w.model().detail_row(&child).unwrap().is_terminal));
}

#[gpui::test]
fn old_server_hides_hierarchy_controls(cx: &mut TestAppContext) {
    let machines = Machines::new();
    machines.set_mode(Mode::Legacy);
    let mut desk = Desk::with_source(&machines, cx);
    let task = desk.task(WORK, "first of work");
    desk.open_task(&task);
    desk.wait("server capability", |w| {
        w.detail_editor().unwrap().detail.parent_support == Some(false)
    });
    desk.cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    assert!(desk.cx.debug_bounds("detail-add-sub-task").is_none());
    assert!(desk.cx.debug_bounds("detail-set-parent").is_none());
    assert!(desk.read(|w| matches!(w.model().route, Route::Detail(_))));
}

#[gpui::test]
fn unreadable_peer_marks_the_count_and_parent(cx: &mut TestAppContext) {
    let machines = Machines::new();
    write_project(
        &machines.mac(),
        "other",
        "OTH",
        BackendKind::LocalDb,
        &machines.root().join("other.db"),
    );
    let service = CadetService::new(machines.mac());
    let root = create(&service, "own", "Prepare a guide", None);
    let other = create(&service, "other", "Draw a map", Some(&root));
    create(&service, "own", "Check the route", Some(&other));
    std::fs::rename(
        machines.root().join("other.toml"),
        machines.root().join("offline.toml"),
    )
    .unwrap();
    let mut desk = Desk::open(&machines, cx);
    wait_progress(&mut desk, &root, "0 of 2 · incomplete");
    let progress = desk.read(|w| w.model().detail_row(&root).unwrap().progress.unwrap());
    assert!(progress.explanation.contains("other"));
    desk.open_task(&root);
    desk.wait("the warning on the page", |w| {
        w.detail_editor()
            .unwrap()
            .detail
            .hierarchy
            .warnings
            .iter()
            .any(|s| s.contains("other"))
    });
    std::fs::rename(
        machines.root().join("offline.toml"),
        machines.root().join("other.toml"),
    )
    .unwrap();
    desk.act(|w, _, cx| w.request_refresh_project("other", cx));
    wait_progress(&mut desk, &root, "0 of 2");
}

#[gpui::test]
fn server_hints_survive_a_cached_read_without_requesting_the_hidden_project(
    cx: &mut TestAppContext,
) {
    let mut machines = Machines::new();
    machines.stop();
    let service = CadetService::new(machines.studio());
    let root = create(&service, "work", "Prepare a guide", None);
    create(&service, "work", "Draw a map", Some(&root));
    create(&service, "base", "Check the route", Some(&root));
    machines.restart_with(Some(&["work".into()]));
    let client = CadetService::new(machines.mac());
    client.save_source(form(&machines), &|_| {}).unwrap();
    let mut desk = Desk::open(&machines, cx);
    let parent = desk.wait_task(WORK, "Prepare a guide");
    wait_progress(&mut desk, &parent, "0 of 1 · incomplete");
    desk.wait("the source to settle", |w| w.active_requests() == 0);
    let requests = machines.requests.load(std::sync::atomic::Ordering::SeqCst);
    let cached = client.load_cached_detail(WORK, &parent.uid).unwrap();
    assert_eq!(cached.hierarchy.sub_tasks.len(), 1);
    assert!(cached.hierarchy.counts.unwrap().incomplete);
    assert_eq!(
        cached.hierarchy.warnings,
        ["sub-task counts may be incomplete: another project on this server is not shared"]
    );
    assert_eq!(
        requests,
        machines.requests.load(std::sync::atomic::Ordering::SeqCst)
    );
    desk.open_task(&parent);
    desk.wait("the warning on the page", |w| {
        w.detail_editor().unwrap().detail.hierarchy.warnings == cached.hierarchy.warnings
    });
}

#[gpui::test]
fn tab_reaches_sub_task_creation_on_an_empty_page(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    let parent = create(&service, "own", "Prepare a guide", None);
    let mut desk = Desk::open(&machines, cx);
    desk.cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    let count = Box::leak(format!("sub-task-count-{}", parent.uid).into_boxed_str());
    assert!(desk.cx.debug_bounds(count).is_none());
    desk.open_task(&parent);
    desk.cx.simulate_accessibility_activation();
    desk.cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    let mut reached = false;
    for _ in 0..80 {
        desk.keys("tab");
        desk.cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        let raw = desk
            .cx
            .update(|window, _| window.debug_a11y_tree_json())
            .expect("accessibility tree active");
        let tree: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let focused_id = tree
            .get("gpui_focus")
            .and_then(|k| k.as_str())
            .and_then(|k| tree.get("nodes").and_then(|n| n.get(k)))
            .and_then(|n| n.get("element_id"))
            .and_then(|id| id.as_str());
        if focused_id == Some("Name(\"detail-add-sub-task\")") {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab must reach detail-add-sub-task on empty page");
    let keystroke = gpui::Keystroke::parse("enter").unwrap();
    desk.cx.simulate_event(gpui::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    desk.cx.simulate_event(gpui::KeyUpEvent { keystroke });
    desk.cx.run_until_parked();
    assert!(desk.read(|w| w.quick_create_view().is_some()));
}

#[gpui::test]
fn finished_sub_tasks_fold_and_can_be_opened(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    let parent = create(&service, "own", "Prepare a guide", None);
    let mut last = None;
    for number in 1..=10 {
        let task = create(
            &service,
            "own",
            &format!("Check page {number}"),
            Some(&parent),
        );
        service.complete_task("own", &task.uid, today()).unwrap();
        last = Some(task);
    }
    let mut desk = Desk::open(&machines, cx);
    wait_progress(&mut desk, &parent, "10 of 10");
    desk.open_task(&parent);
    desk.cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    let child = last.unwrap();
    let id = Box::leak(format!("detail-link-{}", child.uid).into_boxed_str());
    assert!(desk.cx.debug_bounds(id).is_none());
    desk.click("detail-show-finished");
    desk.click(id);
    wait_page(&mut desk, &child);
}

#[gpui::test]
fn server_links_and_refusals_use_client_keys_across_projects(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    service.save_source(form(&machines), &|_| {}).unwrap();
    create(&service, WORK, "Prepare a guide", None);
    create(&service, BASE, "Draw a map", None);
    let mut reg = cadet_registry::Registry::load_from(machines.mac()).unwrap();
    for (project, prefix) in [(WORK, "BOOK"), (BASE, "MAP")] {
        reg.update(|reg| {
            reg.put_rename(
                project,
                &cadet_registry::ProjectRename {
                    prefix: Some(prefix.into()),
                    name: None,
                },
            )
        })
        .unwrap();
    }
    let mut desk = Desk::open(&machines, cx);
    desk.wait_synced();
    let parent = desk.task(WORK, "Prepare a guide");
    let child = desk.task(BASE, "Draw a map");
    assert_eq!(parent.key.to_string(), "BOOK-1");
    assert_eq!(child.key.to_string(), "MAP-1");
    desk.open_task(&child);
    desk.click("detail-set-parent");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    desk.cx.simulate_input("BOOK-1");
    desk.keys("enter");
    desk.wait_for(
        "the client parent key",
        std::time::Duration::from_secs(5),
        |w| {
            w.detail_editor()
                .unwrap()
                .detail
                .hierarchy
                .parent
                .as_ref()
                .is_some_and(|p| {
                    p.key.as_deref() == Some("BOOK-1") && p.project.as_deref() == Some(WORK)
                })
        },
    );
    wait_progress(&mut desk, &parent, "0 of 1");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    desk.click(&format!("detail-link-{}", parent.uid));
    desk.wait("the linked page with its sub-task", |w| {
        w.detail_editor().is_some_and(|e| {
            e.matches(WORK, &parent.uid)
                && e.detail
                    .hierarchy
                    .sub_tasks
                    .iter()
                    .any(|child| child.key == "MAP-1")
        })
    });
    desk.click("detail-add-sub-task");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    let form = desk.read(|w| w.quick_create_view().unwrap());
    assert_eq!(
        form.read_with(&desk.cx, |f, _| f.parent().unwrap().key.to_string()),
        "BOOK-1"
    );
    desk.keys("escape");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    desk.keys("x");
    wait_dialog(&mut desk);
    assert!(
        desk.cx
            .debug_bounds("close-question-Open sub-tasks: studio/base/MAP-1 (todo)")
            .is_some()
    );
    desk.click("close-cancel");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    desk.click("detail-delete-btn");
    wait_dialog(&mut desk);
    desk.click("delete-confirm-btn");
    let queue = Outbox::open(&machines.mac()).unwrap();
    desk.wait("the refusal", |_| !queue.problems().unwrap().is_empty());
    let issue = queue.problems().unwrap().remove(0);
    assert_eq!(issue.change.task().uid.as_str(), parent.uid);
    desk.wait_task(WORK, "Prepare a guide");
    desk.click("titlebar-sync-status");
    desk.wait_control(&format!("sync-drop-{}", issue.id.as_str()));
    let remote = desk.read(|w| {
        w.model()
            .project_snapshot(WORK)
            .unwrap()
            .remote
            .clone()
            .unwrap()
    });
    let reason = remote.names.display_hierarchy_refusal(&issue.reason);
    assert!(
        reason.contains("BOOK-1") && reason.contains("MAP-1"),
        "{reason}"
    );
    let id = Box::leak(format!("sync-reason-{reason}").into_boxed_str());
    desk.cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    assert!(desk.cx.debug_bounds(id).is_some(), "{reason}");
}

#[gpui::test]
fn hidden_links_are_explained_even_with_no_visible_children(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    machines.stop();
    let service = CadetService::new(machines.studio());
    let root = create(&service, "work", "Prepare a guide", None);
    create(&service, "base", "Draw a map", Some(&root));
    let separate = create(&service, "base", "Make a booklet", None);
    create(&service, "work", "Check the route", Some(&separate));
    machines.restart_with(Some(&["work".into()]));
    let client = CadetService::new(machines.mac());
    client.save_source(form(&machines), &|_| {}).unwrap();
    let mut desk = Desk::open(&machines, cx);
    let parent = desk.wait_task(WORK, "Prepare a guide");
    let child = desk.wait_task(WORK, "Check the route");
    wait_progress(&mut desk, &parent, "Incomplete");
    let progress = desk.read(|w| w.model().detail_row(&parent).unwrap().progress.unwrap());
    assert!(progress.explanation.contains("not shared"));
    desk.open_task(&parent);
    desk.wait("the explanation on the parent", |w| {
        let h = &w.detail_editor().unwrap().detail.hierarchy;
        h.sub_tasks.is_empty() && h.warnings == [progress.explanation.clone()]
    });
    desk.open_task(&child);
    desk.wait("the unshared parent", |w| {
        w.detail_editor()
            .unwrap()
            .detail
            .hierarchy
            .parent
            .as_ref()
            .is_some_and(|p| {
                p.key.is_none() && p.title.is_none() && p.reason == Some("not_loaded_yet")
            })
    });
    desk.cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    assert!(desk.cx.debug_bounds("Parent cannot be read.").is_some());
}

#[gpui::test]
fn unsaved_title_survives_a_child_change(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    let parent = create(&service, "own", "Prepare a guide", None);
    let child = create(&service, "own", "Draw a map", Some(&parent));
    let mut desk = Desk::open(&machines, cx);
    desk.open_task(&parent);
    desk.type_title("Draft guide");
    assert!(desk.read(|w| w.detail_has_unsaved_edits()));
    desk.act(|w, _, cx| {
        w.request_parent_change(child.clone(), TaskUid::parse(&parent.uid), None, cx)
    });
    desk.wait("the updated links beside the draft", |w| {
        w.detail_editor()
            .unwrap()
            .detail
            .hierarchy
            .sub_tasks
            .is_empty()
    });
    assert_eq!(desk.typed_title(), "Draft guide");
    assert!(desk.read(|w| w.detail_has_unsaved_edits()));
}

#[gpui::test]
fn a_stale_detach_preserves_the_new_parent(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    let parent = create(&service, "own", "Prepare a guide", None);
    let other = create(&service, "own", "Make a booklet", None);
    let child = create(&service, "own", "Draw a map", Some(&parent));
    let mut desk = Desk::open(&machines, cx);
    desk.open_task(&parent);
    {
        let reg = cadet_registry::Registry::load_from(machines.mac()).unwrap();
        let lock = cadet_registry::lock_project(&machines.mac(), "own", |_| {}).unwrap();
        let app = reg.open_local_app(reg.find("own").unwrap(), &lock).unwrap();
        app.set_parent(&child.key, &TaskUid::parse(&other.uid).unwrap())
            .unwrap();
    }
    desk.click(&format!("detail-remove-sub-task-{}", child.uid));
    desk.wait("the stale link refusal", |w| w.active_requests() == 0);
    assert!(desk.toast().contains("has changed"), "{}", desk.describe());
    let saved = service.load_task_detail("own", &child.uid).unwrap();
    assert_eq!(saved.task.parent, TaskUid::parse(&other.uid));
}

#[gpui::test]
fn a_close_question_interrupts_leaving(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    let parent = create(&service, "own", "Prepare a guide", None);
    create(&service, "own", "Draw a map", Some(&parent));
    let mut desk = Desk::open(&machines, cx);
    desk.act(|w, window, cx| {
        w.request_move_task(parent.clone(), "done".into(), cx);
        w.leave(cadet_desktop::views::leave::Leave::CloseWindow, window, cx);
    });
    wait_dialog(&mut desk);
    desk.click("close-cancel");
    assert_eq!(
        desk.read(|w| w.model().detail_row(&parent).unwrap().summary.state),
        "todo"
    );
}

#[gpui::test]
fn parent_rename_and_child_edits_refresh_only_the_linked_data(cx: &mut TestAppContext) {
    let machines = Machines::new();
    write_project(
        &machines.mac(),
        "other",
        "OTH",
        BackendKind::LocalDb,
        &machines.root().join("other.db"),
    );
    let service = CadetService::new(machines.mac());
    let parent = create(&service, "own", "Prepare a guide", None);
    let child = create(&service, "other", "Draw a map", Some(&parent));
    let prerequisite = create(&service, "other", "Buy paper", None);
    service
        .move_task("other", &prerequisite.uid, "done", today())
        .unwrap();
    service
        .add_dependency("own", &parent.uid, &prerequisite.uid, today())
        .unwrap();
    let mut desk = Desk::open(&machines, cx);
    desk.open_task(&child);
    let rename = |desk: &mut Desk, task: &TaskRef, title: &str| {
        service
            .change_task(
                &task.project_id,
                &task.uid,
                cadet_app::TaskChanges {
                    title: Some(title.into()),
                    ..Default::default()
                },
                &Default::default(),
                today(),
            )
            .unwrap();
        desk.act(|w, _, cx| w.request_refresh_project(&task.project_id, cx));
    };
    rename(&mut desk, &parent, "Prepare a booklet");
    desk.wait("the updated parent title", |w| {
        w.detail_editor()
            .unwrap()
            .detail
            .hierarchy
            .parent
            .as_ref()
            .and_then(|p| p.title.as_deref())
            == Some("Prepare a booklet")
    });
    rename(&mut desk, &child, "Draw a new map");
    desk.wait("sibling refresh to settle", |w| w.active_requests() == 0);
    assert!(desk.read(|w| w.model().detail_row(&parent).unwrap().is_eligible));
}

#[gpui::test]
fn remote_reparent_during_detach_refreshes_the_open_page(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.studio());
    let root = create(&service, "work", "Prepare a guide", None);
    let other = create(&service, "work", "Make a booklet", None);
    let child = create(&service, "base", "Draw a map", Some(&root));
    let mut desk = Desk::with_source(&machines, cx);
    let parent = desk.task(WORK, "Prepare a guide");
    let visible_child = desk.task(BASE, "Draw a map");
    desk.open_task(&parent);
    desk.wait("the original link", |w| {
        w.detail_editor()
            .unwrap()
            .detail
            .hierarchy
            .sub_tasks
            .iter()
            .any(|c| c.uid == child.uid)
    });
    let home = machines.studio();
    let key = child.key.clone();
    let new_parent = TaskUid::parse(&other.uid).unwrap();
    machines.before_next_change(move || {
        let reg = cadet_registry::Registry::load_from(home.clone()).unwrap();
        let lock = cadet_registry::lock_project(&home, "base", |_| {}).unwrap();
        let app = reg
            .open_local_app(reg.find("base").unwrap(), &lock)
            .unwrap();
        app.set_parent(&key, &new_parent).unwrap();
    });
    desk.click(&format!("detail-remove-sub-task-{}", visible_child.uid));
    desk.wait_for(
        "the new parent after the rejected detach",
        std::time::Duration::from_secs(5),
        |w| {
            w.model().detail_row(&visible_child).unwrap().summary.parent
                == TaskUid::parse(&other.uid)
                && w.detail_editor()
                    .unwrap()
                    .detail
                    .hierarchy
                    .sub_tasks
                    .is_empty()
        },
    );
    let saved = service.load_task_detail("base", &child.uid).unwrap();
    assert_eq!(saved.task.parent, TaskUid::parse(&other.uid));
}

#[gpui::test]
fn cross_project_sub_task_removal_follows_the_child_project_rights(cx: &mut TestAppContext) {
    use crate::support::a11y;

    let machines = Machines::legacy();
    let service = CadetService::new(machines.mac());
    service.save_source(form(&machines), &|_| {}).unwrap();
    let parent = create(&service, BASE, "Prepare a guide", None);
    let child = create(&service, WORK, "Draw a map", Some(&parent));
    let mut desk = Desk::open(&machines, cx);
    desk.wait_synced();
    desk.wait("the servers without queued changes", |w| {
        [WORK, BASE].iter().all(|id| {
            w.model()
                .project_snapshot(id)
                .and_then(|p| p.remote.as_ref())
                .is_some_and(|remote| matches!(remote.queue, TaskQueue::Unsupported))
        })
    });

    desk.open_task(&parent);
    desk.wait("the cross-project sub-task", |w| {
        w.detail_editor()
            .unwrap()
            .detail
            .hierarchy
            .sub_tasks
            .iter()
            .any(|item| item.uid.as_str() == child.uid)
    });
    assert!(
        desk.read(|w| w.model().detail_rights(WORK).parent),
        "the writable child project allows removing the sub-task link"
    );
    assert!(desk.read(|w| w.model().detail_rights(BASE).parent));

    desk.cx.simulate_accessibility_activation();
    let remove_id = format!("detail-remove-sub-task-{}", child.uid);
    let link_id = format!("detail-link-{}", child.uid);
    let tree = a11y::wait_for_tree(&mut desk.cx, "the sub-task controls", |tree| {
        a11y::find_node(tree, &remove_id).is_some()
    });
    assert!(
        a11y::node_is_actionable(a11y::find_node(&tree, &remove_id).unwrap()),
        "removal is available while the child project is writable"
    );
    assert!(a11y::node_is_actionable(
        a11y::find_node(&tree, &link_id).unwrap()
    ));

    machines.set_mode(Mode::WorkBusy);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the child project to be marked unavailable", |w| {
        w.model().remote_problem(WORK).is_some()
    });
    desk.wait("the child project rights to drop", |w| {
        !w.model().detail_rights(WORK).parent
    });
    assert!(
        desk.read(|w| w.model().detail_rights(BASE).parent),
        "the parent project keeps its own rights"
    );

    let tree = a11y::wait_for_tree(&mut desk.cx, "the mixed-rights sub-task controls", |tree| {
        a11y::find_node(tree, &remove_id).is_some_and(|node| !a11y::node_is_actionable(node))
    });
    assert!(
        !a11y::node_is_actionable(a11y::find_node(&tree, &remove_id).unwrap()),
        "removal must follow the child project's rights, not the open parent's"
    );
    assert!(
        a11y::node_is_actionable(a11y::find_node(&tree, &link_id).unwrap()),
        "navigation to the child stays available"
    );
    assert!(
        a11y::node_is_actionable(a11y::find_node(&tree, "detail-delete-btn").unwrap()),
        "the writable parent keeps its own actions"
    );

    let child_ref = child.clone();
    let expected_parent = TaskUid::parse(&parent.uid).unwrap();
    desk.act(|w, _, cx| w.dismiss_toast(cx));
    desk.act(|w, _, cx| {
        w.request_parent_change(child_ref.clone(), Some(expected_parent), None, cx)
    });
    desk.wait("the refusal toast", |w| {
        w.model()
            .transient_toast
            .as_ref()
            .is_some_and(|toast| !toast.is_empty())
    });
    assert_eq!(
        desk.toast(),
        desk.read(|w| w.model().remote_advice(WORK).unwrap())
    );
    desk.wait("the worker to stay idle", |w| w.active_requests() == 0);
    desk.wait("the sub-task to remain linked", |w| {
        w.detail_editor()
            .unwrap()
            .detail
            .hierarchy
            .sub_tasks
            .iter()
            .any(|item| item.uid.as_str() == child.uid)
    });
    let queue = Outbox::open(&machines.mac()).unwrap();
    assert!(queue.problems().unwrap().is_empty());
    assert!(queue.waiting_changes().unwrap().is_empty());

    desk.open_task(&child);
    desk.wait("the child detail", |w| {
        w.detail_editor()
            .is_some_and(|e| e.detail.task.uid.as_str() == child.uid)
    });
    assert_eq!(
        desk.read(|w| w.model().detail_rights(WORK)),
        cadet_desktop::state::DetailRights::NONE
    );
}
