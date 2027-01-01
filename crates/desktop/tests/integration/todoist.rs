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
