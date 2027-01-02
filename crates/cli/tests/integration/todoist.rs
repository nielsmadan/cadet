use cadet_cli::CliRunResult;
use cadet_registry::Registry;
use cadet_sources::credentials;
use cadet_sources::fixture_adapter::mock_server::MockResponse;
use cadet_sources::todoist::fake::{FakeTodoist, START_MS, item, project, with};
use cadet_sources::todoist::writes::WriteField;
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

#[test]
fn cli_todoist_description_edit_preserves_exact_text_clears_guards_mixed_and_recovers() {
    use cadet_sources::todoist::writes::{WriteField, WriteState, pending_writes};

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let fake = Arc::new(FakeTodoist::start(ALPHA_TOKEN, "u-alpha"));
    fake.also_answer_for(BETA_TOKEN, "u-beta");
    let rich = with(
        item("t-rich", "p-A", "Rich CLI task"),
        json!({
            "description": "Original\nbody",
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
    fake.set_user_full(
        "u-alpha",
        "c1",
        json!({
            "projects": [project("p-A", "Home")],
            "sections": [{"id": "s-1", "name": "Focus", "project_id": "p-A", "is_deleted": false}],
            "items": [item("t-01", "p-A", "Parent"), item("t-ord", "p-A", "Plain CLI task"), rich],
        }),
    );
    fake.set_user_full(
        "u-beta",
        "b1",
        json!({
            "projects": [project("p-A", "Home")],
            "items": [item("t-ord", "p-A", "Plain CLI task")],
        }),
    );

    save_token(home, "todo", &fake, None, ALPHA_TOKEN);
    let desc_adapters = fake.adapters_description_writable_with(60_000, None);
    ok(
        home,
        &["source", "add", "todo", "--type", "todoist"],
        &desc_adapters,
    );
    let tasks = list(home, "todo/p-A", &desc_adapters);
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

    let body_file = dir.path().join("desc.md");
    let exact_file_text = "\r\nLine 1  \r\n\n  indented café\nlast line\n";
    std::fs::write(&body_file, exact_file_text).unwrap();
    let body_file_arg = body_file.to_str().unwrap();

    fake.take_asked();
    fake.take_write_commands();
    for adapters in [fake.adapters(), fake.adapters_writable()] {
        for args in [
            vec!["set", ord_target.as_str(), "body=Blocked"],
            vec!["edit", ord_target.as_str(), "--body-file", body_file_arg],
        ] {
            let refused = run(home, &args, &adapters);
            assert!(!refused.ok, "{args:?}");
            assert!(
                refused.stderr.contains("does not support"),
                "{}",
                refused.stderr
            );
        }
    }
    assert!(fake.take_asked().is_empty());
    assert!(fake.take_write_commands().is_empty());

    let rich_before = fake.raw_item("u-alpha", "t-rich").unwrap();
    let set_text = "Line A\n  indented  \r\nLine B\n";
    ok(
        home,
        &["set", &rich_target, &format!("body={set_text}")],
        &desc_adapters,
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
    assert_eq!(keys, ["description", "id"]);
    assert_eq!(cmds[0].args["description"], set_text);
    let rich_after = fake.raw_item("u-alpha", "t-rich").unwrap();
    assert_eq!(rich_after["description"], set_text);
    for untouched in [
        "content",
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
    let shown: Value =
        serde_json::from_str(&ok(home, &["show", "--json", &rich_target], &desc_adapters).stdout)
            .unwrap();
    assert_eq!(shown["task"]["body"], set_text);

    let rich_rev = shown["revision"].as_str().unwrap().to_string();
    let stale_file = run(
        home,
        &[
            "edit",
            &rich_target,
            "--body-file",
            body_file_arg,
            "--if-revision",
            "stale-rev",
        ],
        &desc_adapters,
    );
    assert!(!stale_file.ok);
    assert!(fake.take_write_commands().is_empty());

    ok(
        home,
        &[
            "edit",
            &rich_target,
            "--body-file",
            body_file_arg,
            "--if-revision",
            &rich_rev,
        ],
        &desc_adapters,
    );
    let file_cmds = fake.take_write_commands();
    assert_eq!(file_cmds.len(), 1);
    assert_eq!(file_cmds[0].args["description"], exact_file_text);
    assert_eq!(
        fake.raw_item("u-alpha", "t-rich").unwrap()["description"],
        exact_file_text
    );

    let both = fake.adapters_title_and_description_writable();
    for (adapters, args) in [
        (
            desc_adapters.clone(),
            vec!["set", rich_target.as_str(), "title=Blocked"],
        ),
        (
            desc_adapters.clone(),
            vec!["set", rich_target.as_str(), "body=Blocked", "priority=p1"],
        ),
        (
            desc_adapters.clone(),
            vec!["set", rich_target.as_str(), "state=done", "body=Blocked"],
        ),
        (
            desc_adapters.clone(),
            vec![
                "edit",
                rich_target.as_str(),
                "--append-body-file",
                body_file_arg,
            ],
        ),
        (
            both,
            vec!["set", rich_target.as_str(), "title=Mixed", "body=Mixed"],
        ),
    ] {
        let refused = run(home, &args, &adapters);
        assert!(!refused.ok, "{args:?}");
        assert!(
            refused.stderr.contains("does not support"),
            "{}",
            refused.stderr
        );
    }
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(
        fake.raw_item("u-alpha", "t-rich").unwrap()["content"],
        "Rich CLI task"
    );
    assert_eq!(
        fake.raw_item("u-alpha", "t-rich").unwrap()["description"],
        exact_file_text
    );

    fake.advance_clock(1_000);
    let fake_for_hook = Arc::clone(&fake);
    let concurrent_adapters = fake.adapters_description_writable_with(
        0,
        Some(Arc::new(move || {
            fake_for_hook.advance_clock(500);
            fake_for_hook.set_item_content("u-alpha", "t-rich", "Concurrent CLI title");
        })),
    );
    ok(home, &["set", &rich_target, "body="], &concurrent_adapters);
    let clear_cmds = fake.take_write_commands();
    assert_eq!(clear_cmds.len(), 1);
    assert_eq!(clear_cmds[0].args["description"], "");
    let rich_cleared = fake.raw_item("u-alpha", "t-rich").unwrap();
    assert_eq!(rich_cleared["description"], "");
    assert_eq!(rich_cleared["content"], "Concurrent CLI title");

    fake.advance_clock(1_000);
    fake.set_item_description("u-alpha", "t-ord", "Changed remotely before CLI set");
    let stale = run(
        home,
        &["set", &ord_target, "body=Stale CLI body"],
        &desc_adapters,
    );
    assert!(!stale.ok);
    assert!(fake.take_write_commands().is_empty());

    ok(
        home,
        &["source", "ls"],
        &fake.adapters_description_writable(),
    );
    fake.lose_next_write_reply(false, false);
    let uncertain = run(
        home,
        &["set", &ord_target, "body=Retry CLI\nbody"],
        &fake.adapters_description_writable(),
    );
    assert!(!uncertain.ok);
    let first = fake.take_write_commands();
    assert_eq!(first.len(), 1);
    assert_eq!(
        pending_writes(home).unwrap()[0].field,
        WriteField::Description
    );

    fake.answer_as("u-beta");
    let rebound = run(
        home,
        &["set", &ord_target, "body=Retry CLI\nbody"],
        &fake.adapters_description_writable(),
    );
    assert!(!rebound.ok);
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(fake.raw_item("u-beta", "t-ord").unwrap()["description"], "");

    fake.answer_as("u-alpha");
    ok(
        home,
        &["set", &ord_target, "body=Retry CLI\nbody"],
        &fake.adapters_description_writable(),
    );
    let retry = fake.take_write_commands();
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].uuid, first[0].uuid);
    assert_eq!(retry[0].raw_body, first[0].raw_body);
    assert_eq!(fake.apply_count("u-alpha", "t-ord"), 1);
    assert!(pending_writes(home).unwrap().is_empty());

    fake.lose_next_write_reply(false, false);
    let uncertain2 = run(
        home,
        &["set", &ord_target, "body=Lost before competing"],
        &fake.adapters_description_writable(),
    );
    assert!(!uncertain2.ok);
    fake.take_write_commands();
    fake.advance_clock(2_000);
    fake.set_item_description("u-alpha", "t-ord", "Competing CLI description");
    let blocked = run(
        home,
        &["set", &ord_target, "body=Lost before competing"],
        &fake.adapters_description_writable(),
    );
    assert!(!blocked.ok);
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(
        pending_writes(home).unwrap()[0].state,
        WriteState::NeedsReconciliation
    );

    cadet_sources::todoist::writes::reconcile_pending_write(
        home,
        &pending_writes(home).unwrap()[0].binding_key,
        &cadet_core::TaskUid::parse(&pending_writes(home).unwrap()[0].task_uid).unwrap(),
        &pending_writes(home).unwrap()[0].uuid,
    )
    .unwrap();
    ok(
        home,
        &["source", "ls"],
        &fake.adapters_description_writable(),
    );
    fake.lose_next_write_reply(true, false);
    let lost_applied = run(
        home,
        &["set", &ord_target, "body=Applied before lost reply"],
        &fake.adapters_description_writable(),
    );
    assert!(!lost_applied.ok);
    fake.take_write_commands();
    let retry_applied = run(
        home,
        &["set", &ord_target, "body=Applied before lost reply"],
        &fake.adapters_description_writable(),
    );
    assert!(!retry_applied.ok, "{}", retry_applied.stdout);
    assert!(
        retry_applied.stderr.contains("cannot confirm authorship"),
        "{}",
        retry_applied.stderr
    );
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(
        pending_writes(home).unwrap()[0].state,
        WriteState::NeedsReconciliation
    );

    let row = pending_writes(home).unwrap().remove(0);
    cadet_sources::todoist::writes::reconcile_pending_write(
        home,
        &row.binding_key,
        &cadet_core::TaskUid::parse(&row.task_uid).unwrap(),
        &row.uuid,
    )
    .unwrap();
    let applied_file = dir.path().join("applied.md");
    std::fs::write(&applied_file, "File applied\r\nbefore drop").unwrap();
    fake.lose_next_write_reply(true, false);
    let lost_file = run(
        home,
        &[
            "edit",
            &ord_target,
            "--body-file",
            applied_file.to_str().unwrap(),
        ],
        &fake.adapters_description_writable(),
    );
    assert!(!lost_file.ok);
    fake.take_write_commands();
    let retry_file = run(
        home,
        &[
            "edit",
            &ord_target,
            "--body-file",
            applied_file.to_str().unwrap(),
        ],
        &fake.adapters_description_writable(),
    );
    assert!(!retry_file.ok, "{}", retry_file.stdout);
    assert!(
        retry_file.stderr.contains("cannot confirm authorship"),
        "{}",
        retry_file.stderr
    );
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(
        pending_writes(home).unwrap()[0].state,
        WriteState::NeedsReconciliation
    );

    let row = pending_writes(home).unwrap().remove(0);
    cadet_sources::todoist::writes::reconcile_pending_write(
        home,
        &row.binding_key,
        &cadet_core::TaskUid::parse(&row.task_uid).unwrap(),
        &row.uuid,
    )
    .unwrap();
    let cached_desc_adapters = fake.adapters_description_writable_with(10_000, None);
    ok(home, &["set", &ord_target, "body=a"], &cached_desc_adapters);
    let shown_a: Value = serde_json::from_str(
        &ok(
            home,
            &["show", "--json", &ord_target],
            &cached_desc_adapters,
        )
        .stdout,
    )
    .unwrap();
    let rev_a = shown_a["revision"].as_str().unwrap().to_string();
    fake.take_write_commands();

    fake.set_item_description("u-alpha", "t-ord", "a  ");
    let stale_set_ws = run(home, &["set", &ord_target, "body=b"], &cached_desc_adapters);
    assert!(!stale_set_ws.ok, "{}", stale_set_ws.stdout);
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(
        fake.raw_item("u-alpha", "t-ord").unwrap()["description"],
        "a  "
    );

    let crlf_file = dir.path().join("crlf.md");
    std::fs::write(&crlf_file, "b").unwrap();
    fake.set_item_description("u-alpha", "t-ord", "a\r\n");
    let stale_file_crlf = run(
        home,
        &[
            "edit",
            &ord_target,
            "--body-file",
            crlf_file.to_str().unwrap(),
            "--if-revision",
            &rev_a,
        ],
        &cached_desc_adapters,
    );
    assert!(!stale_file_crlf.ok, "{}", stale_file_crlf.stdout);
    assert!(
        stale_file_crlf.stderr.contains("changed since it was read"),
        "{}",
        stale_file_crlf.stderr
    );
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(
        fake.raw_item("u-alpha", "t-ord").unwrap()["description"],
        "a\r\n"
    );
}

struct FieldHome {
    dir: tempfile::TempDir,
    fake: FakeTodoist,
    task: String,
    adapters: AdapterRegistry,
}

impl FieldHome {
    fn new(fields: &[WriteField]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeTodoist::start(ALPHA_TOKEN, "u-alpha");
        fake.first_snapshot();
        save_token(dir.path(), "todo", &fake, None, ALPHA_TOKEN);
        let adapters = fake.adapters_with_fields(0, fields, None);
        let add = ["source", "add", "todo", "--type", "todoist"];
        ok(dir.path(), &add, &adapters);
        let tasks = list(dir.path(), "todo/p-A", &adapters);
        let key = named(&tasks, "Pay rent").unwrap()["key"].as_str().unwrap();
        let task = format!("todo/p-A/{key}");
        fake.take_asked();
        Self {
            dir,
            fake,
            task,
            adapters,
        }
    }

    fn set(&self, assignments: &[&str]) -> CliRunResult {
        let args: Vec<&str> = ["set", self.task.as_str()]
            .into_iter()
            .chain(assignments.iter().copied())
            .collect();
        run(self.dir.path(), &args, &self.adapters)
    }

    fn shown_priority(&self) -> String {
        let tasks = list(self.dir.path(), "todo/p-A", &self.adapters);
        named(&tasks, "Pay rent").unwrap()["priority"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

#[test]
fn set_sends_each_priority_as_its_provider_number_alone() {
    let home = FieldHome::new(&[WriteField::Priority]);
    for (name, number) in [("p1", 4), ("p2", 3), ("p3", 2), ("p4", 1)] {
        home.fake.advance_clock(1_000);
        let set = home.set(&[&format!("priority={name}")]);
        assert!(set.ok, "{name}: {}", set.stderr);
        let sent = home.fake.take_write_commands();
        assert_eq!(sent.len(), 1, "{name}");
        assert_eq!(sent[0].args, json!({"id": "t-04", "priority": number}));
        assert_eq!(home.shown_priority(), name);
    }
}

#[test]
fn set_refuses_a_priority_the_source_cannot_write_without_a_request() {
    for fields in [
        &[][..],
        &[WriteField::Title],
        &[WriteField::Description],
        &[WriteField::Title, WriteField::Description],
    ] {
        let home = FieldHome::new(fields);
        let refused = home.set(&["priority=p1"]);
        assert!(!refused.ok, "{fields:?}");
        assert!(
            refused.stderr.contains("does not support") || refused.stderr.contains("read-only"),
            "{}",
            refused.stderr
        );
        assert!(home.fake.take_asked().is_empty());
    }
}

#[test]
fn set_refuses_mixed_and_unknown_priority_values_without_a_write() {
    let home = FieldHome::new(&WriteField::ALL);
    let before = home.fake.raw_item("u-alpha", "t-04").unwrap();
    for mixed in [
        ["priority=p1", "title=Mixed"],
        ["body=Mixed", "priority=p1"],
        ["priority=p1", "tags=mixed"],
        ["state=done", "priority=p1"],
    ] {
        let refused = home.set(&mixed);
        assert!(!refused.ok, "{mixed:?}");
        assert!(
            refused.stderr.contains("does not support"),
            "{}",
            refused.stderr
        );
    }
    for unknown in ["priority=p0", "priority=p5", "priority=4", "priority=high"] {
        let refused = home.set(&[unknown]);
        assert!(!refused.ok, "{unknown}");
        assert!(refused.stderr.contains("p1"), "{}", refused.stderr);
    }
    assert!(home.fake.take_write_commands().is_empty());
    assert_eq!(home.fake.raw_item("u-alpha", "t-04").unwrap(), before);
}

#[test]
fn set_repeats_a_priority_whose_reply_was_lost_until_somebody_else_changes_it() {
    let home = FieldHome::new(&[WriteField::Priority]);
    let set = |name: &str| home.set(&[&format!("priority={name}")]);
    home.fake.lose_next_write_reply(false, false);
    assert!(!set("p1").ok);
    let first = home.fake.take_write_commands();
    let again = set("p1");
    assert!(again.ok, "{}", again.stderr);
    let second = home.fake.take_write_commands();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].raw_body, first[0].raw_body);
    assert_eq!(home.fake.apply_count("u-alpha", "t-04"), 1);

    home.fake.lose_next_write_reply(false, false);
    assert!(!set("p2").ok);
    home.fake.take_write_commands();
    home.fake.advance_clock(1_000);
    home.fake.set_item_priority("u-alpha", "t-04", 2);
    let blocked = set("p2");
    assert!(!blocked.ok);
    assert!(
        blocked.stderr.contains("changed after an uncertain write"),
        "{}",
        blocked.stderr
    );
    assert!(home.fake.take_write_commands().is_empty());
    assert_eq!(home.shown_priority(), "p3");
}

fn labels_home(labels: &[&str]) -> FieldHome {
    let home = FieldHome::new(&[WriteField::Labels]);
    home.fake.advance_clock(1_000);
    home.fake.set_item_labels("u-alpha", "t-04", labels);
    home.fake.take_asked();
    home
}

fn shown_tags(home: &FieldHome) -> Value {
    let tasks = list(home.dir.path(), "todo/p-A", &home.adapters);
    named(&tasks, "Pay rent").unwrap()["tags"].clone()
}

#[test]
fn set_adds_replaces_and_clears_labels_alone() {
    let home = labels_home(&["home"]);
    let before = home.fake.raw_item("u-alpha", "t-04").unwrap();
    for (assignment, labels) in [
        ("tags=home, errand", &["home", "errand"][..]),
        ("tags=Work,café ☕,Work", &["Work", "café ☕"]),
        ("tags=", &[]),
    ] {
        home.fake.advance_clock(1_000);
        let set = home.set(&[assignment]);
        assert!(set.ok, "{assignment}: {}", set.stderr);
        let sent = home.fake.take_write_commands();
        assert_eq!(sent.len(), 1, "{assignment}");
        assert_eq!(sent[0].args, json!({"id": "t-04", "labels": labels}));
        assert_eq!(shown_tags(&home), json!(labels));
        let after = home.fake.raw_item("u-alpha", "t-04").unwrap();
        let expected = json!({"labels": labels, "updated_at": after["updated_at"]});
        assert_eq!(after, with(before.clone(), expected), "{assignment}");
    }
}

#[test]
fn set_does_not_split_or_drop_a_label_the_list_cannot_name() {
    for odd in ["a, b", " padded", "padded "] {
        let home = labels_home(&[odd, "home"]);
        for assignment in ["tags=a, b, home, new", "tags=home"] {
            let refused = home.set(&[assignment]);
            assert!(!refused.ok, "{odd:?} {assignment}");
            assert!(
                refused.stderr.contains(&format!("has the tag {odd:?}")),
                "{}",
                refused.stderr
            );
        }
        assert!(home.fake.take_write_commands().is_empty());
        assert_eq!(shown_tags(&home), json!([odd, "home"]));

        let cleared = home.set(&["tags="]);
        assert!(cleared.ok, "{}", cleared.stderr);
        assert_eq!(shown_tags(&home), json!([]));
    }
}

#[test]
fn set_does_not_take_a_list_of_commas_for_an_empty_one() {
    let home = labels_home(&["home"]);
    for assignment in ["tags=,", "tags= , ,"] {
        let refused = home.set(&[assignment]);
        assert!(
            refused.stderr.contains("names no tag"),
            "{assignment}: {}",
            refused.stderr
        );
    }
    assert!(home.fake.take_write_commands().is_empty());
    assert_eq!(shown_tags(&home), json!(["home"]));
}

#[test]
fn set_refuses_labels_the_source_cannot_write_without_a_request() {
    let others = [
        WriteField::Title,
        WriteField::Description,
        WriteField::Priority,
    ];
    for fields in [&[][..], &others] {
        let home = FieldHome::new(fields);
        for assignment in ["tags=errand", "tags="] {
            let refused = home.set(&[assignment]);
            assert!(!refused.ok, "{fields:?}");
            assert!(
                refused
                    .stderr
                    .contains("does not support editing task tags")
                    || refused.stderr.contains("read-only"),
                "{}",
                refused.stderr
            );
        }
        assert!(home.fake.take_asked().is_empty());
    }
}

#[test]
fn set_refuses_labels_mixed_with_another_field_without_a_request() {
    let home = FieldHome::new(&WriteField::ALL);
    for mixed in [
        ["tags=errand", "title=Mixed"],
        ["body=Mixed", "tags=errand"],
        ["tags=", "priority=p1"],
        ["state=done", "tags=errand"],
    ] {
        let refused = home.set(&mixed);
        assert!(!refused.ok, "{mixed:?}");
        assert!(
            refused.stderr.contains("does not support"),
            "{}",
            refused.stderr
        );
    }
    assert!(home.fake.take_asked().is_empty());
}

#[test]
fn set_repeats_labels_whose_reply_was_lost_until_somebody_else_changes_them() {
    let home = labels_home(&["home"]);
    home.fake.lose_next_write_reply(false, false);
    assert!(!home.set(&["tags=home,errand"]).ok);
    let first = home.fake.take_write_commands();
    let again = home.set(&["tags=errand,home"]);
    assert!(again.ok, "{}", again.stderr);
    let second = home.fake.take_write_commands();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].raw_body, first[0].raw_body);
    assert_eq!(home.fake.apply_count("u-alpha", "t-04"), 1);

    home.fake.lose_next_write_reply(true, false);
    assert!(!home.set(&["tags="]).ok);
    home.fake.take_write_commands();
    home.fake.advance_clock(1_000);
    home.fake.set_item_labels("u-alpha", "t-04", &["theirs"]);
    let blocked = home.set(&["tags="]);
    assert!(
        blocked.stderr.contains("changed after an uncertain write"),
        "{}",
        blocked.stderr
    );
    assert!(home.fake.take_write_commands().is_empty());
    assert_eq!(shown_tags(&home), json!(["theirs"]));
}
