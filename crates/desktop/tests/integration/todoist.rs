use crate::support::Machines;
use crate::support::desk::{Desk, draft, find, state_of};
use cadet_desktop::remote::{ProblemKind, Secret, SourceForm};
use cadet_desktop::service::CadetService;
use cadet_sources::AdapterRegistry;
use cadet_sources::fixture_adapter::mock_server::MockResponse;
use cadet_sources::todoist::fake::{FakeTodoist, item, project};
use gpui::TestAppContext;
use serde_json::json;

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
