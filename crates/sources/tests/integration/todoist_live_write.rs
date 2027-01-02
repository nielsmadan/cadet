use cadet_core::{BackendError, Capability, PutOptions, Task, revision};
use cadet_sources::SourceAdapter;
use cadet_sources::fixture_adapter::mock_server::{MockFixtureServer, MockResponse};
use cadet_sources::todoist::TodoistAdapter;
use cadet_sources::todoist::fake::{FakeTodoist, START_MS, item, project, with};
use cadet_sources::todoist::live_write::{self, PhaseOutcome, RunOptions, Step};
use serde_json::json;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const TOKEN: &str = "synthetic-live-write-secret-token";
const TOKEN_ENV: &str = "CADET_TEST_LIVE_WRITE_TOKEN";

fn fake_with_projects() -> FakeTodoist {
    let fake = FakeTodoist::start(TOKEN, "u-alpha-secret");
    fake.set_full(
        "c1",
        json!({
            "projects": [
                with(project("p-shared", "Shared Team"), json!({"shared": true, "inbox_project": true})),
                with(project("p-is-shared", "Shared V1"), json!({"is_shared": true})),
                with(project("p-workspace", "Team Workspace"), json!({"workspace_id": 999})),
                project("p-collab", "Collab"),
                project("p-personal", "Personal"),
                project("p-inbox", "Inbox"),
            ],
            "sections": [],
            "items": [
                item("t-existing", "p-personal", "Existing personal task"),
                item("t-inbox", "p-inbox", "Existing inbox task"),
            ],
        }),
    );
    fake.set_collaborator_states(
        "u-alpha-secret",
        vec![json!({"project_id": "p-collab", "user_id": "u-other", "state": "active", "is_deleted": false})],
    );
    fake.set_inbox_project("p-inbox");
    fake
}

fn options_for(fake: &FakeTodoist) -> RunOptions {
    let clock = Arc::new(AtomicI64::new(START_MS));
    let clock_copy = Arc::clone(&clock);
    RunOptions {
        url: fake.url().to_string(),
        now: Arc::new(move || clock_copy.load(Ordering::SeqCst)),
        deadline: Instant::now() + Duration::from_secs(60),
        cleanup_reserve: live_write::CLEANUP_RESERVE,
        before_write_send: None,
        on_step: None,
    }
}

fn assert_no_leaks(text: &str) {
    for secret in [
        TOKEN,
        "u-alpha-secret",
        "p-inbox",
        "p-personal",
        "p-shared",
        "p-is-shared",
        "p-workspace",
        "p-collab",
        "Existing personal task",
        "Existing inbox task",
        "cadet-synth",
        "synth-1",
        "Bad item",
        "Item not found",
    ] {
        assert!(!text.contains(secret), "leaked `{secret}` in:\n{text}");
    }
}

fn run_in_child(test_name: &str, token: &str) {
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test_name, "--exact", "--ignored", "--nocapture"])
        .env(TOKEN_ENV, token)
        .env("CADET_TODOIST_TEST_TOKEN", "must-not-be-used")
        .output()
        .unwrap();
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "child failed: status={:?}\nstdout={}\nstderr={}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

#[test]
fn read_only_default_adapter_remains_unchanged() {
    let adapter = TodoistAdapter::default();
    let caps = adapter.descriptor().capabilities;
    assert!(!caps.supports(Capability::EditTitle));
    assert!(!caps.supports(Capability::Create));
    assert!(!caps.supports(Capability::Delete));
    assert!(!caps.any_write());
}

#[test]
fn fake_todoist_preserves_invalid_command_and_dedups_add_and_delete() {
    let fake = fake_with_projects();
    let agent = cadet_backend_remote::https_agent(fake.url());
    let send = |commands: serde_json::Value| -> serde_json::Value {
        let mut resp = agent
            .post(format!("{}/api/v1/sync", fake.url()))
            .header("Authorization", format!("Bearer {TOKEN}"))
            .send_form([("commands", commands.to_string().as_str())])
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        serde_json::from_str(&resp.body_mut().read_to_string().unwrap()).unwrap()
    };

    let unknown = send(json!([{
        "type": "item_magic",
        "uuid": "u-unknown",
        "args": {}
    }]));
    assert_eq!(
        unknown["sync_status"]["u-unknown"]["error_tag"],
        "INVALID_COMMAND"
    );

    let add_cmd = json!([{
        "type": "item_add",
        "temp_id": "tmp-1",
        "uuid": "u-add-1",
        "args": { "content": "One task", "project_id": "p-inbox" }
    }]);
    let first_add = send(add_cmd.clone());
    assert_eq!(first_add["sync_status"]["u-add-1"], "ok");
    let created_id = first_add["temp_id_mapping"]["tmp-1"]
        .as_str()
        .unwrap()
        .to_string();
    let second_add = send(add_cmd);
    assert_eq!(second_add["sync_status"]["u-add-1"], "ok");
    assert_eq!(second_add["temp_id_mapping"]["tmp-1"], created_id);
    assert_eq!(fake.apply_count("u-alpha-secret", &created_id), 1);

    let del_cmd = json!([{
        "type": "item_delete",
        "uuid": "u-del-1",
        "args": { "id": created_id }
    }]);
    let first_del = send(del_cmd.clone());
    assert_eq!(first_del["sync_status"]["u-del-1"], "ok");
    let second_del = send(del_cmd);
    assert_eq!(second_del["sync_status"]["u-del-1"], "ok");
    assert_eq!(fake.delete_count("u-alpha-secret", &created_id), 1);
}

#[test]
fn happy_path_and_cli_contract_work_end_to_end() {
    run_in_child("todoist_live_write::helper_happy_path_and_cli", TOKEN);
}

#[test]
#[ignore = "run by happy_path_and_cli_contract_work_end_to_end"]
fn helper_happy_path_and_cli() {
    if std::env::var(TOKEN_ENV).is_err() {
        return;
    }

    let missing_env_var = "CADET_TEST_UNSET_LIVE_WRITE_TOKEN";
    let bad_args = live_write::run_cli(
        Vec::<OsString>::new(),
        missing_env_var,
        RunOptions::live_default(),
    );
    assert_eq!(bad_args.code, 1);
    let extra_args = live_write::run_cli(
        [OsString::from("--write"), OsString::from("--extra")],
        missing_env_var,
        RunOptions::live_default(),
    );
    assert_eq!(extra_args.code, 1);
    let missing_token = live_write::run_cli(
        [OsString::from("--write")],
        missing_env_var,
        RunOptions::live_default(),
    );
    assert_eq!(missing_token.code, 2);

    let dir = live_write::create_private_home(START_MS).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();

    let fake = fake_with_projects();
    fake.set_completed_info(
        "u-alpha-secret",
        vec![
            json!({"project_id": "p-inbox", "archived_sections": 0, "completed_items": 2}),
            json!({"section_id": "s-1", "completed_items": 1}),
        ],
    );
    let outcome = live_write::run_cli([OsString::from("--write")], TOKEN_ENV, options_for(&fake));
    assert_eq!(outcome.code, 0, "stderr={}", outcome.stderr);
    assert!(outcome.stderr.is_empty(), "{}", outcome.stderr);
    let expected_stdout = "\
projects            6
active_before       2
active_after        2
unrelated_checked   2
unrelated_unchanged 2
created             1
edited              1
deleted             1
pending_journal     0
pending_outbox      0
create              ok
edit_title          ok
verify_preserved    ok
cleanup             ok
cleanup_verified    yes
unrelated_ok        yes
";
    assert_eq!(outcome.stdout, expected_stdout);
    assert_no_leaks(&outcome.stdout);
    assert_no_leaks(&outcome.stderr);

    let cmds = fake.take_write_commands();
    let types: Vec<&str> = cmds.iter().map(|c| c.command_type.as_str()).collect();
    assert_eq!(types, ["item_add", "item_update", "item_delete"]);
    assert_eq!(cmds[0].args["project_id"], "p-inbox");
    assert_eq!(cmds[0].args["priority"], 3);
    assert_eq!(cmds[0].args["auto_parse_labels"], false);
    assert_eq!(cmds[0].args["auto_reminder"], false);
    let mut update_keys: Vec<&str> = cmds[1]
        .args
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    update_keys.sort_unstable();
    assert_eq!(update_keys, ["content", "id"]);

    let remaining = fake.raw_items("u-alpha-secret");
    assert_eq!(remaining.len(), 2);
    assert!(
        remaining
            .iter()
            .any(|i| i["id"] == "t-existing" && i["content"] == "Existing personal task")
    );
    assert!(
        remaining
            .iter()
            .any(|i| i["id"] == "t-inbox" && i["content"] == "Existing inbox task")
    );

    let fail_fake = fake_with_projects();
    fail_fake.fail_next_write_status(json!({
        "error_tag": "INVALID_ARGUMENT_VALUE",
        "error_code": 21,
        "error": "Bad item",
        "http_code": 400
    }));
    let fail_outcome = live_write::run_cli(
        [OsString::from("--write")],
        TOKEN_ENV,
        options_for(&fail_fake),
    );
    assert_eq!(fail_outcome.code, 1);
    assert!(
        fail_outcome
            .stdout
            .contains("active_after        not_run\n")
    );
    assert_no_leaks(&fail_outcome.stdout);
    assert_no_leaks(&fail_outcome.stderr);

    let bad_token = "bad token value";
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "todoist_live_write::helper_invalid_token_cli",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(TOKEN_ENV, bad_token)
        .output()
        .unwrap();
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "{child:?}"
    );
}

#[test]
#[ignore = "run by happy_path_and_cli_contract_work_end_to_end"]
fn helper_invalid_token_cli() {
    if std::env::var(TOKEN_ENV).is_err() {
        return;
    }
    let outcome = live_write::run_cli(
        [OsString::from("--write")],
        TOKEN_ENV,
        RunOptions::live_default(),
    );
    assert_eq!(outcome.code, 1);
    assert!(!outcome.stderr.contains("bad token value"));
}

#[test]
fn create_refusal_and_ambiguous_outcomes_never_retry_or_delete() {
    run_in_child("todoist_live_write::helper_create_outcomes", TOKEN);
}

#[test]
#[ignore = "run by create_refusal_and_ambiguous_outcomes_never_retry_or_delete"]
fn helper_create_outcomes() {
    if std::env::var(TOKEN_ENV).is_err() {
        return;
    }

    type InjectCase = (&'static str, fn(&FakeTodoist), PhaseOutcome, usize);
    let cases: [InjectCase; 7] = [
        (
            "400 command error",
            |fake| {
                fake.fail_next_write_status(json!({
                    "error_tag": "INVALID_ARGUMENT_VALUE",
                    "error_code": 21,
                    "error": "Bad item",
                    "http_code": 400
                }))
            },
            PhaseOutcome::Refused,
            0,
        ),
        (
            "unexpected sync_status string",
            |fake| fake.fail_next_write_status(json!("maybe")),
            PhaseOutcome::Uncertain,
            0,
        ),
        (
            "lost reply unapplied",
            |fake| fake.lose_next_write_reply(false, false),
            PhaseOutcome::Uncertain,
            0,
        ),
        (
            "lost reply applied",
            |fake| fake.lose_next_write_reply(true, false),
            PhaseOutcome::Uncertain,
            1,
        ),
        (
            "omit sync_status",
            |fake| fake.omit_next_sync_status(),
            PhaseOutcome::Uncertain,
            0,
        ),
        (
            "omit temp_id_mapping",
            |fake| fake.omit_next_temp_id_mapping(),
            PhaseOutcome::Uncertain,
            1,
        ),
        (
            "blank temp_id_mapping",
            |fake| fake.blank_next_temp_id_mapping(),
            PhaseOutcome::Uncertain,
            1,
        ),
    ];

    for (label, inject, expected_outcome, expected_extra_items) in cases {
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_with_projects();
        inject(&fake);
        let report = live_write::run(dir.path(), TOKEN_ENV, &options_for(&fake)).unwrap();
        assert!(!report.is_ok(), "{label}: {report:?}");
        assert_eq!(report.create, expected_outcome, "{label}: {report:?}");
        assert_eq!(report.cleanup, PhaseOutcome::Skipped, "{label}: {report:?}");
        assert_eq!(report.active_after, None, "{label}");
        assert_no_leaks(&report.render());
        if let Some(err) = &report.error {
            assert_no_leaks(err);
        }
        let cmds = fake.take_write_commands();
        assert_eq!(
            cmds.len(),
            1,
            "{label}: expected single item_add, got {cmds:?}"
        );
        assert_eq!(cmds[0].command_type, "item_add", "{label}");
        assert_eq!(
            fake.raw_items("u-alpha-secret").len(),
            2 + expected_extra_items,
            "{label}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let fake = fake_with_projects();
    let mut opts = options_for(&fake);
    opts.deadline = Instant::now() - Duration::from_secs(1);
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok());
    assert!(fake.take_write_commands().is_empty());
}

#[test]
fn edit_uncertainty_and_refusal_preserve_journal_and_never_blind_retry() {
    run_in_child("todoist_live_write::helper_edit_outcomes", TOKEN);
}

#[test]
#[ignore = "run by edit_uncertainty_and_refusal_preserve_journal_and_never_blind_retry"]
fn helper_edit_outcomes() {
    if std::env::var(TOKEN_ENV).is_err() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(fake_with_projects());
    let fake_hook = Arc::clone(&fake);
    let mut opts = options_for(&fake);
    opts.on_step = Some(Arc::new(move |step| {
        if step == Step::AfterCreate {
            fake_hook.lose_next_write_reply(true, false);
        }
    }));
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.create, PhaseOutcome::Ok);
    assert_eq!(report.edit_title, PhaseOutcome::Uncertain);
    assert_eq!(report.verify_preserved, PhaseOutcome::Skipped);
    assert_eq!(report.pending_journal, 1);
    assert_eq!(report.cleanup, PhaseOutcome::Ok);
    assert!(report.cleanup_verified);
    assert_no_leaks(&report.render());
    if let Some(err) = &report.error {
        assert_no_leaks(err);
    }
    let types: Vec<String> = fake
        .take_write_commands()
        .into_iter()
        .map(|c| c.command_type)
        .collect();
    assert_eq!(types, ["item_add", "item_update", "item_delete"]);
    assert_eq!(fake.raw_items("u-alpha-secret").len(), 2);

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(fake_with_projects());
    let fake_hook = Arc::clone(&fake);
    let mut opts = options_for(&fake);
    opts.on_step = Some(Arc::new(move |step| {
        if step == Step::AfterCreate {
            fake_hook.fail_next_write_status(json!({
                "error_tag": "ITEM_NOT_FOUND",
                "error_code": 22,
                "error": "Item not found",
                "http_code": 400
            }));
        }
    }));
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.create, PhaseOutcome::Ok);
    assert_eq!(report.edit_title, PhaseOutcome::Refused);
    assert_eq!(report.verify_preserved, PhaseOutcome::Skipped);
    assert_eq!(report.pending_journal, 0);
    assert_eq!(report.cleanup, PhaseOutcome::Ok);
    assert!(report.cleanup_verified);
    assert_no_leaks(&report.render());
    if let Some(err) = &report.error {
        assert_no_leaks(err);
    }
    assert_eq!(fake.raw_items("u-alpha-secret").len(), 2);
}

#[test]
fn cleanup_refuses_on_child_completed_child_marker_loss_missing_id_or_account_swap() {
    run_in_child("todoist_live_write::helper_cleanup_refusals", TOKEN);
}

#[test]
#[ignore = "run by cleanup_refuses_on_child_completed_child_marker_loss_missing_id_or_account_swap"]
fn helper_cleanup_refusals() {
    if std::env::var(TOKEN_ENV).is_err() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(fake_with_projects());
    let fake_hook = Arc::clone(&fake);
    let mut opts = options_for(&fake);
    opts.on_step = Some(Arc::new(move |step| {
        if step == Step::BeforeDelete {
            fake_hook.add_raw_item(
                "u-alpha-secret",
                with(
                    item("t-unrelated-child", "p-inbox", "Unrelated subtask"),
                    json!({"parent_id": "synth-1"}),
                ),
            );
        }
    }));
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.cleanup, PhaseOutcome::Refused);
    assert!(!report.cleanup_verified);
    assert_eq!(report.deleted, 0);
    assert_eq!(report.active_after, None);
    assert_no_leaks(&report.render());
    if let Some(err) = &report.error {
        assert_no_leaks(err);
    }
    assert!(
        fake.raw_item("u-alpha-secret", "t-unrelated-child")
            .is_some()
    );
    assert!(
        fake.take_write_commands()
            .iter()
            .all(|cmd| cmd.command_type != "item_delete")
    );

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(fake_with_projects());
    let fake_hook = Arc::clone(&fake);
    let mut opts = options_for(&fake);
    opts.on_step = Some(Arc::new(move |step| {
        if step == Step::BeforeDelete {
            fake_hook.set_completed_info(
                "u-alpha-secret",
                vec![json!({"item_id": "synth-1", "completed_items": 1})],
            );
        }
    }));
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.cleanup, PhaseOutcome::Refused);
    assert!(!report.cleanup_verified);
    assert_eq!(report.deleted, 0);
    assert!(
        fake.take_write_commands()
            .iter()
            .all(|cmd| cmd.command_type != "item_delete")
    );

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(fake_with_projects());
    let fake_hook = Arc::clone(&fake);
    let mut opts = options_for(&fake);
    opts.on_step = Some(Arc::new(move |step| {
        if step == Step::BeforeDelete {
            fake_hook.set_item_content("u-alpha-secret", "synth-1", "User renamed fixture");
        }
    }));
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.cleanup, PhaseOutcome::Refused);
    assert!(!report.cleanup_verified);
    assert!(fake.raw_item("u-alpha-secret", "synth-1").is_some());
    assert!(
        fake.take_write_commands()
            .iter()
            .all(|cmd| cmd.command_type != "item_delete")
    );

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(fake_with_projects());
    let fake_hook = Arc::clone(&fake);
    let mut opts = options_for(&fake);
    opts.on_step = Some(Arc::new(move |step| {
        if step == Step::BeforeDelete {
            let synth = fake_hook.raw_item("u-alpha-secret", "synth-1").unwrap();
            let lookalike = with(synth, json!({"id": "t-lookalike"}));
            fake_hook.remove_raw_item("u-alpha-secret", "synth-1");
            fake_hook.add_raw_item("u-alpha-secret", lookalike);
        }
    }));
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.cleanup, PhaseOutcome::Uncertain);
    assert!(!report.cleanup_verified);
    assert!(fake.raw_item("u-alpha-secret", "t-lookalike").is_some());
    assert!(
        fake.take_write_commands()
            .iter()
            .all(|cmd| cmd.command_type != "item_delete")
    );

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(fake_with_projects());
    let fake_hook = Arc::clone(&fake);
    let mut opts = options_for(&fake);
    opts.on_step = Some(Arc::new(move |step| {
        if step == Step::BeforeDelete {
            fake_hook.answer_as("u-beta");
        }
    }));
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.cleanup, PhaseOutcome::Refused);
    assert!(!report.cleanup_verified);
    assert!(
        fake.take_write_commands()
            .iter()
            .all(|cmd| cmd.command_type != "item_delete")
    );
}

#[test]
fn cleanup_failure_uncertainty_and_unrelated_mutation_exit_failed() {
    run_in_child("todoist_live_write::helper_cleanup_and_unrelated", TOKEN);
}

#[test]
#[ignore = "run by cleanup_failure_uncertainty_and_unrelated_mutation_exit_failed"]
fn helper_cleanup_and_unrelated() {
    if std::env::var(TOKEN_ENV).is_err() {
        return;
    }

    type CleanupCase = (&'static str, fn(&FakeTodoist), PhaseOutcome);
    let cases: [CleanupCase; 4] = [
        (
            "delete 400",
            |fake| {
                fake.fail_next_write_status(json!({
                    "error_tag": "ITEM_NOT_FOUND",
                    "error_code": 22,
                    "error": "Item not found",
                    "http_code": 400
                }))
            },
            PhaseOutcome::Refused,
        ),
        (
            "delete lost reply unapplied",
            |fake| fake.lose_next_write_reply(false, false),
            PhaseOutcome::Uncertain,
        ),
        (
            "delete lost reply applied",
            |fake| fake.lose_next_write_reply(true, false),
            PhaseOutcome::Uncertain,
        ),
        (
            "delete omit sync_status",
            |fake| fake.omit_next_sync_status(),
            PhaseOutcome::Uncertain,
        ),
    ];

    for (label, inject, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(fake_with_projects());
        let fake_hook = Arc::clone(&fake);
        let mut opts = options_for(&fake);
        opts.on_step = Some(Arc::new(move |step| {
            if step == Step::BeforeDelete {
                inject(&fake_hook);
            }
        }));
        let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
        assert!(!report.is_ok(), "{label}: {report:?}");
        assert_eq!(report.cleanup, expected, "{label}: {report:?}");
        assert!(!report.cleanup_verified, "{label}: {report:?}");
        assert_eq!(report.deleted, 0, "{label}");
        assert_eq!(report.active_after, None, "{label}");
        assert_no_leaks(&report.render());
        if let Some(err) = &report.error {
            assert_no_leaks(err);
        }
        let deletes: Vec<_> = fake
            .take_write_commands()
            .into_iter()
            .filter(|cmd| cmd.command_type == "item_delete")
            .collect();
        assert_eq!(deletes.len(), 1, "{label}: expected single delete attempt");
    }

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(fake_with_projects());
    let fake_hook = Arc::clone(&fake);
    let mut opts = options_for(&fake);
    opts.on_step = Some(Arc::new(move |step| {
        if step == Step::AfterEdit {
            fake_hook.set_item_content("u-alpha-secret", "t-existing", "Changed externally");
        }
    }));
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.cleanup, PhaseOutcome::Ok);
    assert!(report.cleanup_verified);
    assert!(!report.unrelated_ok);
    assert_no_leaks(&report.render());
}

#[test]
fn mock_server_covers_existing_id_post_create_cleanup_follow_full_sync_and_ghost_delete() {
    run_in_child("todoist_live_write::helper_mock_edge_cases", TOKEN);
}

#[test]
#[ignore = "run by mock_server_covers_existing_id_post_create_cleanup_follow_full_sync_and_ghost_delete"]
fn helper_mock_edge_cases() {
    if std::env::var(TOKEN_ENV).is_err() {
        return;
    }

    let command_count = Arc::new(AtomicUsize::new(0));
    let count_copy = Arc::clone(&command_count);
    let server = MockFixtureServer::start_at("127.0.0.1:0", move |request| {
        if request.path == "/api/v1/user" {
            return MockResponse::json(&json!({"id": "u-alpha", "inbox_project_id": "p-inbox"}));
        }
        if request.body.contains("commands=") {
            count_copy.fetch_add(1, Ordering::SeqCst);
            let parsed = decode_commands(&request.body);
            let uuid = parsed[0]["uuid"].as_str().unwrap();
            let temp_id = parsed[0]["temp_id"].as_str().unwrap();
            return MockResponse::json(&json!({
                "sync_token": "c2",
                "full_sync": false,
                "sync_status": { uuid: "ok" },
                "temp_id_mapping": { temp_id: "t-existing" }
            }));
        }
        let full = is_full_sync(&request.body);
        MockResponse::json(&json!({
            "sync_token": "c1",
            "full_sync": full,
            "user": {"id": "u-alpha"},
            "projects": [project("p-inbox", "Inbox")],
            "sections": [],
            "items": [item("t-existing", "p-inbox", "Existing task")]
        }))
    });
    let dir = tempfile::tempdir().unwrap();
    let opts = RunOptions {
        url: server.url.clone(),
        now: Arc::new(|| START_MS),
        deadline: Instant::now() + Duration::from_secs(30),
        cleanup_reserve: live_write::CLEANUP_RESERVE,
        before_write_send: None,
        on_step: None,
    };
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.create, PhaseOutcome::Uncertain);
    assert_eq!(report.cleanup, PhaseOutcome::Skipped);
    assert_eq!(command_count.load(Ordering::SeqCst), 1);

    let created_item = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
    let created_for_srv = Arc::clone(&created_item);
    let ops = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let ops_for_srv = Arc::clone(&ops);
    let server = MockFixtureServer::start_at("127.0.0.1:0", move |request| {
        if request.path == "/api/v1/user" {
            return MockResponse::json(&json!({"id": "u-alpha", "inbox_project_id": "p-inbox"}));
        }
        if request.body.contains("commands=") {
            let parsed = decode_commands(&request.body);
            let cmd_type = parsed[0]["type"].as_str().unwrap().to_string();
            let uuid = parsed[0]["uuid"].as_str().unwrap();
            ops_for_srv.lock().unwrap().push(cmd_type.clone());
            if cmd_type == "item_add" {
                let temp_id = parsed[0]["temp_id"].as_str().unwrap();
                let args = &parsed[0]["args"];
                *created_for_srv.lock().unwrap() = Some(json!({
                    "id": "synth-new",
                    "project_id": args["project_id"],
                    "content": args["content"],
                    "description": args["description"],
                    "priority": 1,
                    "due": null,
                    "labels": [],
                    "checked": false,
                    "is_deleted": false,
                    "added_at": "2026-03-01T08:00:00.000000Z",
                    "updated_at": "2026-03-01T08:00:00.000000Z",
                }));
                return MockResponse::json(&json!({
                    "sync_token": "c2",
                    "full_sync": false,
                    "sync_status": { uuid: "ok" },
                    "temp_id_mapping": { temp_id: "synth-new" }
                }));
            }
            if cmd_type == "item_delete" {
                *created_for_srv.lock().unwrap() = None;
                return MockResponse::json(&json!({
                    "sync_token": "c3",
                    "full_sync": false,
                    "sync_status": { uuid: "ok" }
                }));
            }
        }
        let mut items = vec![item("t-existing", "p-inbox", "Existing task")];
        if let Some(created) = created_for_srv.lock().unwrap().clone() {
            items.push(created);
        }
        MockResponse::json(&json!({
            "sync_token": "c1",
            "full_sync": true,
            "user": {"id": "u-alpha"},
            "projects": [project("p-inbox", "Inbox")],
            "sections": [],
            "items": items
        }))
    });
    let dir = tempfile::tempdir().unwrap();
    let opts = RunOptions {
        url: server.url.clone(),
        now: Arc::new(|| START_MS),
        deadline: Instant::now() + Duration::from_secs(30),
        cleanup_reserve: live_write::CLEANUP_RESERVE,
        before_write_send: None,
        on_step: None,
    };
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.create, PhaseOutcome::Failed);
    assert_eq!(report.edit_title, PhaseOutcome::Skipped);
    assert_eq!(report.verify_preserved, PhaseOutcome::Skipped);
    assert_eq!(report.cleanup, PhaseOutcome::Ok);
    assert!(report.cleanup_verified);
    assert_eq!(*ops.lock().unwrap(), vec!["item_add", "item_delete"]);

    let ghost_server = MockFixtureServer::start_at("127.0.0.1:0", move |request| {
        if request.path == "/api/v1/user" {
            return MockResponse::json(&json!({"id": "u-alpha", "inbox_project_id": "p-inbox"}));
        }
        if request.body.contains("commands=") {
            let parsed = decode_commands(&request.body);
            let cmd_type = parsed[0]["type"].as_str().unwrap();
            let uuid = parsed[0]["uuid"].as_str().unwrap();
            if cmd_type == "item_add" {
                let temp_id = parsed[0]["temp_id"].as_str().unwrap();
                return MockResponse::json(&json!({
                    "sync_token": "c2",
                    "full_sync": false,
                    "sync_status": { uuid: "ok" },
                    "temp_id_mapping": { temp_id: "synth-ghost" }
                }));
            }
            return MockResponse::json(&json!({
                "sync_token": "c3",
                "full_sync": false,
                "sync_status": { uuid: "ok" }
            }));
        }
        let full = is_full_sync(&request.body);
        MockResponse::json(&json!({
            "sync_token": "c1",
            "full_sync": full,
            "user": {"id": "u-alpha"},
            "projects": [project("p-inbox", "Inbox")],
            "sections": [],
            "items": [item("t-existing", "p-inbox", "Existing task")]
        }))
    });
    let dir = tempfile::tempdir().unwrap();
    let opts = RunOptions {
        url: ghost_server.url.clone(),
        now: Arc::new(|| START_MS),
        deadline: Instant::now() + Duration::from_secs(30),
        cleanup_reserve: live_write::CLEANUP_RESERVE,
        before_write_send: None,
        on_step: None,
    };
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.create, PhaseOutcome::Uncertain);
    assert_eq!(report.cleanup, PhaseOutcome::Uncertain);
    assert!(!report.cleanup_verified);
    assert_eq!(report.deleted, 0);

    let stuck_item = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
    let stuck_for_srv = Arc::clone(&stuck_item);
    let stuck_server = MockFixtureServer::start_at("127.0.0.1:0", move |request| {
        if request.path == "/api/v1/user" {
            return MockResponse::json(&json!({"id": "u-alpha", "inbox_project_id": "p-inbox"}));
        }
        if request.body.contains("commands=") {
            let parsed = decode_commands(&request.body);
            let cmd_type = parsed[0]["type"].as_str().unwrap();
            let uuid = parsed[0]["uuid"].as_str().unwrap();
            let args = &parsed[0]["args"];
            if cmd_type == "item_add" {
                let temp_id = parsed[0]["temp_id"].as_str().unwrap();
                *stuck_for_srv.lock().unwrap() = Some(json!({
                    "id": "synth-stuck",
                    "project_id": args["project_id"],
                    "content": args["content"],
                    "description": args["description"],
                    "priority": 3,
                    "due": { "date": "2030-01-15", "timezone": null, "is_recurring": false },
                    "labels": [],
                    "checked": false,
                    "is_deleted": false,
                    "added_at": "2026-03-01T08:00:00.000000Z",
                    "updated_at": "2026-03-01T08:00:00.000000Z",
                }));
                return MockResponse::json(&json!({
                    "sync_token": "c2",
                    "full_sync": false,
                    "sync_status": { uuid: "ok" },
                    "temp_id_mapping": { temp_id: "synth-stuck" }
                }));
            }
            if cmd_type == "item_update"
                && let Some(cur) = stuck_for_srv.lock().unwrap().as_mut()
            {
                cur["content"] = args["content"].clone();
            }
            return MockResponse::json(&json!({
                "sync_token": "c3",
                "full_sync": false,
                "sync_status": { uuid: "ok" }
            }));
        }
        let mut items = vec![item("t-existing", "p-inbox", "Existing task")];
        if let Some(stuck) = stuck_for_srv.lock().unwrap().clone() {
            items.push(stuck);
        }
        let full = is_full_sync(&request.body);
        MockResponse::json(&json!({
            "sync_token": "c1",
            "full_sync": full,
            "user": {"id": "u-alpha"},
            "projects": [project("p-inbox", "Inbox")],
            "sections": [],
            "items": items
        }))
    });
    let dir = tempfile::tempdir().unwrap();
    let opts = RunOptions {
        url: stuck_server.url.clone(),
        now: Arc::new(|| START_MS),
        deadline: Instant::now() + Duration::from_secs(30),
        cleanup_reserve: live_write::CLEANUP_RESERVE,
        before_write_send: None,
        on_step: None,
    };
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.cleanup, PhaseOutcome::Failed);
    assert!(!report.cleanup_verified);
    assert_eq!(report.deleted, 0);
    assert_eq!(report.active_after, None);
}

fn is_full_sync(body: &str) -> bool {
    body.contains("sync_token=*") || body.contains("sync_token=%2A")
}

fn decode_commands(body: &str) -> serde_json::Value {
    let form = body
        .split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == "commands")
        .map(|(_, v)| v)
        .unwrap();
    serde_json::from_str(&form_urlencoded_decode(form)).unwrap()
}

fn form_urlencoded_decode(raw: &str) -> String {
    let mut bytes = Vec::with_capacity(raw.len());
    let mut rest = raw.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let hex = (first == b'%')
            .then(|| tail.get(..2))
            .flatten()
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        match hex {
            Some(byte) => {
                bytes.push(byte);
                rest = &tail[2..];
            }
            None => {
                bytes.push(if first == b'+' { b' ' } else { first });
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[test]
fn non_title_write_on_readonly_adapter_still_returns_unsupported() {
    let fake = fake_with_projects();
    let adapter = fake.adapters();
    let dir = tempfile::tempdir().unwrap();
    let mut reg = cadet_registry::Registry::load_from(dir.path().to_path_buf()).unwrap();
    let config = cadet_registry::SourceConfig {
        kind: "todoist".into(),
        url: Some(fake.url().into()),
        account: Some("u-alpha-secret".into()),
        projects: None,
        exclude: Vec::new(),
        token_env: None,
        renames: Default::default(),
    };
    reg.update(|reg| reg.put_source("todo", &config, true))
        .unwrap();
    cadet_sources::credentials::save_source_token_for_binding(
        dir.path(),
        "todo",
        "todoist",
        fake.url(),
        Some("u-alpha-secret"),
        TOKEN,
    )
    .unwrap();
    let reg = cadet_registry::Registry::load_from(dir.path().to_path_buf()).unwrap();
    cadet_sources::refresh_source_with_adapters(&reg, "todo", START_MS, &adapter, &|_| {}).unwrap();
    let project = reg.source_project("todo", "p-inbox").unwrap();
    let opened = cadet_sources::open_remote_with_adapters(&reg, &project, &adapter).unwrap();
    let task = cadet_store_sqlite::SqliteIndex::open(&reg.index_path())
        .unwrap()
        .list_cached_tasks("todo/p-inbox")
        .unwrap()
        .remove(0);
    let rev = revision(&task);
    let edited = Task {
        body: "edited body".into(),
        ..task
    };
    let err = opened
        .backend
        .put(edited, Some(rev), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::Unsupported { .. }), "{err:?}");
}

fn matching_private_dirs(now_ms: i64) -> Vec<std::path::PathBuf> {
    let prefix = format!("cadet-todoist-write-{}-{now_ms}-", std::process::id());
    std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
        })
        .collect()
}

fn recording_mock_server(events: Arc<std::sync::Mutex<Vec<&'static str>>>) -> MockFixtureServer {
    let created_item = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
    MockFixtureServer::start_at("127.0.0.1:0", move |request| {
        if request.path == "/api/v1/user" {
            return MockResponse::json(&json!({"id": "u-alpha", "inbox_project_id": "p-inbox"}));
        }
        if request.body.contains("commands=") {
            let parsed = decode_commands(&request.body);
            let cmd_type = parsed[0]["type"].as_str().unwrap();
            let uuid = parsed[0]["uuid"].as_str().unwrap();
            let args = &parsed[0]["args"];
            match cmd_type {
                "item_add" => {
                    events.lock().unwrap().push("http:item_add");
                    let temp_id = parsed[0]["temp_id"].as_str().unwrap();
                    *created_item.lock().unwrap() = Some(json!({
                        "id": "synth-timed",
                        "project_id": args["project_id"],
                        "content": args["content"],
                        "description": args["description"],
                        "priority": 3,
                        "due": { "date": "2030-01-15", "timezone": null, "is_recurring": false },
                        "labels": [],
                        "checked": false,
                        "is_deleted": false,
                        "added_at": "2026-03-01T08:00:00.000000Z",
                        "updated_at": "2026-03-01T08:00:00.000000Z",
                    }));
                    return MockResponse::json(&json!({
                        "sync_token": "c2",
                        "full_sync": false,
                        "sync_status": { uuid: "ok" },
                        "temp_id_mapping": { temp_id: "synth-timed" }
                    }));
                }
                "item_update" => {
                    events.lock().unwrap().push("http:item_update");
                    if let Some(cur) = created_item.lock().unwrap().as_mut() {
                        cur["content"] = args["content"].clone();
                    }
                    return MockResponse::json(&json!({
                        "sync_token": "c3",
                        "full_sync": false,
                        "sync_status": { uuid: "ok" }
                    }));
                }
                "item_delete" => {
                    events.lock().unwrap().push("http:item_delete");
                    *created_item.lock().unwrap() = None;
                    return MockResponse::json(&json!({
                        "sync_token": "c4",
                        "full_sync": false,
                        "sync_status": { uuid: "ok" }
                    }));
                }
                other => panic!("unexpected command {other}"),
            }
        }
        let mut items = vec![item("t-existing", "p-inbox", "Existing task")];
        if let Some(created) = created_item.lock().unwrap().clone() {
            items.push(created);
        }
        MockResponse::json(&json!({
            "sync_token": "c1",
            "full_sync": is_full_sync(&request.body),
            "user": {"id": "u-alpha"},
            "projects": [project("p-inbox", "Inbox")],
            "sections": [],
            "items": items
        }))
    })
}

#[test]
fn timeout_and_reserved_window_keep_ordering_and_clean_private_dir() {
    run_in_child(
        "todoist_live_write::helper_timeout_and_reserved_window",
        TOKEN,
    );
}

#[test]
#[ignore = "run by timeout_and_reserved_window_keep_ordering_and_clean_private_dir"]
fn helper_timeout_and_reserved_window() {
    if std::env::var(TOKEN_ENV).is_err() {
        return;
    }

    let events = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
    let server = recording_mock_server(Arc::clone(&events));
    let now_ms = START_MS + 1001;
    let start = Instant::now();
    let overall_deadline = start + Duration::from_secs(8);
    let reserve = Duration::from_secs(5);
    let phase_deadline = overall_deadline - reserve;
    let hook_events = Arc::clone(&events);
    let step_events = Arc::clone(&events);
    let opts = RunOptions {
        url: server.url.clone(),
        now: Arc::new(move || now_ms),
        deadline: overall_deadline,
        cleanup_reserve: reserve,
        before_write_send: Some(Arc::new(move || {
            assert_eq!(matching_private_dirs(now_ms).len(), 1);
            hook_events.lock().unwrap().push("before_write_send_enter");
            let wait_until = phase_deadline + Duration::from_millis(150);
            if let Some(remaining) = wait_until.checked_duration_since(Instant::now()) {
                std::thread::sleep(remaining);
            }
            hook_events.lock().unwrap().push("before_write_send_exit");
        })),
        on_step: Some(Arc::new(move |step| {
            let label = match step {
                Step::AfterEdit => "after_edit",
                Step::BeforeDelete => "before_delete",
                _ => return,
            };
            step_events.lock().unwrap().push(label);
        })),
    };
    let outcome = live_write::run_cli([OsString::from("--write")], TOKEN_ENV, opts);
    events.lock().unwrap().push("cli_returned");
    let snapshot = events.lock().unwrap().clone();
    assert_eq!(
        snapshot,
        [
            "http:item_add",
            "before_write_send_enter",
            "before_write_send_exit",
            "http:item_update",
            "after_edit",
            "before_delete",
            "http:item_delete",
            "cli_returned",
        ]
    );
    assert_eq!(outcome.code, 1, "stderr={}", outcome.stderr);
    assert!(outcome.stdout.contains("edit_title          ok\n"));
    assert!(outcome.stdout.contains("verify_preserved    uncertain\n"));
    assert!(outcome.stdout.contains("cleanup             ok\n"));
    assert!(outcome.stdout.contains("cleanup_verified    yes\n"));
    assert_no_leaks(&outcome.stdout);
    assert_no_leaks(&outcome.stderr);
    assert!(matching_private_dirs(now_ms).is_empty());
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(*events.lock().unwrap(), snapshot);
    assert!(matching_private_dirs(now_ms).is_empty());

    let events = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
    let server = recording_mock_server(Arc::clone(&events));
    let now_ms = START_MS + 1002;
    let overall_deadline = Instant::now() + Duration::from_secs(3);
    let hook_events = Arc::clone(&events);
    let step_events = Arc::clone(&events);
    let opts = RunOptions {
        url: server.url.clone(),
        now: Arc::new(move || now_ms),
        deadline: overall_deadline,
        cleanup_reserve: Duration::ZERO,
        before_write_send: Some(Arc::new(move || {
            assert_eq!(matching_private_dirs(now_ms).len(), 1);
            hook_events.lock().unwrap().push("before_write_send_enter");
            let wait_until = overall_deadline + Duration::from_millis(150);
            if let Some(remaining) = wait_until.checked_duration_since(Instant::now()) {
                std::thread::sleep(remaining);
            }
            hook_events.lock().unwrap().push("before_write_send_exit");
        })),
        on_step: Some(Arc::new(move |step| {
            let label = match step {
                Step::AfterEdit => "after_edit",
                Step::BeforeDelete => "before_delete",
                _ => return,
            };
            step_events.lock().unwrap().push(label);
        })),
    };
    let outcome = live_write::run_cli([OsString::from("--write")], TOKEN_ENV, opts);
    events.lock().unwrap().push("cli_returned");
    let snapshot = events.lock().unwrap().clone();
    assert_eq!(
        snapshot,
        [
            "http:item_add",
            "before_write_send_enter",
            "before_write_send_exit",
            "http:item_update",
            "after_edit",
            "before_delete",
            "cli_returned",
        ]
    );
    assert_eq!(outcome.code, 1, "stderr={}", outcome.stderr);
    assert!(outcome.stdout.contains("edit_title          ok\n"));
    assert!(outcome.stdout.contains("verify_preserved    uncertain\n"));
    assert!(outcome.stdout.contains("cleanup             uncertain\n"));
    assert!(outcome.stdout.contains("cleanup_verified    no\n"));
    assert!(outcome.stdout.contains("deleted             0\n"));
    assert!(outcome.stdout.contains("active_after        not_run\n"));
    assert_no_leaks(&outcome.stdout);
    assert_no_leaks(&outcome.stderr);
    assert!(matching_private_dirs(now_ms).is_empty());
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(*events.lock().unwrap(), snapshot);
    assert!(matching_private_dirs(now_ms).is_empty());
}

#[test]
fn project_eligibility_changes_and_ambiguous_completed_info_refuse() {
    run_in_child(
        "todoist_live_write::helper_project_eligibility_and_completed_info",
        TOKEN,
    );
}

#[test]
#[ignore = "run by project_eligibility_changes_and_ambiguous_completed_info_refuse"]
fn helper_project_eligibility_and_completed_info() {
    if std::env::var(TOKEN_ENV).is_err() {
        return;
    }

    let make_project_server =
        |mutate: Arc<std::sync::atomic::AtomicBool>,
         mode: &'static str,
         ops: Arc<std::sync::Mutex<Vec<String>>>| {
            let created_item = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
            let mutate_on_add = mode == "pre_edit_shared";
            MockFixtureServer::start_at("127.0.0.1:0", move |request| {
                if request.path == "/api/v1/user" {
                    return MockResponse::json(
                        &json!({"id": "u-alpha", "inbox_project_id": "p-inbox"}),
                    );
                }
                if request.body.contains("commands=") {
                    let parsed = decode_commands(&request.body);
                    let cmd_type = parsed[0]["type"].as_str().unwrap().to_string();
                    let uuid = parsed[0]["uuid"].as_str().unwrap();
                    let args = &parsed[0]["args"];
                    ops.lock().unwrap().push(cmd_type.clone());
                    if cmd_type == "item_add" {
                        let temp_id = parsed[0]["temp_id"].as_str().unwrap();
                        *created_item.lock().unwrap() = Some(json!({
                            "id": "synth-elig",
                            "project_id": args["project_id"],
                            "content": args["content"],
                            "description": args["description"],
                            "priority": 3,
                            "due": { "date": "2030-01-15", "timezone": null, "is_recurring": false },
                            "labels": [],
                            "checked": false,
                            "is_deleted": false,
                            "added_at": "2026-03-01T08:00:00.000000Z",
                            "updated_at": "2026-03-01T08:00:00.000000Z",
                        }));
                        if mutate_on_add {
                            mutate.store(true, Ordering::SeqCst);
                        }
                        return MockResponse::json(&json!({
                            "sync_token": "c2",
                            "full_sync": false,
                            "sync_status": { uuid: "ok" },
                            "temp_id_mapping": { temp_id: "synth-elig" }
                        }));
                    }
                    if cmd_type == "item_update"
                        && let Some(cur) = created_item.lock().unwrap().as_mut()
                    {
                        cur["content"] = args["content"].clone();
                    }
                    return MockResponse::json(&json!({
                        "sync_token": "c3",
                        "full_sync": false,
                        "sync_status": { uuid: "ok" }
                    }));
                }
                let mutated = mutate.load(Ordering::SeqCst);
                let projects = if mutated {
                    match mode {
                        "disappeared" => vec![],
                        "pre_edit_shared" | "shared" => {
                            vec![with(project("p-inbox", "Inbox"), json!({"shared": true}))]
                        }
                        "is_shared" => {
                            vec![with(
                                project("p-inbox", "Inbox"),
                                json!({"is_shared": true}),
                            )]
                        }
                        "workspace_id" => vec![with(
                            project("p-inbox", "Inbox"),
                            json!({"workspace_id": "ws-team"}),
                        )],
                        "archived" => vec![with(
                            project("p-inbox", "Inbox"),
                            json!({"is_archived": true}),
                        )],
                        "frozen" => {
                            vec![with(
                                project("p-inbox", "Inbox"),
                                json!({"is_frozen": true}),
                            )]
                        }
                        _ => vec![project("p-inbox", "Inbox")],
                    }
                } else {
                    vec![project("p-inbox", "Inbox")]
                };
                let collaborator_states = if mutated && mode == "collaborator" {
                    vec![json!({
                        "project_id": "p-inbox",
                        "user_id": "u-other",
                        "state": "active",
                        "is_deleted": false
                    })]
                } else {
                    vec![]
                };
                let mut items = vec![item("t-existing", "p-inbox", "Existing task")];
                if let Some(created) = created_item.lock().unwrap().clone() {
                    items.push(created);
                }
                MockResponse::json(&json!({
                    "sync_token": "c1",
                    "full_sync": is_full_sync(&request.body),
                    "user": {"id": "u-alpha"},
                    "projects": projects,
                    "sections": [],
                    "items": items,
                    "collaborator_states": collaborator_states,
                }))
            })
        };

    let dir = tempfile::tempdir().unwrap();
    let ops = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let server = make_project_server(
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        "pre_edit_shared",
        Arc::clone(&ops),
    );
    let opts = RunOptions {
        url: server.url.clone(),
        now: Arc::new(|| START_MS),
        deadline: Instant::now() + Duration::from_secs(30),
        cleanup_reserve: live_write::CLEANUP_RESERVE,
        before_write_send: None,
        on_step: None,
    };
    let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
    assert!(!report.is_ok(), "{report:?}");
    assert_eq!(report.create, PhaseOutcome::Ok);
    assert_eq!(report.edit_title, PhaseOutcome::Refused);
    assert_eq!(report.verify_preserved, PhaseOutcome::Skipped);
    assert_eq!(report.cleanup, PhaseOutcome::Refused);
    assert!(!report.cleanup_verified);
    assert_eq!(report.deleted, 0);
    assert_eq!(*ops.lock().unwrap(), vec!["item_add"]);
    assert_no_leaks(&report.render());
    if let Some(err) = &report.error {
        assert_no_leaks(err);
    }

    for mode in [
        "disappeared",
        "shared",
        "is_shared",
        "workspace_id",
        "collaborator",
        "archived",
        "frozen",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mutate = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ops = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let server = make_project_server(Arc::clone(&mutate), mode, Arc::clone(&ops));
        let opts = RunOptions {
            url: server.url.clone(),
            now: Arc::new(|| START_MS),
            deadline: Instant::now() + Duration::from_secs(30),
            cleanup_reserve: live_write::CLEANUP_RESERVE,
            before_write_send: None,
            on_step: Some(Arc::new(move |step| {
                if step == Step::BeforeDelete {
                    mutate.store(true, Ordering::SeqCst);
                }
            })),
        };
        let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
        assert!(!report.is_ok(), "{mode}: {report:?}");
        assert_eq!(report.create, PhaseOutcome::Ok, "{mode}");
        assert_eq!(report.edit_title, PhaseOutcome::Ok, "{mode}");
        assert_eq!(report.cleanup, PhaseOutcome::Refused, "{mode}: {report:?}");
        assert!(!report.cleanup_verified, "{mode}");
        assert_eq!(report.deleted, 0, "{mode}");
        assert_eq!(report.active_after, None, "{mode}");
        assert_eq!(
            *ops.lock().unwrap(),
            vec!["item_add", "item_update"],
            "{mode}"
        );
        assert_no_leaks(&report.render());
        if let Some(err) = &report.error {
            assert_no_leaks(err);
        }
    }

    let completed_cases = [
        (
            "missing completed_items",
            json!({"item_id": "synth-1"}),
            PhaseOutcome::Refused,
        ),
        (
            "null completed_items",
            json!({"item_id": "synth-1", "completed_items": null}),
            PhaseOutcome::Refused,
        ),
        (
            "string completed_items",
            json!({"item_id": "synth-1", "completed_items": "bad"}),
            PhaseOutcome::Refused,
        ),
        (
            "negative completed_items",
            json!({"item_id": "synth-1", "completed_items": -1}),
            PhaseOutcome::Refused,
        ),
        (
            "missing item_id",
            json!({"completed_items": 1}),
            PhaseOutcome::Uncertain,
        ),
    ];
    for (label, entry, expected) in completed_cases {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(fake_with_projects());
        let fake_hook = Arc::clone(&fake);
        let mut opts = options_for(&fake);
        opts.on_step = Some(Arc::new(move |step| {
            if step == Step::BeforeDelete {
                fake_hook.set_completed_info("u-alpha-secret", vec![entry.clone()]);
            }
        }));
        let report = live_write::run(dir.path(), TOKEN_ENV, &opts).unwrap();
        assert!(!report.is_ok(), "{label}: {report:?}");
        assert_eq!(report.cleanup, expected, "{label}: {report:?}");
        assert!(!report.cleanup_verified, "{label}");
        assert_eq!(report.deleted, 0, "{label}");
        assert!(
            fake.take_write_commands()
                .iter()
                .all(|cmd| cmd.command_type != "item_delete"),
            "{label}"
        );
        assert_no_leaks(&report.render());
        if let Some(err) = &report.error {
            assert_no_leaks(err);
        }
    }
}
