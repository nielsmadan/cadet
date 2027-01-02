use crate::support::Machines;
use crate::support::desk::{Desk, draft, find, state_of};
use cadet_desktop::remote::{ProblemKind, Secret, SourceForm};
use cadet_desktop::service::CadetService;
use cadet_sources::AdapterRegistry;
use cadet_sources::fixture_adapter::mock_server::MockResponse;
use cadet_sources::todoist::fake::{FakeTodoist, item, project, with};
use cadet_sources::todoist::writes::{WriteField, WriteState, pending_writes};
use gpui::TestAppContext;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const ALPHA_TOKEN: &str = "synthetic-alpha-token";
const BETA_TOKEN: &str = "synthetic-beta-token";
const HOME: &str = "todo/p-A";
const GARDEN: &str = "todo/p-B";

fn todoist_form(name: &str, fake: &FakeTodoist, account: &str, token: &str) -> SourceForm {
    SourceForm {
        name: name.into(),
        kind: "todoist".into(),
        url: fake.url().into(),
        account: Some(account.into()),
        token: Some(Secret::new(token)),
        token_env: None,
        projects: None,
        exclude: Vec::new(),
        replace: false,
    }
}

fn save(machines: &Machines, form: SourceForm, adapters: &AdapterRegistry) {
    CadetService::with_adapters(machines.mac(), adapters.clone())
        .save_source(form, &|_| {})
        .unwrap();
}

fn titles(desk: &Desk, project: &str) -> Vec<String> {
    desk.read(|w| {
        let mut titles: Vec<_> = w
            .model()
            .project_snapshot(project)
            .map(|p| p.tasks.iter().map(|t| t.summary.title.clone()).collect())
            .unwrap_or_default();
        titles.sort();
        titles
    })
}

fn settle(desk: &mut Desk) {
    desk.wait("the source to settle", |w| {
        w.model().workspace_loaded
            && w.active_requests() == 0
            && w.model().sources.iter().all(|state| !state.asking)
    });
}

fn start(machines: &Machines, adapters: &AdapterRegistry, cx: &mut TestAppContext) -> Desk {
    let mut desk = Desk::open_with_adapters(machines.mac(), adapters.clone(), cx);
    settle(&mut desk);
    desk
}

fn refresh(desk: &mut Desk) {
    desk.act(|w, _, cx| w.request_refresh_source("todo", cx));
    settle(desk);
}

fn index(machines: &Machines) -> rusqlite::Connection {
    rusqlite::Connection::open(machines.mac().join("index.db")).unwrap()
}

fn checkpoint(machines: &Machines) -> String {
    let bytes: Vec<u8> = index(machines)
        .query_row(
            "SELECT checkpoint FROM source_streams WHERE source = 'todo'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    String::from_utf8(bytes).unwrap()
}

fn assert_child_of_parent(desk: &mut Desk, project: &str, parent_uid: &str) {
    let child = desk.task(project, "Write the list");
    desk.open_task(&child);
    settle(desk);
    desk.read(|w| {
        let detail = &w.detail_editor().unwrap().detail;
        assert_eq!(
            detail.task.parent.as_ref().map(|uid| uid.as_str()),
            Some(parent_uid)
        );
    });
}

#[gpui::test]
fn the_four_steps_keep_tasks_parents_and_outcomes_right(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut alpha = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
    alpha.first_snapshot();
    let adapters = alpha.adapters();
    save(
        &machines,
        todoist_form("todo", &alpha, "u-alpha", ALPHA_TOKEN),
        &adapters,
    );

    let mut desk = start(&machines, &adapters, cx);
    let six = [
        "Old errand",
        "Pay rent",
        "Plan the week",
        "Read book",
        "Write the list",
    ];
    assert_eq!(titles(&desk, HOME), six);
    assert_eq!(titles(&desk, GARDEN), ["Water plants"]);
    let parent = desk.task(HOME, "Plan the week").uid;
    let child = desk.task(HOME, "Write the list").uid;
    let plants = desk.task(GARDEN, "Water plants").uid;
    assert_child_of_parent(&mut desk, HOME, &parent);

    alpha.take_asked();
    let rent = desk.task(HOME, "Pay rent");
    desk.act(|w, _, cx| {
        assert_eq!(w.request_create_task(HOME.into(), draft("New"), cx), 0);
        w.request_complete_task(rent.clone(), cx);
        assert_eq!(w.request_delete_task(rent.clone(), cx), 0);
    });
    settle(&mut desk);
    assert_eq!(alpha.take_asked(), Vec::<String>::new());
    assert_eq!(
        desk.read(|w| state_of(w, HOME, "Pay rent")).as_deref(),
        Some("open")
    );

    alpha.go_offline();
    let mut desk = start(&machines, &alpha.adapters(), cx);
    assert_eq!(titles(&desk, HOME), six);
    assert_eq!(titles(&desk, GARDEN), ["Water plants"]);
    assert_child_of_parent(&mut desk, HOME, &parent);
    alpha.go_online();

    alpha.rename_and_move();
    index(&machines)
        .execute_batch(
            "CREATE TRIGGER interrupt BEFORE INSERT ON source_streams
             BEGIN SELECT RAISE(ABORT, 'interrupted'); END;",
        )
        .unwrap();
    let mut desk = start(&machines, &alpha.adapters(), cx);
    refresh(&mut desk);
    assert_eq!(checkpoint(&machines), "c1");
    assert_eq!(titles(&desk, HOME), six);
    assert_eq!(titles(&desk, GARDEN), ["Water plants"]);
    index(&machines)
        .execute_batch("DROP TRIGGER interrupt")
        .unwrap();

    let mut desk = start(&machines, &alpha.adapters(), cx);
    assert_eq!(checkpoint(&machines), "c2");
    assert_eq!(titles(&desk, HOME), ["Old errand", "Pay rent", "Read book"]);
    assert_eq!(
        titles(&desk, GARDEN),
        ["Plan the week", "Water plants", "Write the list"]
    );
    assert_eq!(desk.task(GARDEN, "Plan the week").uid, parent);
    assert_eq!(desk.task(GARDEN, "Write the list").uid, child);
    assert_child_of_parent(&mut desk, GARDEN, &parent);
    let name = desk.read(|w| {
        let snapshot = w.model().project_snapshot(HOME).unwrap();
        snapshot.config.as_ref().unwrap().name.clone()
    });
    assert_eq!(name, "House");

    alpha.complete_delete_and_recur();
    refresh(&mut desk);
    assert_eq!(checkpoint(&machines), "c3");
    assert_eq!(titles(&desk, HOME), ["Pay rent", "Read book"]);
    assert_eq!(
        desk.read(|w| state_of(w, HOME, "Pay rent")).as_deref(),
        Some("done")
    );
    assert_eq!(
        desk.read(|w| state_of(w, HOME, "Read book")).as_deref(),
        Some("open")
    );
    assert_eq!(desk.task(GARDEN, "Water plants").uid, plants);
    let due = desk.read(|w| {
        let garden = w.model().project_snapshot(GARDEN).unwrap();
        let row = garden.tasks.iter().find(|t| t.summary.uid == plants);
        row.unwrap().summary.due.clone()
    });
    assert_eq!(due.as_deref(), Some("2026-03-29"));

    alpha.leave_home();
    refresh(&mut desk);
    assert_eq!(titles(&desk, HOME), ["Pay rent", "Read book"]);
    assert_eq!(desk.problem(HOME), Some(ProblemKind::AccessLost));

    let beta = FakeTodoist::start(BETA_TOKEN, "u-beta");
    beta.set_full(
        "b1",
        json!({
            "projects": [project("p-A", "Beta home")],
            "items": [item("t-01", "p-A", "Beta's own task")],
        }),
    );
    let other = Machines::new();
    save(
        &other,
        todoist_form("todo", &beta, "u-beta", BETA_TOKEN),
        &beta.adapters(),
    );
    let desk = start(&other, &beta.adapters(), cx);
    assert_eq!(titles(&desk, HOME), ["Beta's own task"]);
    assert_ne!(desk.task(HOME, "Beta's own task").uid, parent);
}

#[gpui::test]
fn a_rate_limit_and_a_stale_checkpoint_keep_the_last_good_tasks_until_a_refresh_succeeds(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let alpha = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
    alpha.first_snapshot();
    alpha.rename_and_move();
    let adapters = alpha.adapters();
    save(
        &machines,
        todoist_form("todo", &alpha, "u-alpha", ALPHA_TOKEN),
        &adapters,
    );
    let mut desk = start(&machines, &adapters, cx);
    let parent = desk.task(GARDEN, "Plan the week").uid;
    let house = titles(&desk, HOME);

    alpha.expire_checkpoints();
    alpha.fresh_snapshot();
    let limited = r#"{"error":"Slow down","error_extra":{"retry_after":20}}"#;
    alpha.fail_next(MockResponse::status(429, limited));
    refresh(&mut desk);
    assert_eq!(titles(&desk, HOME), house);
    let problem = desk.read(|w| {
        let state = w.model().source_state("todo").unwrap();
        state.problem.as_ref().map(|problem| problem.kind)
    });
    assert_eq!(problem, Some(ProblemKind::RateLimited));

    alpha.advance_clock(20_000);
    refresh(&mut desk);

    assert_eq!(checkpoint(&machines), "c9");
    assert!(desk.read(|w| find(w, GARDEN, "Plan the week").is_some_and(|t| t.uid == parent)));
    assert_eq!(
        desk.read(|w| state_of(w, HOME, "Read book")).as_deref(),
        Some("unlisted")
    );
}

#[gpui::test]
fn desktop_todoist_title_edit_preserves_rich_fields_rejects_stale_and_guards_account_switch(
    cx: &mut TestAppContext,
) {
    use cadet_sources::todoist::fake::with;
    use cadet_sources::todoist::writes::pending_writes;

    let machines = Machines::new();
    let fake = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
    fake.also_answer_for(BETA_TOKEN, "u-beta");
    let rich = with(
        item("t-01", "p-A", "Shared desktop task"),
        json!({
            "description": "Untouched desktop body",
            "priority": 4,
            "labels": ["desk", "keep"],
            "due": {
                "date": "2026-03-28T07:00:00Z",
                "timezone": "Europe/Berlin",
                "string": "every day at 08:00",
                "lang": "en",
                "is_recurring": true,
            },
            "deadline": {"date": "2026-04-25"},
            "duration": {"amount": 25, "unit": "minute"},
            "section_id": "s-1",
            "responsible_uid": "u-collab",
            "comments": [{"id": "c-1", "content": "Desktop comment"}],
            "x_unknown_desktop": {"keep": 42},
        }),
    );
    fake.set_user_full(
        "u-alpha",
        "a1",
        json!({
            "projects": [project("p-A", "Home")],
            "sections": [{"id": "s-1", "name": "Desk", "project_id": "p-A", "is_deleted": false}],
            "items": [rich],
        }),
    );
    fake.set_user_full(
        "u-beta",
        "b1",
        json!({
            "projects": [project("p-A", "Home")],
            "sections": [],
            "items": [item("t-01", "p-A", "Shared desktop task")],
        }),
    );

    let writable = fake.adapters_writable();
    save(
        &machines,
        todoist_form("todo", &fake, "u-alpha", ALPHA_TOKEN),
        &writable,
    );
    let mut desk = start(&machines, &writable, cx);
    assert_eq!(titles(&desk, HOME), ["Shared desktop task"]);

    let raw_before = fake.raw_item("u-alpha", "t-01").unwrap();
    let task_a = desk.task(HOME, "Shared desktop task");
    desk.open_task(&task_a);
    settle(&mut desk);
    fake.take_write_commands();

    desk.type_title("Desktop renamed title");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("desktop title edit saved", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.title == "Desktop renamed title" && !e.title_dirty)
    });
    let cmds = fake.take_write_commands();
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].user, "u-alpha");
    let mut keys: Vec<&str> = cmds[0]
        .args
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["content", "id"]);
    let raw_after = fake.raw_item("u-alpha", "t-01").unwrap();
    assert_eq!(raw_after["content"], "Desktop renamed title");
    for untouched in [
        "description",
        "priority",
        "labels",
        "due",
        "deadline",
        "duration",
        "section_id",
        "responsible_uid",
        "comments",
        "x_unknown_desktop",
    ] {
        assert_eq!(raw_after[untouched], raw_before[untouched], "{untouched}");
    }
    assert!(pending_writes(&machines.mac()).unwrap().is_empty());
    if let Ok(ob) = cadet_app::outbox::Outbox::open(&machines.mac()) {
        assert!(ob.waiting_changes().unwrap().is_empty());
    }

    fake.advance_clock(2_000);
    fake.set_item_content("u-alpha", "t-01", "Remote edit while desktop open");
    desk.type_title("Stale desktop edit");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    settle(&mut desk);
    assert!(fake.take_write_commands().is_empty());
    assert!(desk.read(|w| w.detail_editor().unwrap().conflict.is_some()));
    desk.act(|w, window, cx| {
        w.discard_detail_title(window, cx);
        w.pop_detail(window, cx);
    });
    refresh(&mut desk);

    let task_a2 = desk.task(HOME, "Remote edit while desktop open");
    desk.open_task(&task_a2);
    settle(&mut desk);
    desk.type_title("Old edit from alpha before switch");

    let mut switch_form = todoist_form("todo", &fake, "u-beta", BETA_TOKEN);
    switch_form.replace = true;
    save(&machines, switch_form, &writable);
    fake.take_write_commands();

    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    settle(&mut desk);
    assert!(
        desk.toast().contains("changed its target"),
        "{}",
        desk.toast()
    );
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(
        fake.raw_item("u-beta", "t-01").unwrap()["content"],
        "Shared desktop task"
    );
    if let Ok(ob) = cadet_app::outbox::Outbox::open(&machines.mac()) {
        assert!(ob.waiting_changes().unwrap().is_empty());
    }

    desk.act(|w, window, cx| {
        w.discard_detail_title(window, cx);
        w.pop_detail(window, cx);
    });
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    settle(&mut desk);
    let task_b = desk.task(HOME, "Shared desktop task");
    desk.open_task(&task_b);
    settle(&mut desk);
    desk.type_title("Fresh beta title");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("fresh beta desktop title saved", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.title == "Fresh beta title" && !e.title_dirty)
    });
    assert_eq!(
        fake.raw_item("u-beta", "t-01").unwrap()["content"],
        "Fresh beta title"
    );
    assert_eq!(
        fake.raw_item("u-alpha", "t-01").unwrap()["content"],
        "Remote edit while desktop open"
    );
    assert!(pending_writes(&machines.mac()).unwrap().is_empty());
}

#[gpui::test]
fn desktop_todoist_lost_reply_restart_retries_once_and_refuses_competing_edit(
    cx: &mut TestAppContext,
) {
    use cadet_sources::todoist::writes::{WriteState, pending_writes};

    let machines = Machines::new();
    let fake = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
    fake.first_snapshot();

    let writable = fake.adapters_writable();
    save(
        &machines,
        todoist_form("todo", &fake, "u-alpha", ALPHA_TOKEN),
        &writable,
    );

    let mut desk = start(&machines, &writable, cx);
    let rent = desk.task(HOME, "Pay rent");
    desk.open_task(&rent);
    settle(&mut desk);
    fake.take_write_commands();

    fake.lose_next_write_reply(false, false);
    desk.type_title("Pay rent desktop retry");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    settle(&mut desk);
    let first_cmds = fake.take_write_commands();
    assert_eq!(first_cmds.len(), 1);
    assert_eq!(pending_writes(&machines.mac()).unwrap().len(), 1);
    drop(desk);

    let mut restarted = start(&machines, &fake.adapters_writable(), cx);
    let rent_again = restarted.task(HOME, "Pay rent");
    restarted.open_task(&rent_again);
    settle(&mut restarted);
    restarted.type_title("Pay rent desktop retry");
    restarted.act(|w, window, cx| w.commit_detail_title(window, cx));
    restarted.wait("desktop restart retry succeeded", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.title == "Pay rent desktop retry" && !e.title_dirty)
    });
    let retry_cmds = fake.take_write_commands();
    assert_eq!(retry_cmds.len(), 1);
    assert_eq!(retry_cmds[0].uuid, first_cmds[0].uuid);
    assert_eq!(retry_cmds[0].raw_body, first_cmds[0].raw_body);
    assert_eq!(fake.apply_count("u-alpha", "t-04"), 1);
    assert!(pending_writes(&machines.mac()).unwrap().is_empty());

    let book = restarted.task(HOME, "Read book");
    restarted.open_task(&book);
    settle(&mut restarted);
    fake.lose_next_write_reply(false, false);
    restarted.type_title("Read book desktop uncertain");
    restarted.act(|w, window, cx| w.commit_detail_title(window, cx));
    settle(&mut restarted);
    fake.take_write_commands();
    drop(restarted);

    fake.advance_clock(2_000);
    fake.set_item_content("u-alpha", "t-06", "Competing desktop edit");

    let mut restarted2 = start(&machines, &fake.adapters_writable(), cx);
    let book_again = restarted2.task(HOME, "Competing desktop edit");
    restarted2.open_task(&book_again);
    settle(&mut restarted2);
    restarted2.type_title("Read book desktop uncertain");
    restarted2.act(|w, window, cx| w.commit_detail_title(window, cx));
    settle(&mut restarted2);
    assert!(fake.take_write_commands().is_empty());
    let rows = pending_writes(&machines.mac()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, WriteState::NeedsReconciliation);
    if let Ok(ob) = cadet_app::outbox::Outbox::open(&machines.mac()) {
        assert!(ob.waiting_changes().unwrap().is_empty());
    }
}

#[gpui::test]
fn desktop_todoist_title_only_detail_shows_only_title_editing(cx: &mut TestAppContext) {
    use crate::support::a11y;
    use cadet_desktop::state::DetailRights;
    use cadet_sources::todoist::fake::with;
    use gpui_component::WindowExt as _;

    let machines = Machines::new();
    let fake = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
    let rich = with(
        item("t-01", "p-A", "Shared desktop task"),
        json!({
            "description": "Untouched body",
            "priority": 4,
            "labels": ["desk", "keep"],
            "due": {
                "date": "2026-03-28T07:00:00Z",
                "timezone": "Europe/Berlin",
                "string": "every day at 08:00",
                "lang": "en",
                "is_recurring": true,
            },
            "deadline": {"date": "2026-04-25"},
            "duration": {"amount": 25, "unit": "minute"},
            "section_id": "s-1",
            "responsible_uid": "u-collab",
        }),
    );
    fake.set_user_full(
        "u-alpha",
        "a1",
        json!({
            "projects": [project("p-A", "Home")],
            "sections": [{"id": "s-1", "name": "Desk", "project_id": "p-A", "is_deleted": false}],
            "items": [rich],
        }),
    );

    let writable = fake.adapters_writable();
    save(
        &machines,
        todoist_form("todo", &fake, "u-alpha", ALPHA_TOKEN),
        &writable,
    );
    let mut desk = start(&machines, &writable, cx);

    let task_a = desk.task(HOME, "Shared desktop task");
    desk.open_task(&task_a);
    settle(&mut desk);
    fake.take_write_commands();

    let title_only = DetailRights {
        title: true,
        ..DetailRights::NONE
    };
    assert_eq!(desk.read(|w| w.model().detail_rights(HOME)), title_only);

    desk.cx.simulate_accessibility_activation();
    let tree = a11y::wait_for_tree(&mut desk.cx, "the title-only detail", |tree| {
        a11y::find_node(tree, "detail-delete-btn").is_some()
    });
    for id in [
        "detail-body-edit-btn",
        "detail-prop-state",
        "detail-prop-priority",
        "detail-prop-due",
        "detail-edit-tags-btn",
        "detail-add-prereq-btn",
        "detail-delete-btn",
        "detail-field-clear-deadline",
        "detail-field-clear-duration",
        "detail-field-clear-section",
        "detail-field-clear-assignee",
    ] {
        let node = a11y::find_node(&tree, id)
            .unwrap_or_else(|| panic!("{id} should be rendered in the detail view"));
        assert!(
            !a11y::node_is_actionable(node),
            "{id} must not be actionable on a title-only source"
        );
    }

    let toast_before = desk.toast();
    desk.click("detail-delete-btn");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    assert!(
        !desk.cx.update(|window, cx| window.has_active_dialog(cx)),
        "clicking the disabled delete must not open the confirm dialog"
    );
    assert_eq!(
        desk.toast(),
        toast_before,
        "clicking a disabled control fires nothing"
    );
    assert!(fake.take_write_commands().is_empty());

    desk.click("detail-copy-key-btn");
    desk.wait("the copy notice", |w| {
        w.model()
            .transient_toast
            .as_ref()
            .is_some_and(|toast| toast.contains("Copied HOME-1"))
    });
    desk.pass(std::time::Duration::from_secs(5));

    desk.keys("e");
    settle(&mut desk);
    assert!(
        !desk.read(|w| w.detail_editor().unwrap().body_editing),
        "the E shortcut must not enter body edit mode"
    );
    assert!(
        desk.toast()
            .contains("does not support editing task descriptions"),
        "{}",
        desk.toast()
    );
    desk.pass(std::time::Duration::from_secs(5));

    desk.keys("s");
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    assert!(
        !desk.cx.update(|window, cx| window.has_active_dialog(cx)),
        "the S shortcut must not open the state picker"
    );
    assert!(
        desk.toast()
            .contains("does not support changing task state"),
        "{}",
        desk.toast()
    );
    desk.pass(std::time::Duration::from_secs(5));
    assert!(fake.take_write_commands().is_empty());

    let stops = a11y::tab_collect_stops(&mut desk.cx, false, 90);
    assert!(
        stops.iter().any(|id| id == "detail-copy-key-btn"),
        "an enabled control must stay reachable by Tab, visited: {stops:?}"
    );
    for id in [
        "detail-body-edit-btn",
        "detail-prop-state",
        "detail-prop-priority",
        "detail-prop-due",
        "detail-edit-tags-btn",
        "detail-add-prereq-btn",
        "detail-delete-btn",
    ] {
        assert!(
            !stops.iter().any(|stop| stop == id),
            "Tab must skip disabled {id}, visited: {stops:?}"
        );
    }

    desk.act(|w, window, cx| w.set_detail_body_editing(true, window, cx));
    settle(&mut desk);
    assert!(
        desk.read(|w| !w.detail_editor().unwrap().body_editing),
        "the body must not enter edit mode on a title-only source"
    );
    assert!(
        desk.toast()
            .contains("does not support editing task descriptions"),
        "{}",
        desk.toast()
    );
    desk.pass(std::time::Duration::from_secs(5));

    for (action, expected) in [
        (0, "changing task state"),
        (1, "editing task priorities"),
        (2, "editing tasks"),
        (3, "editing task tags"),
        (4, "changing task prerequisites"),
        (5, "changing task parent"),
        (6, "deleting tasks"),
    ] {
        desk.act(|w, window, cx| match action {
            0 => w.open_state_picker(window, cx),
            1 => w.open_priority_picker(window, cx),
            2 => w.open_due_picker(window, cx),
            3 => w.open_tag_picker(window, cx),
            4 => w.open_add_prerequisite_picker(window, cx),
            5 => w.open_parent_picker(window, cx),
            _ => w.open_delete_confirm(None, window, cx),
        });
        settle(&mut desk);
        assert!(
            desk.toast()
                .contains(&format!("does not support {expected}")),
            "route {action} said: {}",
            desk.toast()
        );
        desk.pass(std::time::Duration::from_secs(5));
    }

    assert!(fake.take_write_commands().is_empty());
    let outbox = cadet_app::outbox::Outbox::open(&machines.mac()).unwrap();
    assert!(outbox.waiting_changes().unwrap().is_empty());
    assert!(outbox.problems().unwrap().is_empty());
    drop(outbox);

    let raw_before = fake.raw_item("u-alpha", "t-01").unwrap();
    desk.type_title("Title-only desktop rename");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("title-only desktop edit saved", |w| {
        w.active_requests() == 0
            && w.detail_editor().is_some_and(|e| {
                e.detail.task.title == "Title-only desktop rename" && !e.title_dirty
            })
    });
    let cmds = fake.take_write_commands();
    assert_eq!(cmds.len(), 1);
    let mut keys: Vec<&str> = cmds[0]
        .args
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["content", "id"]);
    let raw_after = fake.raw_item("u-alpha", "t-01").unwrap();
    assert_eq!(raw_after["content"], "Title-only desktop rename");
    for untouched in [
        "description",
        "priority",
        "labels",
        "due",
        "deadline",
        "duration",
        "section_id",
        "responsible_uid",
    ] {
        assert_eq!(raw_after[untouched], raw_before[untouched], "{untouched}");
    }
    assert!(
        cadet_sources::todoist::writes::pending_writes(&machines.mac())
            .unwrap()
            .is_empty()
    );

    let read_only = fake.adapters();
    let mut ro_desk = Desk::open_with_adapters(machines.mac(), read_only, cx);
    settle(&mut ro_desk);
    ro_desk.open_task(&ro_desk.task(HOME, "Title-only desktop rename"));
    settle(&mut ro_desk);
    assert_eq!(
        ro_desk.read(|w| w.model().detail_rights(HOME)),
        DetailRights::NONE
    );
    assert!(
        ro_desk
            .read(|w| w.model().edit_block(HOME))
            .is_some_and(|reason| reason.contains("read-only")),
        "a fully read-only source keeps its banner"
    );
    ro_desk.cx.simulate_accessibility_activation();
    let ro_tree = a11y::wait_for_tree(&mut ro_desk.cx, "the read-only detail", |tree| {
        a11y::find_node(tree, "detail-delete-btn").is_some()
    });
    for id in [
        "detail-prop-state",
        "detail-delete-btn",
        "detail-add-prereq-btn",
    ] {
        let node = a11y::find_node(&ro_tree, id)
            .unwrap_or_else(|| panic!("{id} should be rendered in the read-only detail view"));
        assert!(
            !a11y::node_is_actionable(node),
            "{id} must not be actionable on a read-only source"
        );
    }
    assert!(fake.take_write_commands().is_empty());
}

#[gpui::test]
fn desktop_todoist_description_only_detail_controls_and_exact_edit(cx: &mut TestAppContext) {
    use crate::support::a11y;
    use cadet_desktop::state::DetailRights;
    use cadet_sources::todoist::fake::with;
    use cadet_sources::todoist::writes::{WriteField, WriteState, pending_writes};
    use std::sync::Arc;

    let machines = Machines::new();
    let fake = Arc::new(FakeTodoist::start(ALPHA_TOKEN, "u-alpha"));
    fake.also_answer_for(BETA_TOKEN, "u-beta");
    let rich = with(
        item("t-01", "p-A", "Shared desktop task"),
        json!({
            "description": "Original desktop body",
            "priority": 4,
            "labels": ["desk", "keep"],
            "due": {
                "date": "2026-03-28T07:00:00Z",
                "timezone": "Europe/Berlin",
                "string": "every day at 08:00",
                "lang": "en",
                "is_recurring": true,
            },
            "deadline": {"date": "2026-04-25"},
            "duration": {"amount": 25, "unit": "minute"},
            "section_id": "s-1",
            "responsible_uid": "u-collab",
            "comments": [{"id": "c-1", "content": "Desktop comment"}],
            "x_unknown_desktop": {"keep": 42},
        }),
    );
    fake.set_user_full(
        "u-alpha",
        "a1",
        json!({
            "projects": [project("p-A", "Home")],
            "sections": [{"id": "s-1", "name": "Desk", "project_id": "p-A", "is_deleted": false}],
            "items": [rich],
        }),
    );
    fake.set_user_full(
        "u-beta",
        "b1",
        json!({
            "projects": [project("p-A", "Home")],
            "sections": [],
            "items": [item("t-01", "p-A", "Shared desktop task")],
        }),
    );

    let desc_only = fake.adapters_description_writable();
    save(
        &machines,
        todoist_form("todo", &fake, "u-alpha", ALPHA_TOKEN),
        &desc_only,
    );
    let mut desk = start(&machines, &desc_only, cx);
    let task_a = desk.task(HOME, "Shared desktop task");
    desk.open_task(&task_a);
    settle(&mut desk);
    fake.take_write_commands();

    assert_eq!(
        desk.read(|w| w.model().detail_rights(HOME)),
        DetailRights {
            description: true,
            ..DetailRights::NONE
        }
    );

    desk.cx.simulate_accessibility_activation();
    let tree = a11y::wait_for_tree(&mut desk.cx, "the description-only detail", |tree| {
        a11y::find_node(tree, "detail-body-edit-btn").is_some()
    });
    let edit_btn = a11y::find_node(&tree, "detail-body-edit-btn").unwrap();
    assert!(a11y::node_is_actionable(edit_btn));
    for id in [
        "detail-prop-state",
        "detail-prop-priority",
        "detail-prop-due",
        "detail-edit-tags-btn",
        "detail-add-prereq-btn",
        "detail-delete-btn",
        "detail-field-clear-deadline",
        "detail-field-clear-duration",
        "detail-field-clear-section",
        "detail-field-clear-assignee",
    ] {
        let node = a11y::find_node(&tree, id)
            .unwrap_or_else(|| panic!("{id} should be rendered in the detail view"));
        assert!(
            !a11y::node_is_actionable(node),
            "{id} must not be actionable on a description-only source"
        );
    }

    desk.type_title("Blocked title edit");
    desk.act(|w, _, cx| {
        let e = w.detail_editor().unwrap();
        assert_eq!(
            (e.title_input.read(cx).value().to_string(), e.title_dirty),
            ("Shared desktop task".into(), false),
            "typing into a readonly title input on a description-only source must be ignored"
        );
    });
    desk.act(|w, window, cx| {
        let input = w.detail_editor().unwrap().title_input.clone();
        input.update(cx, |state, cx| {
            state.set_value("Blocked title edit", window, cx)
        });
        w.commit_detail_title(window, cx);
    });
    settle(&mut desk);
    assert!(
        desk.toast()
            .contains("does not support editing task titles"),
        "{}",
        desk.toast()
    );
    assert!(fake.take_write_commands().is_empty());
    desk.act(|w, window, cx| w.discard_detail_title(window, cx));
    desk.pass(std::time::Duration::from_secs(5));

    let raw_before = fake.raw_item("u-alpha", "t-01").unwrap();
    desk.keys("e");
    settle(&mut desk);
    assert!(desk.read(|w| w.detail_editor().unwrap().body_editing()));

    let multiline = "\r\nLine 1  \r\n\n  indented café\nlast line\n";
    desk.act(|w, window, cx| {
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| state.set_value(multiline, window, cx));
        w.commit_detail_body(true, window, cx);
    });
    desk.wait("desktop description edit saved", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.body == multiline && !e.body_dirty)
    });
    let cmds = fake.take_write_commands();
    assert_eq!(cmds.len(), 1);
    let mut keys: Vec<&str> = cmds[0]
        .args
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["description", "id"]);
    assert_eq!(cmds[0].args["description"], multiline);
    let raw_after = fake.raw_item("u-alpha", "t-01").unwrap();
    assert_eq!(raw_after["description"], multiline);
    for untouched in [
        "content",
        "priority",
        "labels",
        "due",
        "deadline",
        "duration",
        "section_id",
        "responsible_uid",
        "comments",
        "x_unknown_desktop",
    ] {
        assert_eq!(raw_after[untouched], raw_before[untouched], "{untouched}");
    }
    assert!(pending_writes(&machines.mac()).unwrap().is_empty());

    fake.advance_clock(1_000);
    fake.set_item_description("u-alpha", "t-01", "Remote description edit");
    desk.act(|w, window, cx| {
        w.set_detail_body_editing(true, window, cx);
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| {
            state.set_value("Stale desktop body", window, cx)
        });
    });
    desk.act(|w, window, cx| w.commit_detail_body(true, window, cx));
    settle(&mut desk);
    assert!(fake.take_write_commands().is_empty());
    assert!(
        desk.read(|w| w.detail_editor().unwrap().conflict.is_some()),
        "toast={}",
        desk.toast()
    );
    desk.act(|w, window, cx| {
        w.discard_detail_body(window, cx);
        w.pop_detail(window, cx);
    });
    refresh(&mut desk);

    let norm_adapters = fake.adapters_description_writable();
    let mut norm_desk = start(&machines, &norm_adapters, cx);
    fake.set_item_description("u-alpha", "t-01", "a");
    refresh(&mut norm_desk);
    norm_desk.open_task(&norm_desk.task(HOME, "Shared desktop task"));
    settle(&mut norm_desk);
    fake.set_item_description("u-alpha", "t-01", "a  ");
    norm_desk.act(|w, window, cx| {
        w.set_detail_body_editing(true, window, cx);
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| state.set_value("b", window, cx));
    });
    norm_desk.act(|w, window, cx| w.commit_detail_body(true, window, cx));
    settle(&mut norm_desk);
    assert!(fake.take_write_commands().is_empty());
    assert!(norm_desk.read(|w| w.detail_editor().unwrap().conflict.is_some()));
    assert_eq!(
        fake.raw_item("u-alpha", "t-01").unwrap()["description"],
        "a  "
    );
    norm_desk.act(|w, window, cx| w.keep_mine_detail_edits(window, cx));
    norm_desk.wait("keep mine saved after trailing-space conflict", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.body == "b" && !e.body_dirty && e.conflict.is_none())
    });
    let keep_cmds = fake.take_write_commands();
    assert_eq!(keep_cmds.len(), 1);
    assert_eq!(keep_cmds[0].args["description"], "b");

    fake.set_item_description("u-alpha", "t-01", "Line 1\n");
    norm_desk.act(|w, window, cx| {
        w.discard_detail_body(window, cx);
        w.pop_detail(window, cx);
    });
    refresh(&mut norm_desk);
    norm_desk.open_task(&norm_desk.task(HOME, "Shared desktop task"));
    settle(&mut norm_desk);
    fake.set_item_description("u-alpha", "t-01", "Line 1\r\n");
    norm_desk.act(|w, window, cx| {
        w.set_detail_body_editing(true, window, cx);
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| state.set_value("Line 2", window, cx));
    });
    norm_desk.act(|w, window, cx| w.commit_detail_body(true, window, cx));
    settle(&mut norm_desk);
    assert!(fake.take_write_commands().is_empty());
    assert!(norm_desk.read(|w| w.detail_editor().unwrap().conflict.is_some()));
    assert_eq!(
        fake.raw_item("u-alpha", "t-01").unwrap()["description"],
        "Line 1\r\n"
    );
    drop(norm_desk);

    let fake_for_hook = Arc::clone(&fake);
    let concurrent_adapters = fake.adapters_description_writable_with(
        0,
        Some(Arc::new(move || {
            fake_for_hook.advance_clock(500);
            fake_for_hook.set_item_content("u-alpha", "t-01", "Concurrent desktop title");
        })),
    );
    let mut conc_desk = start(&machines, &concurrent_adapters, cx);
    conc_desk.open_task(&conc_desk.task(HOME, "Shared desktop task"));
    settle(&mut conc_desk);
    conc_desk.act(|w, window, cx| {
        w.set_detail_body_editing(true, window, cx);
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| state.set_value("", window, cx));
        w.commit_detail_body(true, window, cx);
    });
    conc_desk.wait("desktop clear description saved", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.body.is_empty() && !e.body_dirty)
    });
    let clear_cmds = fake.take_write_commands();
    assert_eq!(clear_cmds.len(), 1);
    assert_eq!(clear_cmds[0].args["description"], "");
    let cleared_raw = fake.raw_item("u-alpha", "t-01").unwrap();
    assert_eq!(cleared_raw["description"], "");
    assert_eq!(cleared_raw["content"], "Concurrent desktop title");

    fake.lose_next_write_reply(false, false);
    conc_desk.act(|w, window, cx| {
        w.set_detail_body_editing(true, window, cx);
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| {
            state.set_value("Retry desktop\nbody", window, cx)
        });
        w.commit_detail_body(true, window, cx);
    });
    settle(&mut conc_desk);
    let first = fake.take_write_commands();
    assert_eq!(first.len(), 1);
    assert_eq!(
        pending_writes(&machines.mac()).unwrap()[0].field,
        WriteField::Description
    );
    drop(conc_desk);

    let mut restarted = start(&machines, &fake.adapters_description_writable(), cx);
    restarted.open_task(&restarted.task(HOME, "Concurrent desktop title"));
    settle(&mut restarted);
    restarted.act(|w, window, cx| {
        w.set_detail_body_editing(true, window, cx);
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| {
            state.set_value("Retry desktop\nbody", window, cx)
        });
        w.commit_detail_body(true, window, cx);
    });
    restarted.wait("desktop description retry succeeded", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.body == "Retry desktop\nbody" && !e.body_dirty)
    });
    let retry = fake.take_write_commands();
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].uuid, first[0].uuid);
    assert_eq!(retry[0].raw_body, first[0].raw_body);
    assert!(pending_writes(&machines.mac()).unwrap().is_empty());

    fake.lose_next_write_reply(false, false);
    restarted.act(|w, window, cx| {
        w.set_detail_body_editing(true, window, cx);
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| {
            state.set_value("Uncertain before competing", window, cx)
        });
        w.commit_detail_body(true, window, cx);
    });
    settle(&mut restarted);
    fake.take_write_commands();
    drop(restarted);

    fake.advance_clock(2_000);
    fake.set_item_description("u-alpha", "t-01", "Competing desktop description");
    let mut restarted2 = start(&machines, &fake.adapters_description_writable(), cx);
    restarted2.open_task(&restarted2.task(HOME, "Concurrent desktop title"));
    settle(&mut restarted2);
    restarted2.act(|w, window, cx| {
        w.set_detail_body_editing(true, window, cx);
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| {
            state.set_value("Uncertain before competing", window, cx)
        });
        w.commit_detail_body(true, window, cx);
    });
    settle(&mut restarted2);
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(
        pending_writes(&machines.mac()).unwrap()[0].state,
        WriteState::NeedsReconciliation
    );

    restarted2.act(|w, window, cx| {
        w.discard_detail_body(window, cx);
        w.set_detail_body_editing(true, window, cx);
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| {
            state.set_value("Old body from alpha before switch", window, cx)
        });
    });
    let mut switch_form = todoist_form("todo", &fake, "u-beta", BETA_TOKEN);
    switch_form.replace = true;
    save(
        &machines,
        switch_form,
        &fake.adapters_description_writable(),
    );
    fake.take_write_commands();
    restarted2.act(|w, window, cx| w.commit_detail_body(true, window, cx));
    settle(&mut restarted2);
    assert!(
        restarted2.toast().contains("changed its target"),
        "{}",
        restarted2.toast()
    );
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(fake.raw_item("u-beta", "t-01").unwrap()["description"], "");

    let both = fake.adapters_title_and_description_writable();
    let mut both_desk = start(&machines, &both, cx);
    both_desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    settle(&mut both_desk);
    both_desk.open_task(&both_desk.task(HOME, "Shared desktop task"));
    settle(&mut both_desk);
    assert_eq!(
        both_desk.read(|w| w.model().detail_rights(HOME)),
        DetailRights {
            title: true,
            description: true,
            ..DetailRights::NONE
        }
    );
    both_desk.type_title("Mixed title");
    both_desk.act(|w, window, cx| {
        w.set_detail_body_editing(true, window, cx);
        let area = w.detail_editor().unwrap().body_textarea.clone();
        area.update(cx, |state, cx| state.replace("Mixed body", window, cx));
    });
    both_desk.read(|w| {
        let e = w.detail_editor().unwrap();
        assert!(e.title_dirty && e.body_dirty);
    });
    fake.take_write_commands();
    both_desk.act(|w, window, cx| w.keep_mine_detail_edits(window, cx));
    settle(&mut both_desk);
    assert!(
        both_desk.toast().contains("does not support editing tasks"),
        "{}",
        both_desk.toast()
    );
    assert!(fake.take_write_commands().is_empty());
    both_desk.pass(std::time::Duration::from_secs(5));
    both_desk.act(|w, _, cx| {
        let mixed = cadet_app::TaskChanges {
            title: Some("Mixed title".into()),
            body: Some("Mixed body".into()),
            ..Default::default()
        };
        w.request_triage_update(both_desk_ref(w), mixed, cx);
    });
    settle(&mut both_desk);
    assert!(
        both_desk.toast().contains("does not support editing tasks"),
        "{}",
        both_desk.toast()
    );
    assert!(fake.take_write_commands().is_empty());
    let beta_raw = fake.raw_item("u-beta", "t-01").unwrap();
    assert_eq!(beta_raw["content"], "Shared desktop task");
    assert_eq!(beta_raw["description"], "");
}

fn both_desk_ref(w: &cadet_desktop::window::CadetWindow) -> cadet_desktop::service::TaskRef {
    let detail = &w.detail_editor().unwrap().detail;
    cadet_desktop::service::TaskRef {
        project_id: detail.project.id.clone(),
        uid: detail.task.uid.as_str().to_string(),
        key: detail.task.key.clone(),
    }
}

#[derive(Clone, Default)]
struct Gate(Arc<AtomicBool>);

impl Gate {
    fn close(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn open(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    fn hook(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let closed = Arc::clone(&self.0);
        Some(Arc::new(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while closed.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
        }))
    }
}

struct FieldDesk {
    machines: Machines,
    fake: FakeTodoist,
    desk: Desk,
    task: cadet_desktop::service::TaskRef,
}

impl FieldDesk {
    fn open(fields: &[WriteField], cx: &mut TestAppContext) -> Self {
        let fake = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
        let adapters = fake.adapters_with_fields(0, fields, None);
        Self::start(fake, &adapters, cx)
    }

    fn open_with(
        fresh_ms: i64,
        before_send: Option<Arc<dyn Fn() + Send + Sync>>,
        cx: &mut TestAppContext,
    ) -> Self {
        let fake = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
        let adapters = fake.adapters_with_fields(fresh_ms, &[WriteField::Priority], before_send);
        Self::start(fake, &adapters, cx)
    }

    fn start(fake: FakeTodoist, adapters: &AdapterRegistry, cx: &mut TestAppContext) -> Self {
        let machines = Machines::new();
        fake.first_snapshot();
        let form = todoist_form("todo", &fake, "u-alpha", ALPHA_TOKEN);
        save(&machines, form, adapters);
        let mut desk = start(&machines, adapters, cx);
        let task = desk.task(HOME, "Pay rent");
        desk.open_task(&task);
        settle(&mut desk);
        fake.take_write_commands();
        Self {
            machines,
            fake,
            desk,
            task,
        }
    }

    fn restart(&mut self, cx: &mut TestAppContext) {
        let adapters = self.fake.adapters_with_fields(0, &WriteField::ALL, None);
        self.desk = start(&self.machines, &adapters, cx);
        self.desk.open_task(&self.task);
        settle(&mut self.desk);
    }

    // As with the keyboard: the picker opens on the current value, so go to the top first.
    fn pick(&mut self, name: &str) {
        self.desk.keys("p");
        self.choose(name);
    }

    fn choose(&mut self, name: &str) {
        let down = ["p1", "p2", "p3", "p4"]
            .iter()
            .position(|known| *known == name)
            .unwrap();
        self.desk.keys("up up up");
        (0..down).for_each(|_| self.desk.keys("down"));
        self.desk.keys("enter");
    }

    fn sent_priorities(&self) -> Vec<serde_json::Value> {
        self.fake
            .take_write_commands()
            .iter()
            .map(|write| write.args["priority"].clone())
            .collect()
    }

    fn pick_and_settle(&mut self, name: &str) {
        self.pick(name);
        settle(&mut self.desk);
    }

    fn shown(&self) -> String {
        self.desk.read(|w| {
            let detail = w.detail_editor().unwrap().detail.task.priority.to_string();
            let row = w.model().detail_row(&self.task).unwrap();
            assert_eq!(row.summary.priority.to_string(), detail);
            detail
        })
    }
}

#[gpui::test]
fn the_priority_control_writes_each_value_and_leaves_the_rest_alone(cx: &mut TestAppContext) {
    use crate::support::a11y;
    use cadet_desktop::state::DetailRights;

    let mut open = FieldDesk::open(&[WriteField::Priority], cx);
    assert_eq!(
        open.desk.read(|w| w.model().detail_rights(HOME)),
        DetailRights {
            priority: true,
            ..DetailRights::NONE
        }
    );
    open.desk.cx.simulate_accessibility_activation();
    let tree = a11y::wait_for_tree(&mut open.desk.cx, "the priority-only detail", |tree| {
        a11y::find_node(tree, "detail-prop-priority").is_some()
    });
    for (id, actionable) in [
        ("detail-prop-priority", true),
        ("detail-prop-state", false),
        ("detail-prop-due", false),
        ("detail-edit-tags-btn", false),
        ("detail-delete-btn", false),
    ] {
        let node = a11y::find_node(&tree, id).unwrap_or_else(|| panic!("no {id}"));
        assert_eq!(a11y::node_is_actionable(node), actionable, "{id}");
    }

    let before = open.fake.raw_item("u-alpha", "t-04").unwrap();
    for (name, number) in [("p1", 4), ("p2", 3), ("p3", 2), ("p4", 1)] {
        open.fake.advance_clock(1_000);
        open.pick_and_settle(name);
        let sent = open.fake.take_write_commands();
        assert_eq!(sent.len(), 1, "{name}: toast={}", open.desk.toast());
        assert_eq!(sent[0].args, json!({"id": "t-04", "priority": number}));
        assert_eq!(open.shown(), name);
        let after = open.fake.raw_item("u-alpha", "t-04").unwrap();
        let expected = json!({"priority": number, "updated_at": after["updated_at"]});
        assert_eq!(after, with(before.clone(), expected), "{name}");
    }
    assert!(pending_writes(&open.machines.mac()).unwrap().is_empty());
}

#[gpui::test]
fn a_priority_cannot_be_picked_where_the_source_does_not_take_it(cx: &mut TestAppContext) {
    for fields in [
        &[][..],
        &[WriteField::Title],
        &[WriteField::Title, WriteField::Description],
    ] {
        let mut open = FieldDesk::open(fields, cx);
        open.pick_and_settle("p1");
        let toast = open.desk.toast();
        assert!(
            toast.contains("does not support editing task priorities")
                || toast.contains("read-only"),
            "{fields:?}: {toast}"
        );
        assert!(open.fake.take_write_commands().is_empty());
        assert_eq!(open.shown(), "p4");
    }
}

#[gpui::test]
fn a_priority_somebody_else_changed_is_shown_before_it_can_be_replaced(cx: &mut TestAppContext) {
    let mut open = FieldDesk::open(&[WriteField::Priority], cx);
    open.fake.advance_clock(1_000);
    open.fake.set_item_priority("u-alpha", "t-04", 3);

    open.pick_and_settle("p1");
    assert_eq!(
        open.desk.toast(),
        "Task was modified externally; retry your edit."
    );
    assert!(open.fake.take_write_commands().is_empty());
    assert_eq!(open.shown(), "p2");

    open.pick_and_settle("p1");
    let sent = open.fake.take_write_commands();
    assert_eq!(sent.len(), 1, "toast={}", open.desk.toast());
    assert_eq!(sent[0].args, json!({"id": "t-04", "priority": 4}));
    assert_eq!(open.shown(), "p1");
}

#[gpui::test]
fn a_priority_is_written_beside_a_title_somebody_else_changed(cx: &mut TestAppContext) {
    let mut open = FieldDesk::open(&[WriteField::Priority], cx);
    open.fake.advance_clock(1_000);
    open.fake
        .set_item_content("u-alpha", "t-04", "Pay the rent");
    open.pick_and_settle("p1");
    assert_eq!(open.shown(), "p1", "toast={}", open.desk.toast());
    let after = open.fake.raw_item("u-alpha", "t-04").unwrap();
    assert_eq!(after["content"], "Pay the rent");
    assert_eq!(after["priority"], 4);
}

#[gpui::test]
fn a_second_priority_picked_before_the_first_is_answered_is_no_conflict(cx: &mut TestAppContext) {
    let sends = Gate::default();
    let mut open = FieldDesk::open_with(0, sends.hook(), cx);
    sends.close();
    open.pick("p1");
    open.pick("p2");
    sends.open();
    settle(&mut open.desk);
    assert_eq!(open.shown(), "p2", "toast={}", open.desk.toast());
    assert_eq!(open.sent_priorities(), [4, 3]);
}

#[gpui::test]
fn a_priority_answered_while_the_picker_is_open_is_no_conflict(cx: &mut TestAppContext) {
    let sends = Gate::default();
    let mut open = FieldDesk::open_with(0, sends.hook(), cx);
    sends.close();
    open.pick("p1");
    open.desk.keys("p");
    sends.open();
    settle(&mut open.desk);
    assert_eq!(open.shown(), "p1");
    open.choose("p2");
    settle(&mut open.desk);
    assert_eq!(open.shown(), "p2", "toast={}", open.desk.toast());
    assert_eq!(open.sent_priorities(), [4, 3]);
}

#[gpui::test]
fn a_priority_picked_after_one_that_todoist_rejects_is_written(cx: &mut TestAppContext) {
    let sends = Gate::default();
    let mut open = FieldDesk::open_with(0, sends.hook(), cx);
    open.fake
        .fail_next_write_status(json!({"error": "Forbidden", "error_code": 32, "http_code": 403}));
    sends.close();
    open.pick("p1");
    open.pick("p2");
    sends.open();
    settle(&mut open.desk);
    assert_eq!(open.shown(), "p2", "toast={}", open.desk.toast());
    assert_eq!(
        open.fake.raw_item("u-alpha", "t-04").unwrap()["priority"],
        3
    );
}

#[gpui::test]
fn a_priority_changed_within_the_cached_seconds_is_still_a_conflict(cx: &mut TestAppContext) {
    let mut open = FieldDesk::open_with(10_000, None, cx);
    open.fake.advance_clock(1_000);
    open.fake.set_item_priority("u-alpha", "t-04", 3);
    open.pick_and_settle("p1");
    assert_eq!(
        open.desk.toast(),
        "Task was modified externally; retry your edit."
    );
    assert!(open.fake.take_write_commands().is_empty());
    assert_eq!(open.shown(), "p2");
}

#[gpui::test]
fn the_picker_starts_from_the_open_page_when_the_list_is_older(cx: &mut TestAppContext) {
    let mut open = FieldDesk::open(&[WriteField::Priority], cx);
    open.desk.keys("escape");
    open.fake.advance_clock(1_000);
    open.fake.set_item_priority("u-alpha", "t-04", 3);
    let task = open.task.clone();
    open.desk.open_task(&task);
    settle(&mut open.desk);
    let (row, page) = open.desk.read(|w| {
        let model = w.model();
        (
            model.detail_row(&task).unwrap().summary.priority,
            model.active_detail.as_ref().unwrap().task.priority.clone(),
        )
    });
    assert_eq!((row.as_str(), page.as_str()), ("p4", "p2"));

    open.pick_and_settle("p1");
    assert_eq!(open.shown(), "p1", "toast={}", open.desk.toast());
    assert_eq!(open.sent_priorities(), [4]);
}

#[gpui::test]
fn a_lost_priority_reply_is_repeated_after_a_restart_unless_it_changed_meanwhile(
    cx: &mut TestAppContext,
) {
    let mut open = FieldDesk::open(&[WriteField::Priority], cx);
    open.fake.lose_next_write_reply(false, false);
    open.pick_and_settle("p1");
    let first = open.fake.take_write_commands();
    assert_eq!(first.len(), 1);
    assert_eq!(open.shown(), "p4");

    open.restart(cx);
    open.pick_and_settle("p1");
    let second = open.fake.take_write_commands();
    assert_eq!(second.len(), 1, "toast={}", open.desk.toast());
    assert_eq!(second[0].raw_body, first[0].raw_body);
    assert_eq!(open.fake.apply_count("u-alpha", "t-04"), 1);
    assert_eq!(open.shown(), "p1");

    open.fake.lose_next_write_reply(false, false);
    open.pick_and_settle("p2");
    open.fake.take_write_commands();
    open.fake.advance_clock(1_000);
    open.fake.set_item_priority("u-alpha", "t-04", 2);
    open.restart(cx);
    open.pick_and_settle("p2");
    assert!(open.fake.take_write_commands().is_empty());
    assert_eq!(
        pending_writes(&open.machines.mac()).unwrap()[0].state,
        WriteState::NeedsReconciliation
    );
}

impl FieldDesk {
    fn with_labels(labels: &[&str], cx: &mut TestAppContext) -> Self {
        Self::labelled(&[WriteField::Labels], labels, cx)
    }

    fn labelled(fields: &[WriteField], labels: &[&str], cx: &mut TestAppContext) -> Self {
        let mut open = Self::open(fields, cx);
        open.fake.advance_clock(1_000);
        open.fake.set_item_labels("u-alpha", "t-04", labels);
        refresh(&mut open.desk);
        assert_eq!(open.shown_tags(), labels);
        open.fake.advance_clock(1_000);
        open
    }

    fn type_tag(&mut self, tag: &str) {
        self.desk.keys("t");
        self.desk.cx.simulate_input(tag);
        self.desk.keys("enter enter");
    }

    fn type_tag_and_settle(&mut self, tag: &str) {
        self.type_tag(tag);
        settle(&mut self.desk);
    }

    fn remove_tag_and_settle(&mut self, tag: &str) {
        self.desk.act(|w, _, cx| w.remove_detail_tag(tag, cx));
        settle(&mut self.desk);
    }

    fn sent_labels(&self) -> Vec<serde_json::Value> {
        self.fake
            .take_write_commands()
            .iter()
            .map(|write| write.args["labels"].clone())
            .collect()
    }

    fn live_labels(&self) -> serde_json::Value {
        self.fake.raw_item("u-alpha", "t-04").unwrap()["labels"].clone()
    }

    fn shown_tags(&self) -> Vec<String> {
        self.desk.read(|w| {
            let detail = w.detail_editor().unwrap().detail.task.tags.clone();
            let row = w.model().detail_row(&self.task).unwrap();
            assert_eq!(row.summary.tags, detail);
            detail
        })
    }
}

#[gpui::test]
fn the_tags_control_adds_and_removes_labels_and_leaves_the_rest_alone(cx: &mut TestAppContext) {
    use crate::support::a11y;
    use cadet_desktop::state::DetailRights;

    let mut open = FieldDesk::with_labels(&["a, b", " padded"], cx);
    assert_eq!(
        open.desk.read(|w| w.model().detail_rights(HOME)),
        DetailRights {
            tags: true,
            ..DetailRights::NONE
        }
    );
    open.desk.cx.simulate_accessibility_activation();
    let tree = a11y::wait_for_tree(&mut open.desk.cx, "the tags-only detail", |tree| {
        a11y::find_node(tree, "detail-edit-tags-btn").is_some()
    });
    for (id, actionable) in [
        ("detail-edit-tags-btn", true),
        ("detail-rm-tag-0-a, b", true),
        ("detail-prop-priority", false),
        ("detail-prop-state", false),
        ("detail-prop-due", false),
        ("detail-delete-btn", false),
    ] {
        let node = a11y::find_node(&tree, id).unwrap_or_else(|| panic!("no {id}"));
        assert_eq!(a11y::node_is_actionable(node), actionable, "{id}");
    }

    let before = open.fake.raw_item("u-alpha", "t-04").unwrap();
    open.type_tag_and_settle("errand");
    assert_eq!(open.shown_tags(), ["a, b", " padded", "errand"]);
    open.desk.click("detail-rm-tag-0-a, b");
    settle(&mut open.desk);
    assert_eq!(open.shown_tags(), [" padded", "errand"]);
    open.remove_tag_and_settle(" padded");
    open.remove_tag_and_settle("errand");
    assert_eq!(open.shown_tags(), [""; 0]);

    let sent = open.fake.take_write_commands();
    let args: Vec<_> = sent.iter().map(|write| write.args.clone()).collect();
    assert_eq!(
        args,
        [
            json!({"id": "t-04", "labels": ["a, b", " padded", "errand"]}),
            json!({"id": "t-04", "labels": [" padded", "errand"]}),
            json!({"id": "t-04", "labels": ["errand"]}),
            json!({"id": "t-04", "labels": []}),
        ]
    );
    let after = open.fake.raw_item("u-alpha", "t-04").unwrap();
    let expected = json!({"labels": [], "updated_at": after["updated_at"]});
    assert_eq!(after, with(before, expected));
    assert!(pending_writes(&open.machines.mac()).unwrap().is_empty());
}

#[gpui::test]
fn tags_cannot_be_edited_where_the_source_does_not_take_labels(cx: &mut TestAppContext) {
    let others = [
        WriteField::Title,
        WriteField::Description,
        WriteField::Priority,
    ];
    for (fields, refusal) in [
        (&[][..], "This source is read-only"),
        (&others, "does not support editing task tags"),
    ] {
        let mut open = FieldDesk::labelled(fields, &["home"], cx);
        for remove in [false, true] {
            if remove {
                open.remove_tag_and_settle("home");
            } else {
                open.desk.keys("t");
                settle(&mut open.desk);
            }
            let toast = open.desk.toast();
            assert!(
                toast.contains(refusal),
                "{fields:?} remove={remove}: {toast}"
            );
            open.desk.pass(std::time::Duration::from_secs(5));
        }
        assert!(open.fake.take_write_commands().is_empty());
        assert_eq!(open.live_labels(), json!(["home"]));
    }
}

#[gpui::test]
fn labels_somebody_else_changed_are_kept_beside_a_tag_edit(cx: &mut TestAppContext) {
    let mut open = FieldDesk::with_labels(&["old", "keep"], cx);
    open.fake
        .set_item_labels("u-alpha", "t-04", &["keep", "x, y"]);
    open.type_tag_and_settle("mine");
    assert_eq!(open.live_labels(), json!(["keep", "x, y", "mine"]));
    assert_eq!(open.shown_tags(), ["keep", "x, y", "mine"]);
    open.fake.take_write_commands();

    open.remove_tag_and_settle("old");
    assert!(open.fake.take_write_commands().is_empty());
    assert_eq!(open.shown_tags(), ["keep", "x, y", "mine"]);
}

#[gpui::test]
fn two_tags_added_before_the_first_is_answered_both_stay(cx: &mut TestAppContext) {
    let sends = Gate::default();
    let fake = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
    let adapters = fake.adapters_with_fields(0, &[WriteField::Labels], sends.hook());
    let mut open = FieldDesk::start(fake, &adapters, cx);
    sends.close();
    open.type_tag("one");
    open.type_tag("two");
    sends.open();
    settle(&mut open.desk);
    assert_eq!(open.shown_tags(), ["one", "two"], "{}", open.desk.toast());
    assert_eq!(open.sent_labels(), [json!(["one"]), json!(["one", "two"])]);
}

#[gpui::test]
fn labels_todoist_rejects_are_not_shown_as_saved(cx: &mut TestAppContext) {
    let mut open = FieldDesk::with_labels(&["home"], cx);
    open.fake
        .fail_next_write_status(json!({"error": "Forbidden", "error_code": 32, "http_code": 403}));
    open.type_tag_and_settle("errand");
    assert!(
        open.desk.toast().contains("rejected labels edit"),
        "{}",
        open.desk.toast()
    );
    assert_eq!(open.shown_tags(), ["home"]);
    assert!(pending_writes(&open.machines.mac()).unwrap().is_empty());
}

#[gpui::test]
fn the_tag_picker_starts_from_the_open_page_when_the_list_is_older(cx: &mut TestAppContext) {
    use crate::support::a11y;

    let mut open = FieldDesk::open(&[WriteField::Labels], cx);
    open.desk.keys("escape");
    open.fake.advance_clock(1_000);
    open.fake.set_item_labels("u-alpha", "t-04", &["theirs"]);
    let task = open.task.clone();
    open.desk.open_task(&task);
    settle(&mut open.desk);
    let (row, page) = open.desk.read(|w| {
        let model = w.model();
        (
            model.detail_row(&task).unwrap().summary.tags,
            model.active_detail.as_ref().unwrap().task.tags.clone(),
        )
    });
    assert_eq!((row, page), (vec![], vec!["theirs".to_string()]));

    open.desk.cx.simulate_accessibility_activation();
    open.desk.keys("t");
    for (id, key) in [("tag-opt-0-theirs", "space"), ("tag-save-btn", "enter")] {
        a11y::tab_to(&mut open.desk.cx, id);
        a11y::press(&mut open.desk.cx, key);
    }
    settle(&mut open.desk);
    assert_eq!(open.sent_labels(), [json!([])], "{}", open.desk.toast());
}

#[gpui::test]
fn a_lost_labels_reply_is_repeated_after_a_restart(cx: &mut TestAppContext) {
    let mut open = FieldDesk::with_labels(&["home"], cx);
    open.fake.lose_next_write_reply(false, false);
    open.type_tag_and_settle("errand");
    let first = open.fake.take_write_commands();
    assert_eq!(first.len(), 1);
    assert_eq!(open.shown_tags(), ["home"]);

    open.restart(cx);
    open.type_tag_and_settle("errand");
    let second = open.fake.take_write_commands();
    assert_eq!(second.len(), 1, "toast={}", open.desk.toast());
    assert_eq!(second[0].raw_body, first[0].raw_body);
    assert_eq!(open.fake.apply_count("u-alpha", "t-04"), 1);
    assert_eq!(open.shown_tags(), ["home", "errand"]);
    assert!(pending_writes(&open.machines.mac()).unwrap().is_empty());
}

#[gpui::test]
fn a_lost_labels_reply_that_was_applied_is_not_taken_for_saved(cx: &mut TestAppContext) {
    let mut open = FieldDesk::with_labels(&["home"], cx);
    open.fake.lose_next_write_reply(true, false);
    open.type_tag_and_settle("errand");
    open.fake.take_write_commands();

    open.restart(cx);
    assert_eq!(open.shown_tags(), ["home", "errand"]);
    let task = open.task.clone();
    open.desk.act(|w, _, cx| {
        let again = cadet_desktop::service::TagChange {
            add: vec!["errand".into()],
            ..Default::default()
        };
        w.request_tag_change(task, again, cx);
    });
    settle(&mut open.desk);
    assert!(
        open.desk.toast().contains("may or may not have been saved"),
        "{}",
        open.desk.toast()
    );
    assert!(open.fake.take_write_commands().is_empty());
    assert_eq!(
        pending_writes(&open.machines.mac()).unwrap()[0].state,
        WriteState::NeedsReconciliation
    );
}
