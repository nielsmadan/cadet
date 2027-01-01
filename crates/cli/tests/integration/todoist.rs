use cadet_cli::CliRunResult;
use cadet_registry::Registry;
use cadet_sources::credentials;
use cadet_sources::fixture_adapter::mock_server::MockResponse;
use cadet_sources::todoist::fake::{FakeTodoist, START_MS, item, project};
use cadet_sources::todoist::{TestOptions, TodoistAdapter};
use cadet_sources::{AdapterRegistry, SourceAdapter};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const ALPHA_TOKEN: &str = "synthetic-alpha-token";
const BETA_TOKEN: &str = "synthetic-beta-token";
const CHILD_HOME: &str = "CADET_TEST_INTERRUPTED_HOME";
const CHILD_URL: &str = "CADET_TEST_INTERRUPTED_URL";

fn run(home: &Path, args: &[&str], adapters: &AdapterRegistry) -> CliRunResult {
    let args = std::iter::once("cadet").chain(args.iter().copied());
    cadet_cli::run_with_adapters(args, home.to_path_buf(), adapters.clone())
}

fn ok(home: &Path, args: &[&str], adapters: &AdapterRegistry) -> CliRunResult {
    let ran = run(home, args, adapters);
    assert!(ran.ok, "{args:?}: {}", ran.stderr);
    ran
}

fn save_token(home: &Path, name: &str, fake: &FakeTodoist, account: Option<&str>, token: &str) {
    credentials::save_source_token_for_binding(home, name, "todoist", fake.url(), account, token)
        .unwrap();
}

fn add(home: &Path, name: &str, fake: &FakeTodoist, token: &str) -> CliRunResult {
    save_token(home, name, fake, None, token);
    let args = ["source", "add", name, "--type", "todoist"];
    ok(home, &args, &fake.adapters())
}

fn list(home: &Path, project: &str, adapters: &AdapterRegistry) -> Vec<Value> {
    let ran = ok(
        home,
        &["ls", "--all", "--json", "--project", project],
        adapters,
    );
    let listed: Value = serde_json::from_str(&ran.stdout).unwrap();
    listed["tasks"].as_array().unwrap().clone()
}

fn named<'a>(tasks: &'a [Value], title: &str) -> Option<&'a Value> {
    tasks.iter().find(|task| task["title"] == title)
}

fn titles(tasks: &[Value]) -> Vec<&str> {
    let mut titles: Vec<_> = tasks.iter().map(|t| t["title"].as_str().unwrap()).collect();
    titles.sort_unstable();
    titles
}

fn uid(tasks: &[Value], title: &str) -> String {
    let task = named(tasks, title).unwrap_or_else(|| panic!("no `{title}` in {tasks:?}"));
    task["uid"].as_str().unwrap().to_string()
}

fn assert_child_of_parent(home: &Path, project: &str, tasks: &[Value], adapters: &AdapterRegistry) {
    let key = named(tasks, "Write the list").unwrap()["key"]
        .as_str()
        .unwrap();
    let ran = ok(
        home,
        &["show", "--json", &format!("{project}/{key}")],
        adapters,
    );
    let shown: Value = serde_json::from_str(&ran.stdout).unwrap();
    let parent = &shown["task"]["parent"]["uid"];
    assert_eq!(*parent, uid(tasks, "Plan the week"), "{shown}");
}

fn checkpoint(home: &Path) -> Vec<u8> {
    let reg = Registry::load_from(home.to_path_buf()).unwrap();
    let index = cadet_store_sqlite::SqliteIndex::open(&reg.index_path()).unwrap();
    let stream = index.source_stream("todo").unwrap().unwrap();
    stream.checkpoint.unwrap()
}

fn refresh_in_a_process_that_dies_before_the_commit(home: &Path, url: &str) {
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "todoist::dies_before_the_commit",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD_HOME, home)
        .env(CHILD_URL, url)
        .output()
        .unwrap();
    assert!(!child.status.success());
    assert!(
        String::from_utf8_lossy(&child.stderr).contains("about to commit"),
        "{child:?}"
    );
}

#[test]
#[ignore = "run by the_four_steps as a process of its own"]
fn dies_before_the_commit() {
    let (Ok(home), Ok(url)) = (std::env::var(CHILD_HOME), std::env::var(CHILD_URL)) else {
        return;
    };
    let mut adapters = AdapterRegistry::default();
    adapters.register(Arc::new(TodoistAdapter::for_test(TestOptions {
        url,
        fresh_ms: 0,
        now: Arc::new(|| START_MS),
        before_commit: Some(Arc::new(|| {
            eprintln!("about to commit");
            std::process::abort();
        })),
        allow_title_write: false,
        before_write_send: None,
    })));
    run(Path::new(&home), &["source", "ls"], &adapters);
}

#[test]
fn the_four_steps_keep_tasks_parents_and_outcomes_right() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let mut alpha = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
    alpha.first_snapshot();

    let added = add(home, "todo", &alpha, ALPHA_TOKEN);
    assert!(added.stdout.contains("[read-only]"), "{}", added.stdout);
    assert!(
        added.stdout.contains("todo/p-A  name `Home`"),
        "{}",
        added.stdout
    );
    ok(home, &["source", "ls"], &alpha.adapters());
    let home_tasks = list(home, "todo/p-A", &alpha.adapters());
    let garden = list(home, "todo/p-B", &alpha.adapters());
    assert_eq!(
        titles(&home_tasks),
        [
            "Old errand",
            "Pay rent",
            "Plan the week",
            "Read book",
            "Write the list"
        ]
    );
    assert_child_of_parent(home, "todo/p-A", &home_tasks, &alpha.adapters());
    assert_eq!(named(&garden, "Water plants").unwrap()["due"], "2026-03-28");
    let (parent, child) = (
        uid(&home_tasks, "Plan the week"),
        uid(&home_tasks, "Write the list"),
    );
    let plants = uid(&garden, "Water plants");

    alpha.take_asked();
    let key = named(&home_tasks, "Pay rent").unwrap()["key"]
        .as_str()
        .unwrap();
    let key = format!("todo/p-A/{key}");
    for args in [
        vec!["done", key.as_str()],
        vec!["set", key.as_str(), "title=Changed"],
        vec!["rm", key.as_str()],
        vec!["add", "New", "--project", "todo/p-A"],
    ] {
        let refused = run(home, &args, &alpha.adapters());
        assert!(!refused.ok, "{args:?}");
        assert!(
            refused.stderr.contains("does not support"),
            "{}",
            refused.stderr
        );
    }
    assert_eq!(alpha.take_asked(), Vec::<String>::new());

    alpha.go_offline();
    let offline = list(home, "todo/p-A", &alpha.adapters());
    assert_eq!(offline, home_tasks);
    assert_child_of_parent(home, "todo/p-A", &offline, &alpha.adapters());
    assert_eq!(list(home, "todo/p-B", &alpha.adapters()), garden);
    alpha.go_online();

    alpha.rename_and_move();
    refresh_in_a_process_that_dies_before_the_commit(home, alpha.url());
    assert_eq!(checkpoint(home), b"c1");
    alpha.go_offline();
    assert_eq!(list(home, "todo/p-A", &alpha.adapters()), home_tasks);
    assert_eq!(list(home, "todo/p-B", &alpha.adapters()), garden);
    alpha.go_online();

    ok(home, &["source", "ls"], &alpha.adapters());
    assert_eq!(checkpoint(home), b"c2");
    let house = list(home, "todo/p-A", &alpha.adapters());
    let garden = list(home, "todo/p-B", &alpha.adapters());
    assert_eq!(titles(&house), ["Old errand", "Pay rent", "Read book"]);
    assert_eq!(
        titles(&garden),
        ["Plan the week", "Water plants", "Write the list"]
    );
    assert_eq!(uid(&garden, "Plan the week"), parent);
    assert_eq!(uid(&garden, "Write the list"), child);
    assert_child_of_parent(home, "todo/p-B", &garden, &alpha.adapters());
    let projects = ok(home, &["project", "ls"], &alpha.adapters());
    assert!(
        projects.stdout.contains("name `House`"),
        "{}",
        projects.stdout
    );

    let untouched = named(&house, "Read book").unwrap().clone();
    alpha.complete_delete_and_recur();
    let house = list(home, "todo/p-A", &alpha.adapters());
    let garden = list(home, "todo/p-B", &alpha.adapters());
    assert_eq!(checkpoint(home), b"c3");
    assert_eq!(titles(&house), ["Pay rent", "Read book"]);
    assert_eq!(named(&house, "Pay rent").unwrap()["state"], "done");
    assert_eq!(named(&house, "Read book"), Some(&untouched));
    let next = named(&garden, "Water plants").unwrap();
    assert_eq!(uid(&garden, "Water plants"), plants);
    assert_eq!(
        (&next["due"], &next["state"]),
        (&json!("2026-03-29"), &json!("open"))
    );
    let key = next["key"].as_str().unwrap();
    let shown = ok(
        home,
        &["show", &format!("todo/p-B/{key}")],
        &alpha.adapters(),
    );
    assert!(
        shown
            .stdout
            .contains("2026-03-29T08:00:00+02:00[Europe/Berlin]"),
        "{}",
        shown.stdout
    );

    alpha.leave_home();
    let lost = ok(home, &["source", "ls"], &alpha.adapters());
    assert!(lost.stdout.contains("access lost"), "{}", lost.stdout);
    assert_eq!(list(home, "todo/p-A", &alpha.adapters()), house);

    let beta = FakeTodoist::start(BETA_TOKEN, "u-beta");
    beta.set_full(
        "b1",
        json!({
            "projects": [project("p-A", "Beta home")],
            "items": [item("t-01", "p-A", "Beta's own task")],
        }),
    );
    add(home, "other", &beta, BETA_TOKEN);
    let other = list(home, "other/p-A", &beta.adapters());
    assert_eq!(titles(&other), ["Beta's own task"]);
    assert_ne!(uid(&other, "Beta's own task"), parent);
}

#[test]
fn a_stale_checkpoint_and_a_rate_limit_leave_the_last_good_list_until_a_refresh_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let alpha = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
    alpha.first_snapshot();
    add(home, "todo", &alpha, ALPHA_TOKEN);
    alpha.rename_and_move();
    ok(home, &["source", "ls"], &alpha.adapters());
    let garden = list(home, "todo/p-B", &alpha.adapters());
    let house = list(home, "todo/p-A", &alpha.adapters());

    alpha.expire_checkpoints();
    alpha.fresh_snapshot();
    let limited = r#"{"error":"Slow down","error_extra":{"retry_after":20}}"#;
    alpha.fail_next(MockResponse::status(429, limited));
    let ran = run(home, &["source", "ls"], &alpha.adapters());
    assert!(
        ran.stdout.contains("rate limited"),
        "{}{}",
        ran.stdout,
        ran.stderr
    );
    alpha.take_asked();
    assert_eq!(list(home, "todo/p-A", &alpha.adapters()), house);
    assert_eq!(alpha.take_asked(), Vec::<String>::new());

    alpha.advance_clock(20_000);
    ok(home, &["source", "ls"], &alpha.adapters());

    let after = list(home, "todo/p-B", &alpha.adapters());
    assert_eq!(titles(&after), titles(&garden));
    assert_eq!(uid(&after, "Plan the week"), uid(&garden, "Plan the week"));
    let house = list(home, "todo/p-A", &alpha.adapters());
    assert_eq!(named(&house, "Read book").unwrap()["state"], "unlisted");
}

#[test]
fn another_account_under_the_same_name_never_shows_the_first_ones_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let alpha = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
    alpha.first_snapshot();
    add(home, "todo", &alpha, ALPHA_TOKEN);
    list(home, "todo/p-A", &alpha.adapters());

    alpha.expire_checkpoints();
    alpha.answer_as("u-beta");
    alpha.set_full(
        "b1",
        json!({
            "projects": [project("p-A", "Beta home")],
            "items": [item("t-01", "p-A", "Beta's own task")],
        }),
    );
    let refused = run(home, &["source", "ls"], &alpha.adapters());
    assert!(
        refused.stdout.contains("u-beta"),
        "{}{}",
        refused.stdout,
        refused.stderr
    );
    save_token(home, "todo", &alpha, Some("u-beta"), ALPHA_TOKEN);
    let args = [
        "source",
        "add",
        "todo",
        "--type",
        "todoist",
        "--account",
        "u-beta",
        "--force",
    ];
    ok(home, &args, &alpha.adapters());

    let tasks = list(home, "todo/p-A", &alpha.adapters());
    assert_eq!(titles(&tasks), ["Beta's own task"]);
}

#[test]
fn a_cadet_source_still_needs_its_address() {
    let dir = tempfile::tempdir().unwrap();
    let ran = run(
        dir.path(),
        &["source", "add", "studio"],
        &AdapterRegistry::default(),
    );
    assert!(!ran.ok);
    assert!(ran.stderr.contains("--url is required"), "{}", ran.stderr);
}

#[test]
fn todoist_is_built_in_with_its_official_address() {
    let descriptor = TodoistAdapter::default().descriptor();
    assert_eq!(
        descriptor.default_url.as_deref(),
        Some("https://api.todoist.com")
    );
    assert!(descriptor.capabilities.is_read_only());
}

#[test]
fn cli_todoist_title_edit_preserves_rich_fields_gates_non_title_and_handles_restart_recovery() {
    use cadet_sources::todoist::fake::with;
    use cadet_sources::todoist::writes::{WriteState, pending_writes};

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let fake = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
    let rich = with(
        item("t-rich", "p-A", "Rich CLI task"),
        json!({
            "description": "Body untouched by CLI",
            "priority": 4,
            "labels": ["cli", "keep"],
            "due": {
                "date": "2026-03-28T07:00:00Z",
                "timezone": "Europe/Berlin",
                "string": "every day at 08:00",
                "lang": "en",
                "is_recurring": true,
            },
            "deadline": {"date": "2026-04-20"},
            "duration": {"amount": 30, "unit": "minute"},
            "parent_id": "t-01",
            "section_id": "s-1",
            "responsible_uid": "u-collab",
            "comments": [{"id": "c-1", "content": "CLI comment"}],
            "x_unknown_cli": {"keep": true},
        }),
    );
    fake.set_full(
        "c1",
        json!({
            "projects": [project("p-A", "Home")],
            "sections": [{"id": "s-1", "name": "Focus", "project_id": "p-A", "is_deleted": false}],
            "items": [item("t-01", "p-A", "Parent"), item("t-ord", "p-A", "Plain CLI task"), rich],
        }),
    );

    save_token(home, "todo", &fake, None, ALPHA_TOKEN);
    let writable = fake.adapters_writable_with(60_000, None);
    ok(
        home,
        &["source", "add", "todo", "--type", "todoist"],
        &writable,
    );

    let tasks = list(home, "todo/p-A", &writable);
    let ord_key = named(&tasks, "Plain CLI task").unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();
    let rich_key = named(&tasks, "Rich CLI task").unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();
    let ord_target = format!("todo/p-A/{ord_key}");
    let rich_target = format!("todo/p-A/{rich_key}");

    fake.take_asked();
    fake.take_write_commands();
    let ro_refused = run(
        home,
        &["set", &ord_target, "title=Blocked on read-only"],
        &fake.adapters(),
    );
    assert!(!ro_refused.ok);
    assert!(fake.take_asked().is_empty());
    assert!(fake.take_write_commands().is_empty());

    let updated = ok(
        home,
        &["set", &ord_target, "title=Plain CLI renamed"],
        &writable,
    );
    assert!(
        updated.stdout.contains("Plain CLI renamed"),
        "{}",
        updated.stdout
    );
    let cmds = fake.take_write_commands();
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].command_type, "item_update");
    let mut keys: Vec<&str> = cmds[0]
        .args
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["content", "id"]);

    let rich_before = fake.raw_item("u-alpha", "t-rich").unwrap();
    ok(
        home,
        &["set", &rich_target, "title=Rich CLI renamed"],
        &writable,
    );
    let rich_after = fake.raw_item("u-alpha", "t-rich").unwrap();
    assert_eq!(rich_after["content"], "Rich CLI renamed");
    for untouched in [
        "description",
        "priority",
        "labels",
        "due",
        "deadline",
        "duration",
        "parent_id",
        "section_id",
        "responsible_uid",
        "comments",
        "x_unknown_cli",
    ] {
        assert_eq!(rich_after[untouched], rich_before[untouched], "{untouched}");
    }
    fake.take_write_commands();

    for args in [
        vec!["set", rich_target.as_str(), "priority=p2"],
        vec!["done", rich_target.as_str()],
        vec!["rm", rich_target.as_str()],
        vec!["add", "Blocked", "--project", "todo/p-A"],
    ] {
        let refused = run(home, &args, &writable);
        assert!(!refused.ok, "{args:?}");
        assert!(
            refused.stderr.contains("does not support"),
            "{}",
            refused.stderr
        );
    }
    assert!(fake.take_write_commands().is_empty());

    fake.advance_clock(1_000);
    fake.set_item_content("u-alpha", "t-ord", "Changed remotely before CLI set");
    let stale = run(
        home,
        &["set", &ord_target, "title=Stale CLI edit"],
        &writable,
    );
    assert!(!stale.ok);
    assert!(fake.take_write_commands().is_empty());

    ok(home, &["source", "ls"], &fake.adapters_writable());
    fake.lose_next_write_reply(false, false);
    let uncertain = run(
        home,
        &["set", &ord_target, "title=Retried after CLI restart"],
        &fake.adapters_writable(),
    );
    assert!(!uncertain.ok);
    let lost_cmds = fake.take_write_commands();
    assert_eq!(lost_cmds.len(), 1);
    assert_eq!(pending_writes(home).unwrap().len(), 1);

    ok(
        home,
        &["set", &ord_target, "title=Retried after CLI restart"],
        &fake.adapters_writable(),
    );
    let retry_cmds = fake.take_write_commands();
    assert_eq!(retry_cmds.len(), 1);
    assert_eq!(retry_cmds[0].uuid, lost_cmds[0].uuid);
    assert_eq!(retry_cmds[0].raw_body, lost_cmds[0].raw_body);
    assert!(pending_writes(home).unwrap().is_empty());

    fake.lose_next_write_reply(false, false);
    let uncertain2 = run(
        home,
        &["set", &rich_target, "title=Lost before competing edit"],
        &fake.adapters_writable(),
    );
    assert!(!uncertain2.ok);
    fake.take_write_commands();
    fake.advance_clock(2_000);
    fake.set_item_content("u-alpha", "t-rich", "Competing edit after lost CLI write");

    let blocked = run(
        home,
        &["set", &rich_target, "title=Lost before competing edit"],
        &fake.adapters_writable(),
    );
    assert!(!blocked.ok);
    assert!(fake.take_write_commands().is_empty());
    let rows = pending_writes(home).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, WriteState::NeedsReconciliation);
    if let Ok(ob) = cadet_app::outbox::Outbox::open(home) {
        assert!(ob.waiting_changes().unwrap().is_empty());
    }
}
