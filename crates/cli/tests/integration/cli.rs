use crate::shared;

use crate::shared::last_change;
use assert_cmd::Command;
use cadet_core::{IndexEntry, Priority, Task, TaskKey, TaskUid, revision};
use cadet_store_sqlite::SqliteIndex;
use predicates::prelude::PredicateBooleanExt;
use serde_json::Value;
use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn cadet(home: &std::path::Path) -> Command {
    Command::from_std(shared::cadet(home))
}

fn undo(home: &std::path::Path) -> assert_cmd::assert::Assert {
    let op = last_change(&cadet(home).arg("undo").output().unwrap());
    cadet(home).args(["undo", "--op", &op]).assert().success()
}

struct Env {
    _home: tempfile::TempDir,
    _vault: tempfile::TempDir,
    home: std::path::PathBuf,
    vault: std::path::PathBuf,
}

fn env() -> Env {
    let home = tempfile::tempdir().unwrap();
    let vault = tempfile::tempdir().unwrap();
    let e = Env {
        home: home.path().to_path_buf(),
        vault: vault.path().to_path_buf(),
        _home: home,
        _vault: vault,
    };
    cadet(&e.home)
        .args([
            "project",
            "add",
            "personal",
            "--path",
            e.vault.to_str().unwrap(),
            "--prefix",
            "PERS",
            "--name",
            "Personal",
        ])
        .assert()
        .success();
    e
}

/// A second harness, used by the `project` command-group tests below. It
/// gives each project its own path via `vault(name)` inside a shared tempdir,
/// rather than the single-project `Env` above.
struct Harness {
    home: tempfile::TempDir,
    root: tempfile::TempDir,
}

fn harness() -> Harness {
    Harness {
        home: tempfile::tempdir().unwrap(),
        root: tempfile::tempdir().unwrap(),
    }
}

impl Harness {
    fn cadet(&self, args: &[&str]) -> Command {
        let mut c = cadet(self.home.path());
        c.args(args);
        c
    }

    fn vault(&self, name: &str) -> String {
        self.root.path().join(name).to_str().unwrap().to_string()
    }

    fn home(&self) -> &std::path::Path {
        self.home.path()
    }
}

fn break_project_config(vault: &std::path::Path) -> std::path::PathBuf {
    break_config_file(vault.join("project.toml"))
}

fn break_local_db_config(home: &std::path::Path, id: &str) -> std::path::PathBuf {
    break_config_file(home.join("projects").join(format!("{id}.toml")))
}

fn break_config_file(path: std::path::PathBuf) -> std::path::PathBuf {
    std::fs::write(&path, "not [ valid toml").unwrap();
    path
}

fn assert_malformed_project_config(output: std::process::Output, path: &std::path::Path) {
    assert!(
        !output.status.success(),
        "command should fail with malformed project config"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    let path = path.to_str().unwrap();
    assert!(stderr.contains(path), "stderr was: {stderr:?}");
    assert!(stderr.contains("project config"), "stderr was: {stderr:?}");
    assert!(!stderr.contains("task file"), "stderr was: {stderr:?}");
}

#[test]
fn init_creates_project_toml_and_nothing_else() {
    let e = env();
    assert!(e.vault.join("project.toml").exists());
    assert!(!e.vault.join(".git").exists(), "the vault must stay clean");
    assert!(!e.vault.join(".cadet").exists());
}

#[test]
fn add_then_ls_shows_the_task() {
    let e = env();
    cadet(&e.home)
        .args(["add", "Buy oat milk"])
        .assert()
        .success();
    cadet(&e.home)
        .arg("ls")
        .assert()
        .success()
        .stdout(predicates::str::contains("Buy oat milk"));
}

#[test]
fn ls_json_has_a_stable_typed_contract() {
    let e = env();
    let mut project = std::fs::read_to_string(e.vault.join("project.toml")).unwrap();
    project.push_str(
        r#"
[[fields]]
name = "automation"
type = "enum"
values = ["draft", "ready"]

[[fields]]
name = "estimate"
type = "int"

[[fields]]
name = "reviewers"
type = "list<string>"

[[fields]]
name = "confidence"
type = "float"

[[fields]]
name = "approved"
type = "bool"

[[fields]]
name = "review_date"
type = "date"

[[fields]]
name = "notes"
type = "string"
"#,
    );
    std::fs::write(e.vault.join("project.toml"), project).unwrap();

    cadet(&e.home)
        .args([
            "add",
            "Automate intake",
            "--priority",
            "high",
            "--tag",
            "orchestration",
            "--set",
            "automation=ready",
            "--set",
            "estimate=3",
            "--set",
            "reviewers=claude,codex",
            "--set",
            "confidence=0.75",
            "--set",
            "approved=true",
            "--set",
            "review_date=2026-08-15",
            "--set",
            "notes=quoted \"text\" ✓",
        ])
        .assert()
        .success();

    let output = cadet(&e.home).args(["ls", "--json"]).output().unwrap();
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schema_version"], 1);
    let tasks = json["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(task["project"], "personal");
    assert!(task["uid"].as_str().is_some_and(|uid| !uid.is_empty()));
    assert_eq!(task["key"], "PERS-1");
    assert_eq!(task["title"], "Automate intake");
    assert_eq!(task["state"], "todo");
    let show = cadet(&e.home)
        .args(["show", "PERS-1", "--json"])
        .output()
        .unwrap();
    assert!(show.status.success());
    let shown: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(task["updated"], shown["task"]["updated"]);
    assert!(task["updated"].as_str().is_some());
    assert_eq!(task["priority"], "high");
    assert_eq!(task["due"], Value::Null);
    assert_eq!(task["tags"], serde_json::json!(["orchestration"]));
    assert_eq!(task["fields"]["automation"], "ready");
    assert_eq!(task["fields"]["estimate"], 3);
    assert_eq!(
        task["fields"]["reviewers"],
        serde_json::json!(["claude", "codex"])
    );
    assert_eq!(task["fields"]["confidence"], 0.75);
    assert_eq!(task["fields"]["approved"], true);
    assert_eq!(task["fields"]["review_date"], "2026-08-15");
    assert_eq!(task["fields"]["notes"], "quoted \"text\" ✓");
}

#[test]
fn ls_json_uses_an_empty_array_instead_of_human_output() {
    let e = env();
    cadet(&e.home)
        .args(["ls", "--json"])
        .assert()
        .success()
        .stdout("{\"schema_version\":1,\"tasks\":[]}\n");
}

#[test]
fn ls_json_keeps_reconcile_warnings_on_stderr() {
    let e = env();
    cadet(&e.home).args(["add", "Original"]).assert().success();
    std::fs::copy(
        e.vault.join("original.md"),
        e.vault.join("duplicate-identity.md"),
    )
    .unwrap();

    let output = cadet(&e.home).args(["ls", "--json"]).output().unwrap();
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["tasks"].as_array().unwrap().len(), 1);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("ready to adopt"), "stderr was: {stderr:?}");
}

fn plant_task_file(e: &Env, filename: &str, uid: &str, title: &str, created: &str) {
    plant_task_file_in_state(e, filename, uid, title, created, "todo");
}

fn plant_task_file_in_state(
    e: &Env,
    filename: &str,
    uid: &str,
    title: &str,
    created: &str,
    state: &str,
) {
    std::fs::write(
        e.vault.join(filename),
        format!(
            "---\nuid: {uid}\nkey: PERS-4294967295\ntitle: {title}\nstate: {state}\n\
             created: {created}\nupdated: {created}\n---\n"
        ),
    )
    .unwrap();
}

fn env_at_the_key_ceiling() -> Env {
    env_at_the_key_ceiling_in_state("todo")
}

fn env_at_the_key_ceiling_in_state(state: &str) -> Env {
    let e = env();
    cadet(&e.home)
        .args(["add", "Buy oat milk"])
        .assert()
        .success();
    plant_task_file_in_state(
        &e,
        "mine.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F52",
        "mine",
        "2026-01-01T00:00:00Z",
        state,
    );
    plant_task_file_in_state(
        &e,
        "theirs.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F53",
        "theirs",
        "2026-01-02T00:00:00Z",
        state,
    );
    e
}

const KEY_EXHAUSTED: &str = "moving 1 duplicate(s) off PERS-4294967295 needs more task key \
                         numbers than the 0 left above 4294967295 — `mine` keeps the duplicate \
                         key until that is resolved";

const KEY_EXHAUSTED_THEIRS: &str = "moving 1 duplicate(s) off PERS-4294967295 needs more task \
                         key numbers than the 0 left above 4294967295 — `theirs` keeps the \
                         duplicate key until that is resolved";

const KEY_EXHAUSTED_ESCAPED_TITLE: &str = "moving 1 duplicate(s) off PERS-4294967295 needs more \
                         task key numbers than the 0 left above 4294967295 — `mi\\u{000D}ne` \
                         keeps the duplicate key until that is resolved";

const THEIRS_HIDDEN: &str = "2 tasks claim key PERS-4294967295 — `theirs` is hidden from the \
                         list until that is resolved";

fn held_back_refusal(state: &str) -> String {
    format!(
        "1 task(s) are held back from the list, so the tasks in `{state}` cannot be enumerated \
         — resolve the duplicate key(s) above first and run this again"
    )
}

#[test]
fn ls_at_the_key_ceiling_lists_what_it_can_and_says_why_the_duplicate_stands() {
    let e = env_at_the_key_ceiling();

    let output = cadet(&e.home)
        .arg("ls")
        .assert()
        .success()
        .stderr(predicates::str::contains(KEY_EXHAUSTED))
        .stderr(predicates::str::contains(THEIRS_HIDDEN))
        .get_output()
        .stdout
        .clone();

    let stdout = String::from_utf8(output).unwrap();
    assert!(stdout.contains("Buy oat milk"), "stdout was: {stdout:?}");
    assert_eq!(
        listing_row(&stdout, "mine")
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["PERS-4294967295", "todo", "mine"],
    );
}

#[test]
fn doctor_repair_state_at_the_key_ceiling_refuses_and_leaves_both_states_on_disk() {
    let e = env_at_the_key_ceiling_in_state("bogus");

    cadet(&e.home)
        .args(["doctor", "repair-state", "bogus", "todo"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains(held_back_refusal("bogus")));

    for file in ["mine.md", "theirs.md"] {
        let raw = std::fs::read_to_string(e.vault.join(file)).unwrap();
        assert!(raw.contains("\nstate: bogus\n"), "{file} was: {raw:?}");
    }
}

#[test]
fn project_state_rm_at_the_key_ceiling_refuses() {
    let e = env_at_the_key_ceiling_in_state("blocked");

    cadet(&e.home)
        .args(["project", "state", "rm", "blocked"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains(held_back_refusal("blocked")));
}

#[test]
fn project_state_rename_at_the_key_ceiling_refuses_the_same_way_twice() {
    let e = env_at_the_key_ceiling_in_state("blocked");
    let config = e.vault.join("project.toml");
    let before = std::fs::read(&config).unwrap();

    for _ in 0..2 {
        cadet(&e.home)
            .args(["project", "state", "rename", "blocked", "stuck"])
            .assert()
            .code(1)
            .stderr(predicates::str::contains(held_back_refusal("blocked")));
        assert_eq!(std::fs::read(&config).unwrap(), before);
    }
}

#[test]
fn adopt_at_the_key_ceiling_with_nothing_pending_reports_nothing_adopted() {
    let e = env_at_the_key_ceiling();

    cadet(&e.home)
        .arg("adopt")
        .assert()
        .success()
        .stdout(predicates::str::contains("adopted 0 note(s)"))
        .stderr(predicates::str::contains(THEIRS_HIDDEN));
}

#[test]
fn adopt_at_the_key_ceiling_counts_only_the_note_it_could_not_adopt() {
    let e = env_at_the_key_ceiling();
    std::fs::write(
        e.vault.join("note.md"),
        "---\nstate: todo\ntitle: Hand made\n---\nbody\n",
    )
    .unwrap();

    cadet(&e.home)
        .arg("adopt")
        .assert()
        .code(1)
        .stderr(predicates::str::contains(THEIRS_HIDDEN))
        .stderr(predicates::str::contains(
            "no task key number is left above 4294967295 — note.md stays unadopted until that \
             is resolved",
        ))
        .stderr(predicates::str::contains(
            "no note could be adopted — 1 note(s) are held back until the key number(s) above \
             are resolved",
        ));
}

#[test]
fn rm_at_the_key_ceiling_prints_each_warning_exactly_once() {
    let e = env_at_the_key_ceiling();

    let output = cadet(&e.home).args(["rm", "PERS-1"]).output().unwrap();

    assert!(output.status.success(), "rm should succeed: {output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    for warning in [KEY_EXHAUSTED, KEY_EXHAUSTED_THEIRS, THEIRS_HIDDEN] {
        assert_eq!(
            stderr.matches(warning).count(),
            1,
            "{warning:?} in stderr: {stderr:?}"
        );
    }
}

#[test]
fn a_control_character_in_a_held_title_is_escaped_without_disturbing_its_siblings() {
    let e = env_at_the_key_ceiling();
    plant_task_file(
        &e,
        "mine.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F52",
        "\"mi\\rne\"",
        "2026-01-01T00:00:00Z",
    );

    cadet(&e.home)
        .arg("ls")
        .assert()
        .success()
        .stderr(predicates::str::contains(KEY_EXHAUSTED_ESCAPED_TITLE))
        .stderr(predicates::str::contains(KEY_EXHAUSTED_THEIRS))
        .stderr(predicates::str::contains(THEIRS_HIDDEN));
}

#[test]
fn show_at_the_key_ceiling_still_prints_the_task() {
    let e = env_at_the_key_ceiling();

    cadet(&e.home)
        .args(["show", "PERS-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("Buy oat milk"))
        .stderr(predicates::str::contains(KEY_EXHAUSTED));
}

#[test]
fn doctor_at_the_key_ceiling_still_reports_the_renumber_state() {
    let e = env_at_the_key_ceiling();

    cadet(&e.home)
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "renumbered: 0  pending renumber: 0",
        ))
        .stderr(predicates::str::contains(KEY_EXHAUSTED));
}

#[test]
fn rm_and_undo_at_the_key_ceiling_both_complete() {
    let e = env_at_the_key_ceiling();

    cadet(&e.home)
        .args(["rm", "PERS-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("PERS-1 removed"))
        .stderr(predicates::str::contains(KEY_EXHAUSTED));
    undo(&e.home)
        .stdout(predicates::str::contains("reverted"))
        .stderr(predicates::str::contains(KEY_EXHAUSTED));
    cadet(&e.home)
        .arg("ls")
        .assert()
        .success()
        .stdout(predicates::str::contains("Buy oat milk"));
}

#[test]
fn add_at_the_key_ceiling_fails_with_the_exhaustion_error() {
    let e = env_at_the_key_ceiling();

    cadet(&e.home)
        .args(["add", "mine"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains(KEY_EXHAUSTED))
        .stderr(predicates::str::contains(
            "project `personal` has no task key numbers left: the next key would have to be \
             above 4294967295, the largest a key number can be",
        ));
}

#[test]
fn ls_all_projects_json_flattens_tasks_with_project_identity() {
    let h = harness();
    for (id, prefix) in [("alpha", "ALP"), ("beta", "BET")] {
        h.cadet(&[
            "project",
            "add",
            id,
            "--path",
            &h.vault(id),
            "--prefix",
            prefix,
        ])
        .assert()
        .success();
        h.cadet(&["--project", id, "add", &format!("{id} task")])
            .assert()
            .success();
    }

    let output = h
        .cadet(&["ls", "--all-projects", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let projects: Vec<_> = json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["project"].as_str().unwrap())
        .collect();
    assert_eq!(projects, ["alpha", "beta"]);
}

#[test]
fn show_json_includes_the_full_task() {
    let e = env();
    cadet(&e.home)
        .args(["add", "Explain the workflow", "|", "Full requirement body."])
        .assert()
        .success();

    let output = cadet(&e.home)
        .args(["show", "PERS-1", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schema_version"], 1);
    let task = &json["task"];
    assert_eq!(task["project"], "personal");
    assert_eq!(task["key"], "PERS-1");
    assert_eq!(task["body"], "\nFull requirement body.\n");
    assert!(task["created"].as_str().is_some());
    assert!(task["updated"].as_str().is_some());
    assert_eq!(task["renumbered_from"], Value::Null);
    assert_eq!(task["possible_duplicate_of"], Value::Null);
}

#[test]
fn add_writes_a_readable_markdown_file() {
    let e = env();
    cadet(&e.home)
        .args(["add", "Buy oat milk"])
        .assert()
        .success();
    let raw = std::fs::read_to_string(e.vault.join("buy-oat-milk.md")).unwrap();
    assert!(raw.starts_with("---\n"));
    assert!(raw.contains("key: PERS-1"));
    assert!(raw.contains("title: \"Buy oat milk\""));
    assert!(raw.contains("state: todo"));
}

#[test]
fn done_moves_the_task_out_of_the_default_list() {
    let e = env();
    cadet(&e.home).args(["add", "Buy milk"]).assert().success();
    cadet(&e.home).args(["done", "PERS-1"]).assert().success();
    cadet(&e.home)
        .arg("ls")
        .assert()
        .success()
        .stdout(predicates::str::contains("no tasks"));
    cadet(&e.home)
        .args(["ls", "--all"])
        .assert()
        .success()
        .stdout(predicates::str::contains("Buy milk"));
}

#[test]
fn keys_can_be_given_bare_or_as_a_number() {
    let e = env();
    cadet(&e.home).args(["add", "One"]).assert().success();
    cadet(&e.home)
        .args(["show", "1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("One"));
    cadet(&e.home)
        .args(["show", "PERS-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("One"));
}

#[test]
fn undo_reverts_the_last_change() {
    let e = env();
    cadet(&e.home).args(["add", "Keep me"]).assert().success();
    cadet(&e.home).args(["add", "Mistake"]).assert().success();
    undo(&e.home);
    cadet(&e.home)
        .arg("ls")
        .assert()
        .success()
        .stdout(predicates::str::contains("Keep me"))
        .stdout(predicates::str::contains("Mistake").not());
}

#[test]
fn an_unknown_key_fails_with_a_clear_message() {
    let e = env();
    cadet(&e.home)
        .args(["done", "PERS-99"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("PERS-99"));
}

#[test]
fn re_running_init_does_not_corrupt_the_registry() {
    let e = env();
    cadet(&e.home)
        .args([
            "project",
            "add",
            "personal",
            "--path",
            e.vault.to_str().unwrap(),
            "--prefix",
            "PERS",
            "--name",
            "Personal",
            "--force",
        ])
        .assert()
        .success();

    // A corrupted registry (two `[projects.personal]` tables) would make
    // every later command fail with "no project configured".
    cadet(&e.home).arg("ls").assert().success();

    let config = std::fs::read_to_string(e.home.join("config.toml")).unwrap();
    assert_eq!(
        config.matches("[projects.personal]").count(),
        1,
        "config.toml must have exactly one entry for `personal`: {config}"
    );
}

#[test]
fn init_refuses_to_overwrite_an_existing_project_without_force() {
    let e = env();
    let mut toml = std::fs::read_to_string(e.vault.join("project.toml")).unwrap();
    toml.push_str("\n# hand-added line\n");
    std::fs::write(e.vault.join("project.toml"), &toml).unwrap();

    cadet(&e.home)
        .args([
            "project",
            "add",
            "personal",
            "--path",
            e.vault.to_str().unwrap(),
            "--prefix",
            "PERS",
            "--name",
            "Personal",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("already exists"));

    let after = std::fs::read_to_string(e.vault.join("project.toml")).unwrap();
    assert!(
        after.contains("hand-added line"),
        "an existing project.toml must survive a re-init without --force"
    );
}

#[test]
fn a_malformed_registry_is_a_hard_error_not_an_empty_one() {
    let e = env();
    std::fs::write(e.home.join("config.toml"), "not [ valid toml").unwrap();
    cadet(&e.home)
        .arg("ls")
        .assert()
        .failure()
        .stderr(predicates::str::contains("config.toml"));
}

#[test]
fn commands_that_read_tasks_fail_loudly_on_malformed_project_config() {
    let e = env();
    cadet(&e.home)
        .args(["add", "Existing task"])
        .assert()
        .success();
    let config_path = break_project_config(&e.vault);

    for args in [
        &["ls"][..],
        &["show", "PERS-1"][..],
        &["add", "New task"][..],
    ] {
        let output = cadet(&e.home).args(args).output().unwrap();
        assert_malformed_project_config(output, &config_path);
    }
}

#[test]
fn ls_all_projects_lists_healthy_projects_when_one_has_a_malformed_project_config() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "healthy",
        "--path",
        &h.vault("healthy"),
        "--prefix",
        "HEA",
    ])
    .assert()
    .success();
    h.cadet(&["--project", "healthy", "add", "Healthy task"])
        .assert()
        .success();
    h.cadet(&[
        "project",
        "add",
        "broken",
        "--path",
        &h.vault("broken"),
        "--prefix",
        "BRO",
    ])
    .assert()
    .success();
    let broken_config = break_project_config(std::path::Path::new(&h.vault("broken")));

    let output = h.cadet(&["ls", "--all-projects"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("healthy:") && stdout.contains("Healthy task"),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("broken") && stderr.contains(&broken_config.display().to_string()),
        "{stderr}"
    );

    let json_out = h
        .cadet(&["ls", "--all-projects", "--json"])
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(1));
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let tasks = parsed["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["project"], "healthy");
    let warnings = parsed["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("broken")),
        "{warnings:?}"
    );
}

#[test]
fn ls_all_projects_lists_healthy_projects_when_one_has_a_missing_folder() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "healthy",
        "--path",
        &h.vault("healthy"),
        "--prefix",
        "HEA",
    ])
    .assert()
    .success();
    h.cadet(&["--project", "healthy", "add", "Healthy task"])
        .assert()
        .success();
    h.cadet(&[
        "project",
        "add",
        "gone",
        "--path",
        &h.vault("gone"),
        "--prefix",
        "GON",
    ])
    .assert()
    .success();
    std::fs::remove_dir_all(h.vault("gone")).unwrap();

    let output = h.cadet(&["ls", "--all-projects"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("healthy:") && stdout.contains("Healthy task"),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gone"), "{stderr}");

    let json_out = h
        .cadet(&["ls", "--all-projects", "--json"])
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(1));
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["tasks"][0]["project"], "healthy");
    let warnings = parsed["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("gone")),
        "{warnings:?}"
    );
}

#[test]
fn ls_all_projects_state_filter_skips_projects_without_state_and_errors_if_none_know_it() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "alpha",
        "--path",
        &h.vault("alpha"),
        "--prefix",
        "ALP",
    ])
    .assert()
    .success();
    h.cadet(&["project", "state", "add", "ready", "alpha"])
        .assert()
        .success();
    h.cadet(&[
        "--project",
        "alpha",
        "add",
        "Ready task",
        "--state",
        "ready",
    ])
    .assert()
    .success();

    h.cadet(&[
        "project",
        "add",
        "beta",
        "--path",
        &h.vault("beta"),
        "--prefix",
        "BET",
    ])
    .assert()
    .success();
    h.cadet(&["--project", "beta", "add", "Todo task"])
        .assert()
        .success();

    let text = h
        .cadet(&["ls", "--all-projects", "--state", "ready"])
        .output()
        .unwrap();
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        stdout.contains("alpha:") && stdout.contains("Ready task"),
        "{stdout}"
    );
    assert!(String::from_utf8_lossy(&text.stderr).is_empty());

    let json_out = h
        .cadet(&["ls", "--all-projects", "--state", "ready", "--json"])
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["tasks"][0]["project"], "alpha");
    assert!(parsed.get("warnings").is_none());

    for args in [
        &["ls", "--all-projects", "--state", "nope"][..],
        &["ls", "--all-projects", "--state", "nope", "--json"][..],
    ] {
        let missing = h.cadet(args).output().unwrap();
        assert_eq!(missing.status.code(), Some(1));
        assert!(missing.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&missing.stderr);
        assert!(stderr.contains("unknown state `nope`"), "{stderr}");
    }
}

#[test]
fn ls_all_projects_field_filter_skips_projects_without_field_and_errors_if_none_know_it() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "alpha",
        "--path",
        &h.vault("alpha"),
        "--prefix",
        "ALP",
    ])
    .assert()
    .success();
    let alpha_cfg = std::path::Path::new(&h.vault("alpha")).join("project.toml");
    let mut cfg = std::fs::read_to_string(&alpha_cfg).unwrap();
    cfg.push_str("\n[[fields]]\nname = \"area\"\ntype = \"str\"\n");
    std::fs::write(&alpha_cfg, cfg).unwrap();
    h.cadet(&[
        "--project",
        "alpha",
        "add",
        "Area task",
        "--set",
        "area=cli",
    ])
    .assert()
    .success();

    h.cadet(&[
        "project",
        "add",
        "beta",
        "--path",
        &h.vault("beta"),
        "--prefix",
        "BET",
    ])
    .assert()
    .success();
    h.cadet(&["--project", "beta", "add", "Plain task"])
        .assert()
        .success();

    let text = h
        .cadet(&["ls", "--all-projects", "--field", "area=cli"])
        .output()
        .unwrap();
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        stdout.contains("alpha:") && stdout.contains("Area task"),
        "{stdout}"
    );

    let json_out = h
        .cadet(&["ls", "--all-projects", "--field", "area=cli", "--json"])
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["tasks"][0]["project"], "alpha");

    let missing = h
        .cadet(&["ls", "--all-projects", "--field", "nope=x"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("unknown field `nope`"));
}

#[test]
fn ls_all_projects_omits_no_tasks_when_every_project_is_broken() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "broken",
        "--path",
        &h.vault("broken"),
        "--prefix",
        "BRO",
    ])
    .assert()
    .success();
    break_project_config(std::path::Path::new(&h.vault("broken")));

    let text = h.cadet(&["ls", "--all-projects"]).output().unwrap();
    assert_eq!(text.status.code(), Some(1));
    assert!(
        text.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&text.stdout)
    );
    assert!(String::from_utf8_lossy(&text.stderr).contains("broken"));
}

#[test]
fn a_malformed_task_file_still_reports_as_ready_to_adopt() {
    let e = env();
    std::fs::write(
        e.vault.join("note.md"),
        "---\nstate: todo\ntitle: Hand made\n---\nbody\n",
    )
    .unwrap();

    cadet(&e.home)
        .arg("ls")
        .assert()
        .success()
        .stderr(predicates::str::contains(
            "⚠ 1 note(s) ready to adopt — run `cadet adopt`",
        ));
}

#[test]
fn cadet_adopt_adopts_immediately() {
    let e = env();
    std::fs::write(
        e.vault.join("note.md"),
        "---\nstate: todo\ntitle: Hand made\n---\nbody\n",
    )
    .unwrap();
    cadet(&e.home).arg("adopt").assert().success();
    cadet(&e.home)
        .arg("ls")
        .assert()
        .success()
        .stdout(predicates::str::contains("Hand made"));
}

#[test]
fn a_number_shows_that_key_beside_a_title_of_the_same_text() {
    let e = env();
    cadet(&e.home)
        .args(["add", "first task"])
        .assert()
        .success(); // PERS-1
    cadet(&e.home).args(["add", "1"]).assert().success(); // PERS-2, titled "1"
    cadet(&e.home)
        .args(["show", "1"])
        .assert()
        .success()
        .stdout(predicates::str::starts_with("PERS-1  first task\n"));
}

#[test]
fn an_unknown_project_names_itself_in_the_error() {
    let e = env();
    cadet(&e.home)
        .args(["--project", "ghost", "ls"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("ghost"))
        .stderr(predicates::str::contains("personal"));
}

#[test]
fn project_add_creates_and_lists() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "juggler",
        "--path",
        &h.vault("juggler"),
        "--prefix",
        "JUG",
        "--name",
        "Juggler",
    ])
    .assert()
    .success();

    h.cadet(&["project"])
        .assert()
        .success()
        .stdout(predicates::str::contains("juggler"));
}

#[test]
fn project_add_derives_prefix_and_name_when_not_given() {
    let h = harness();
    h.cadet(&["project", "add", "juggler", "--path", &h.vault("juggler")])
        .assert()
        .success();
    h.cadet(&["--project", "juggler", "add", "a task"])
        .assert()
        .success()
        .stdout(predicates::str::contains("JUGG-1"));
}

#[test]
fn project_use_switches_the_default() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "one",
        "--path",
        &h.vault("one"),
        "--prefix",
        "ONE",
    ])
    .assert()
    .success();
    h.cadet(&[
        "project",
        "add",
        "two",
        "--path",
        &h.vault("two"),
        "--prefix",
        "TWO",
    ])
    .assert()
    .success();
    h.cadet(&["project", "use", "two"]).assert().success();
    h.cadet(&["add", "goes to two"])
        .assert()
        .success()
        .stdout(predicates::str::contains("TWO-1"));
}

#[test]
fn project_rm_forgets_the_project_but_leaves_the_files() {
    let h = harness();
    let path = h.vault("gone");
    h.cadet(&["project", "add", "gone", "--path", &path, "--prefix", "GON"])
        .assert()
        .success();
    h.cadet(&["--project", "gone", "add", "a task"])
        .assert()
        .success();
    h.cadet(&["project", "rm", "gone"]).assert().success();

    h.cadet(&["project"])
        .assert()
        .success()
        .stdout(predicates::str::contains("gone").not());
    assert!(
        std::path::Path::new(&path).join("project.toml").exists(),
        "rm must not delete the vault"
    );
}

#[test]
fn project_root_is_shown_and_set() {
    let h = harness();
    h.cadet(&["project", "root", &h.vault("notes")])
        .assert()
        .success();
    h.cadet(&["project", "root"])
        .assert()
        .success()
        .stdout(predicates::str::contains("notes"));
}

#[test]
fn project_add_without_a_path_fails_cleanly_when_not_a_tty() {
    let h = harness();
    h.cadet(&["project", "add", "nopath"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("--path"));
}

#[test]
fn init_is_gone() {
    let h = harness();
    h.cadet(&["init", "/tmp/whatever", "--prefix", "X", "--name", "X"])
        .assert()
        .failure();
}

#[test]
fn project_add_uses_the_configured_root_when_not_a_tty() {
    let h = harness();
    h.cadet(&["project", "root", &h.vault("root")])
        .assert()
        .success();
    h.cadet(&["project", "add", "juggler"]).assert().success();
    h.cadet(&["project"])
        .assert()
        .success()
        .stdout(predicates::str::contains("juggler"))
        .stdout(predicates::str::contains(
            std::path::Path::new("root")
                .join("juggler")
                .join("tasks")
                .to_str()
                .unwrap()
                .to_string(),
        ));
}

#[test]
fn force_overwrite_without_explicit_prefix_keeps_the_existing_prefix() {
    let h = harness();
    let path = h.vault("alpha");
    h.cadet(&[
        "project", "add", "alpha", "--path", &path, "--prefix", "ALFA",
    ])
    .assert()
    .success();
    h.cadet(&["--project", "alpha", "add", "task one"])
        .assert()
        .success();
    h.cadet(&["project", "rm", "alpha"]).assert().success();
    h.cadet(&["project", "add", "alpha", "--path", &path, "--force"])
        .assert()
        .success();

    let toml = std::fs::read_to_string(std::path::Path::new(&path).join("project.toml")).unwrap();
    assert!(
        toml.contains("prefix = \"ALFA\""),
        "force-overwrite without --prefix must keep the existing prefix: {toml}"
    );

    h.cadet(&["--project", "alpha", "add", "task two"])
        .assert()
        .success()
        .stdout(predicates::str::contains("ALFA-2"));
}

#[test]
fn force_overwrite_with_an_explicit_prefix_still_changes_it() {
    let h = harness();
    let path = h.vault("alpha");
    h.cadet(&[
        "project", "add", "alpha", "--path", &path, "--prefix", "ALFA",
    ])
    .assert()
    .success();
    h.cadet(&[
        "project", "add", "alpha", "--path", &path, "--prefix", "NEWP", "--force",
    ])
    .assert()
    .success();

    let toml = std::fs::read_to_string(std::path::Path::new(&path).join("project.toml")).unwrap();
    assert!(toml.contains("prefix = \"NEWP\""), "{toml}");
}

#[test]
fn rm_of_the_default_announces_the_new_default() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "alpha",
        "--path",
        &h.vault("alpha"),
        "--prefix",
        "ALP",
    ])
    .assert()
    .success();
    h.cadet(&[
        "project",
        "add",
        "beta",
        "--path",
        &h.vault("beta"),
        "--prefix",
        "BET",
    ])
    .assert()
    .success();
    h.cadet(&["project", "use", "alpha"]).assert().success();
    h.cadet(&["project", "rm", "alpha"])
        .assert()
        .success()
        .stdout(predicates::str::contains("default project is now `beta`"));
}

#[test]
fn rm_of_the_last_project_says_no_default_is_set() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "solo",
        "--path",
        &h.vault("solo"),
        "--prefix",
        "SOL",
    ])
    .assert()
    .success();
    h.cadet(&["project", "rm", "solo"])
        .assert()
        .success()
        .stdout(predicates::str::contains("no default project is set"));
}

#[test]
fn rm_of_a_non_default_project_does_not_mention_the_default() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "alpha",
        "--path",
        &h.vault("alpha"),
        "--prefix",
        "ALP",
    ])
    .assert()
    .success();
    h.cadet(&[
        "project",
        "add",
        "beta",
        "--path",
        &h.vault("beta"),
        "--prefix",
        "BET",
    ])
    .assert()
    .success();
    h.cadet(&["project", "use", "alpha"]).assert().success();
    h.cadet(&["project", "rm", "beta"])
        .assert()
        .success()
        .stdout(predicates::str::contains("default").not());
}

#[test]
fn project_use_of_an_unknown_id_lists_known_projects() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "alpha",
        "--path",
        &h.vault("alpha"),
        "--prefix",
        "ALP",
    ])
    .assert()
    .success();
    h.cadet(&["project", "use", "ghost"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("ghost"))
        .stderr(predicates::str::contains("alpha"));
}

#[test]
fn project_rm_of_an_unknown_id_lists_known_projects() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "alpha",
        "--path",
        &h.vault("alpha"),
        "--prefix",
        "ALP",
    ])
    .assert()
    .success();
    h.cadet(&["project", "rm", "ghost"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("ghost"))
        .stderr(predicates::str::contains("alpha"));
}

#[test]
fn a_degenerate_id_names_itself_in_the_prefix_error() {
    let h = harness();
    h.cadet(&["project", "add", "日本", "--path", &h.vault("jp")])
        .assert()
        .failure()
        .stderr(predicates::str::contains("日本"))
        .stderr(predicates::str::contains("--prefix"));
}

/// A harness for the field-flags / `set` / `ls`-filter tests below.
/// `project_harness` uses prefix `T`, since those tests address tasks as
/// `T-1`; the alignment tests reach for a wider one through
/// `project_harness_with_prefix`. Whichever is used, the prefix is asserted
/// at construction rather than relied on by convention, so a harness change
/// that drifts it fails at the harness, not at some unrelated assertion
/// three lines into a test.
struct ProjectHarness {
    home: tempfile::TempDir,
    vault: tempfile::TempDir,
}

impl ProjectHarness {
    fn cadet(&self, args: &[&str]) -> Command {
        let mut c = cadet(self.home.path());
        c.args(args);
        c
    }

    fn read_task(&self, filename: &str) -> String {
        std::fs::read_to_string(self.vault.path().join(filename)).unwrap()
    }
}

fn project_harness() -> ProjectHarness {
    project_harness_with_prefix("T")
}

fn project_harness_with_prefix(prefix: &str) -> ProjectHarness {
    let h = ProjectHarness {
        home: tempfile::tempdir().unwrap(),
        vault: tempfile::tempdir().unwrap(),
    };
    h.cadet(&[
        "project",
        "add",
        "proj",
        "--path",
        h.vault.path().to_str().unwrap(),
        "--prefix",
        prefix,
        "--name",
        "Proj",
    ])
    .assert()
    .success();
    let toml = std::fs::read_to_string(h.vault.path().join("project.toml")).unwrap();
    let expected_prefix = format!("prefix = \"{prefix}\"");
    assert!(
        toml.contains(&expected_prefix),
        "project_harness_with_prefix must create its project with prefix {prefix}: {toml}"
    );
    h
}

fn project_harness_with_prefix_and_states(prefix: &str, states: &[&str]) -> ProjectHarness {
    let h = project_harness_with_prefix(prefix);
    write_project_states(&h, states);
    h
}

fn write_project_states(h: &ProjectHarness, states: &[&str]) {
    let path = h.vault.path().join("project.toml");
    let toml = std::fs::read_to_string(&path).unwrap();
    let rendered_states = states
        .iter()
        .map(|state| format!("\"{state}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let replacement = format!("states = [{rendered_states}]");
    let rewritten = toml.replace(
        r#"states = ["todo", "doing", "blocked", "done"]"#,
        &replacement,
    );
    // The rewrite has to change the file: asking for the template's own states
    // is a caller mistake, not a configured workflow.
    assert_ne!(rewritten, toml, "states were not rewritten: {toml}");
    std::fs::write(&path, rewritten).unwrap();
}

fn project_harness_with_field(name: &str, ty: &str) -> ProjectHarness {
    project_harness_with_fields(&[(name, ty)])
}

fn project_harness_with_fields(defs: &[(&str, &str)]) -> ProjectHarness {
    let h = project_harness();
    let path = h.vault.path().join("project.toml");
    let mut toml = std::fs::read_to_string(&path).unwrap();
    for (name, ty) in defs {
        toml.push_str(&format!(
            "\n[[fields]]\nname = \"{name}\"\ntype = \"{ty}\"\n"
        ));
    }
    std::fs::write(&path, toml).unwrap();
    h
}

fn ls_json_tasks(h: &ProjectHarness, filters: &[&str]) -> Vec<Value> {
    let mut args = vec!["ls", "--json"];
    args.extend_from_slice(filters);
    let output = h.cadet(&args).output().unwrap();
    assert!(
        output.status.success(),
        "stderr was: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    json["tasks"].as_array().unwrap().clone()
}

fn task_keys(tasks: &[Value]) -> Vec<&str> {
    tasks
        .iter()
        .map(|task| task["key"].as_str().unwrap())
        .collect()
}

fn rewrite_due_line(
    h: &ProjectHarness,
    filename: &str,
    from: &str,
    to: &str,
) -> std::path::PathBuf {
    let path = h.vault.path().join(filename);
    let raw = std::fs::read_to_string(&path).unwrap();
    let rewritten = raw.replace(&format!("due: {from}"), &format!("due: {to}"));
    assert_ne!(
        rewritten, raw,
        "due line was not rewritten in {filename}: {raw}"
    );
    std::fs::write(&path, rewritten).unwrap();
    path
}

/// The frontmatter block only — a `due:` line in the body is not a field, and
/// `None` is the honest answer when the field is absent.
fn frontmatter_line<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}:");
    raw.strip_prefix("---\n")?
        .lines()
        .take_while(|line| *line != "---")
        .find(|line| line.starts_with(&prefix))
}

/// A task carrying a `due` line no Cadet write would ever produce: unpadded
/// and quoted. Anything that survives a write here survives every spelling.
fn handwritten_due_harness(title: &str, filename: &str) -> ProjectHarness {
    let h = project_harness();
    h.cadet(&["add", title]).assert().success();
    let path = h.vault.path().join(filename);
    let src = h.read_task(filename);
    let handwritten = src.replacen("state: todo\n", "state: todo\ndue: \"2026-8-10\"\n", 1);
    assert_ne!(
        src, handwritten,
        "test setup must actually inject a handwritten due line"
    );
    std::fs::write(&path, handwritten).unwrap();
    h
}

fn hand_edited_due_fixture() -> ProjectHarness {
    let h = project_harness();
    h.cadet(&["add", "december", "--due", "2026-12-01"])
        .assert()
        .success();
    h.cadet(&["add", "january", "--due", "2026-01-05"])
        .assert()
        .success();
    h.cadet(&["add", "august", "--due", "2026-08-10"])
        .assert()
        .success();
    rewrite_due_line(&h, "august.md", "2026-08-10", "2026-8-10");
    h
}

fn show_json_task(h: &ProjectHarness, key: &str) -> Value {
    let output = h.cadet(&["show", key, "--json"]).output().unwrap();
    assert!(
        output.status.success(),
        "stderr was: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    json["task"].clone()
}

fn task_from_show_json(task: &Value, due: &str) -> Task {
    assert!(task["fields"].as_object().unwrap().is_empty());
    Task {
        uid: TaskUid::parse(task["uid"].as_str().unwrap()).unwrap(),
        key: TaskKey::parse(task["key"].as_str().unwrap()).unwrap(),
        title: task["title"].as_str().unwrap().to_string(),
        state: task["state"].as_str().unwrap().to_string(),
        created: task["created"].as_str().unwrap().parse().unwrap(),
        updated: task["updated"].as_str().unwrap().parse().unwrap(),
        due: Some(due.to_string()),
        priority: match task["priority"].as_str().unwrap() {
            "high" => Priority::High,
            "low" => Priority::Low,
            _ => Priority::Normal,
        },
        tags: task["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tag| tag.as_str().unwrap().to_string())
            .collect(),
        renumbered_from: task["renumbered_from"].as_str().and_then(TaskKey::parse),
        possible_duplicate_of: task["possible_duplicate_of"]
            .as_str()
            .and_then(TaskUid::parse),
        depends_on: Vec::new(),
        parent: None,
        fields: BTreeMap::new(),
        body: task["body"].as_str().unwrap().to_string(),
    }
}

fn index(h: &ProjectHarness) -> SqliteIndex {
    SqliteIndex::open(&h.home.path().join("index.db")).unwrap()
}

fn seed_pre_normalisation_cache(h: &ProjectHarness, path: &str, task: &Task) {
    let index = index(h);
    index
        .apply(
            "proj",
            &[IndexEntry {
                uid: task.uid.clone(),
                path: path.to_string(),
                revision: revision(task),
                first_seen_ms: 0,
            }],
        )
        .unwrap();
    index
        .cache_tasks("proj", std::slice::from_ref(task))
        .unwrap();
}

fn cached_due(h: &ProjectHarness, key: &str) -> Option<String> {
    index(h)
        .find_by_key("proj", &TaskKey::parse(key).unwrap())
        .unwrap()
        .expect("the cache must hold the task")
        .due
}

#[test]
fn add_accepts_every_reserved_field() {
    let h = project_harness();
    h.cadet(&[
        "add",
        "big one",
        "--due",
        "2026-08-10",
        "--tag",
        "home",
        "--tag",
        "urgent",
        "--priority",
        "high",
    ])
    .assert()
    .success();
    let src = h.read_task("big-one.md");
    assert!(src.contains("due: 2026-08-10"), "{src}");
    assert!(src.contains("priority: high"), "{src}");
    assert!(src.contains("home"), "{src}");
    assert!(src.contains("urgent"), "{src}");
}

/// `[bracketed]` text in the positional title is a tag: stripped from the
/// title and added as a tag, on the `add` path nobody has to think about.
#[test]
fn a_bracket_tag_at_the_end_becomes_a_tag_and_is_removed_from_the_title() {
    let h = project_harness();
    h.cadet(&["add", "some task [bug]"]).assert().success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert!(out.contains("some task"), "{out}");
    assert!(!out.contains("[bug]"), "{out}");
    assert_eq!(value_of(&out, "tags"), "bug", "{out}");
    h.cadet(&["ls", "--tag", "bug"])
        .assert()
        .success()
        .stdout(predicates::str::contains("some task"));
}

/// Consecutive tags, with no space between, are all extracted.
#[test]
fn consecutive_bracket_tags_are_all_extracted() {
    let h = project_harness();
    h.cadet(&["add", "[bug][frontend] ship it"])
        .assert()
        .success();
    h.cadet(&["ls", "--tag", "bug", "--tag", "frontend"])
        .assert()
        .success()
        .stdout(predicates::str::contains("ship it"));
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert_eq!(value_of(&out, "tags"), "bug, frontend", "{out}");
    assert!(
        !out.contains("[bug]") && !out.contains("[frontend]"),
        "{out}"
    );
}

/// A middle tag keeps its text, brackets stripped, and still becomes a tag.
#[test]
fn a_middle_bracket_tag_keeps_its_prose_and_becomes_a_tag() {
    let h = project_harness();
    h.cadet(&["add", "this [bug] is about clicking a button"])
        .assert()
        .success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert!(out.contains("this bug is about clicking a button"), "{out}");
    assert_eq!(value_of(&out, "tags"), "bug", "{out}");
    h.cadet(&["ls", "--tag", "bug"])
        .assert()
        .success()
        .stdout(predicates::str::contains("this bug"));
}

/// Leading, middle and trailing tags combine: edges are dropped, middle text
/// kept, every one a tag.
#[test]
fn leading_middle_and_trailing_bracket_tags_combine() {
    let h = project_harness();
    h.cadet(&["add", "[bug] [x] then [frontend]"])
        .assert()
        .success();
    assert_eq!(
        value_of(&stdout_of(h.cadet(&["show", "T-1"])), "tags"),
        "bug, x, frontend"
    );
    h.cadet(&["ls", "--tag", "bug", "--tag", "frontend"])
        .assert()
        .success()
        .stdout(predicates::str::contains("then"));
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert!(out.contains("T-1  then"), "{out}");
}

/// Bracket tags add to `--tag`, they don't cancel it.
#[test]
fn bracket_tags_combine_with_the_tag_flag() {
    let h = project_harness();
    h.cadet(&["add", "[bug] fix it", "--tag", "frontend"])
        .assert()
        .success();
    assert_eq!(
        value_of(&stdout_of(h.cadet(&["show", "T-1"])), "tags"),
        "bug, frontend"
    );
}

#[test]
fn bracket_tags_conflict_with_set_tags() {
    let h = project_harness();
    h.cadet(&["add", "[bug] fix it", "--set", "tags=frontend"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("tags"));
    h.cadet(&["ls", "--all"])
        .assert()
        .success()
        .stdout(predicates::str::contains("no tasks"));
}

#[test]
fn literal_disables_all_title_shorthand() {
    let h = project_harness();
    h.cadet(&[
        "add",
        "[bug] fix array[index] | actual description",
        "--literal",
        "--set",
        "tags=frontend",
    ])
    .assert()
    .success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert!(
        out.contains("T-1  [bug] fix array[index] | actual description"),
        "{out}"
    );
    assert_eq!(value_of(&out, "tags"), "frontend", "{out}");
}

#[test]
fn message_shorthand_persists_description_and_tags() {
    let h = project_harness();
    h.cadet(&[
        "add",
        r"[bug] fix it | Read [docs][guide] and \[backend] [urgent]",
        "--tag",
        "frontend",
    ])
    .assert()
    .success();

    let src = h.read_task("fix-it.md");
    assert!(
        src.ends_with("\nRead [docs][guide] and [backend]\n"),
        "{src}"
    );
    assert_eq!(
        value_of(&stdout_of(h.cadet(&["show", "T-1"])), "tags"),
        "bug, urgent, frontend"
    );
}

#[test]
fn body_assignment_creates_and_revises_a_multiline_requirement() {
    let h = project_harness();
    h.cadet(&[
        "add",
        "Agent workflow",
        "--set",
        "body=## Outcome\n\nDispatch approved work.\n\n## Acceptance criteria\n\n- Agents can answer questions.",
    ])
    .assert()
    .success();

    let created: Value =
        serde_json::from_slice(&h.cadet(&["show", "T-1", "--json"]).output().unwrap().stdout)
            .unwrap();
    assert_eq!(
        created["task"]["body"],
        "\n## Outcome\n\nDispatch approved work.\n\n## Acceptance criteria\n\n- Agents can answer questions.\n"
    );

    h.cadet(&["set", "T-1", "body=## Outcome\n\nUse the durable mailbox."])
        .assert()
        .success();
    let revised: Value =
        serde_json::from_slice(&h.cadet(&["show", "T-1", "--json"]).output().unwrap().stdout)
            .unwrap();
    assert_eq!(
        revised["task"]["body"],
        "\n## Outcome\n\nUse the durable mailbox.\n"
    );
}

#[test]
fn positional_description_and_body_assignment_conflict() {
    let h = project_harness();
    h.cadet(&[
        "add",
        "Agent workflow | positional body",
        "--set",
        "body=assigned body",
    ])
    .assert()
    .failure()
    .stderr(predicates::str::contains("body").and(predicates::str::contains("description")));
}

#[test]
fn interactive_add_requires_a_terminal_before_creating_a_task() {
    let h = project_harness();
    h.cadet(&["add", "seed", "--interactive"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("requires a terminal"));
    h.cadet(&["ls", "--all"])
        .assert()
        .success()
        .stdout(predicates::str::contains("no tasks"));
}

#[cfg(target_os = "macos")]
#[test]
fn interactive_add_persists_a_task_through_a_real_pty() {
    let h = project_harness();
    let bin = assert_cmd::cargo::cargo_bin("cadet");
    let mut expect = std::process::Command::new("/usr/bin/expect");
    shared::isolate(&mut expect);
    let output = expect
        .env("CADET_HOME", h.home.path())
        .env("CADET_BIN", bin)
        .args([
            "-c",
            r#"
set timeout 5
spawn $env(CADET_BIN) add seed --interactive
expect "Title"
send "Final title\r"
expect "Description"
send "Description\r"
expect "Due"
send "none\r"
expect "Priority"
send "high\r"
expect "Tags"
send "backend\r"
expect eof
set result [wait]
exit [lindex $result 3]
"#,
        ])
        .output()
        .unwrap();
    let transcript = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{transcript}");
    assert!(transcript.contains("T-1"), "{transcript}");

    let src = h.read_task("final-title.md");
    assert!(src.ends_with("\nDescription\n"), "{src}");
    assert_eq!(
        value_of(&stdout_of(h.cadet(&["show", "T-1"])), "tags"),
        "backend"
    );
}

#[test]
fn add_help_documents_title_shorthand_and_literal_mode() {
    let h = project_harness();
    h.cadet(&["add", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"[bug] fix it | what it does\""))
        .stdout(predicates::str::contains("--interactive"))
        .stdout(predicates::str::contains("--literal"))
        .stdout(predicates::str::contains("tomorrow"))
        .stdout(predicates::str::contains("aug10"));
}

#[test]
fn a_bracket_tag_with_a_newline_is_rejected() {
    let h = project_harness();
    h.cadet(&["add", "[bug\nstate: done] task"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("without newlines"));
    h.cadet(&["ls", "--all"])
        .assert()
        .success()
        .stdout(predicates::str::contains("no tasks"));
}

#[test]
fn a_title_that_strips_to_empty_is_rejected() {
    let h = project_harness();
    h.cadet(&["add", "[bug][frontend]"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("task title is required"));
    h.cadet(&["add", "   "])
        .assert()
        .failure()
        .stderr(predicates::str::contains("task title is required"));
    h.cadet(&["ls", "--all"])
        .assert()
        .success()
        .stdout(predicates::str::contains("no tasks"));
}

#[test]
fn set_updates_one_field_and_leaves_the_rest() {
    let h = project_harness();
    h.cadet(&["add", "movable", "--due", "2026-08-10", "--tag", "home"])
        .assert()
        .success();
    h.cadet(&["set", "T-1", "priority=high"]).assert().success();
    let src = h.read_task("movable.md");
    assert!(src.contains("priority: high"), "{src}");
    assert!(src.contains("due: 2026-08-10"), "due must survive: {src}");
    assert!(src.contains("home"), "tags must survive: {src}");
}

#[test]
fn set_with_an_empty_value_clears_the_field() {
    let h = project_harness();
    h.cadet(&["add", "clearable", "--due", "2026-08-10"])
        .assert()
        .success();
    h.cadet(&["set", "T-1", "due="]).assert().success();
    let src = h.read_task("clearable.md");
    assert_eq!(frontmatter_line(&src, "due"), None, "{src}");
    assert_eq!(show_json_task(&h, "T-1")["due"], Value::Null);
}

/// Clearing has to reach a `due` Cadet did not write, or a hand-edited file
/// keeps a field the user just asked to drop.
#[test]
fn set_with_an_empty_value_clears_a_handwritten_due() {
    let h = handwritten_due_harness("clearable", "clearable.md");
    h.cadet(&["set", "T-1", "due="]).assert().success();
    let src = h.read_task("clearable.md");
    assert_eq!(frontmatter_line(&src, "due"), None, "{src}");
    assert_eq!(show_json_task(&h, "T-1")["due"], Value::Null);
}

/// The headline guarantee, at the layer users type at: a write that does not
/// set `due` leaves the author's spelling alone, quotes included.
#[test]
fn set_of_another_field_leaves_a_handwritten_due_line_untouched() {
    let h = handwritten_due_harness("preserve due", "preserve-due.md");
    h.cadet(&["set", "T-1", "priority=high"]).assert().success();

    let src = h.read_task("preserve-due.md");
    assert_eq!(frontmatter_line(&src, "due"), Some(r#"due: "2026-8-10""#));
    assert_eq!(frontmatter_line(&src, "priority"), Some("priority: high"));
    assert_eq!(
        show_json_task(&h, "T-1")["due"].as_str(),
        Some("2026-08-10")
    );
}

/// `done` reaches the backend through the batch writer, not `set`'s path, so
/// the preserve guarantee has to be pinned there separately.
#[test]
fn done_leaves_a_handwritten_due_line_untouched() {
    let h = handwritten_due_harness("finish me", "finish-me.md");
    h.cadet(&["done", "T-1"]).assert().success();

    let src = h.read_task("finish-me.md");
    assert_eq!(frontmatter_line(&src, "state"), Some("state: done"));
    assert_eq!(frontmatter_line(&src, "due"), Some(r#"due: "2026-8-10""#));
}

#[test]
fn set_due_canonicalizes_equivalent_handwritten_due() {
    let h = handwritten_due_harness("normalize due", "normalize-due.md");

    h.cadet(&["set", "T-1", "due=2026-08-10"])
        .assert()
        .success();

    let src = h.read_task("normalize-due.md");
    assert_eq!(frontmatter_line(&src, "due"), Some("due: 2026-08-10"));
}

#[test]
fn ls_filters_by_tag() {
    let h = project_harness();
    h.cadet(&["add", "one", "--tag", "home"]).assert().success();
    h.cadet(&["add", "two", "--tag", "work"]).assert().success();
    h.cadet(&["ls", "--tag", "home"])
        .assert()
        .success()
        .stdout(predicates::str::contains("one").and(predicates::str::contains("two").not()));
}

#[test]
fn ls_filters_by_due_window() {
    let h = project_harness();
    h.cadet(&["add", "soon", "--due", "2026-08-05"])
        .assert()
        .success();
    h.cadet(&["add", "later", "--due", "2026-09-05"])
        .assert()
        .success();
    h.cadet(&["ls", "--due-before", "2026-08-31"])
        .assert()
        .success()
        .stdout(predicates::str::contains("soon").and(predicates::str::contains("later").not()));
}

#[test]
fn hand_edited_non_padded_due_sorts_and_filters_by_calendar_date() {
    let h = hand_edited_due_fixture();

    let tasks = ls_json_tasks(&h, &[]);
    assert_eq!(task_keys(&tasks), vec!["T-2", "T-3", "T-1"]);
    assert_eq!(tasks[1]["due"].as_str(), Some("2026-08-10"));

    let included = ls_json_tasks(&h, &["--due-before", "2026-09-01"]);
    assert_eq!(task_keys(&included), vec!["T-2", "T-3"]);

    let excluded = ls_json_tasks(&h, &["--due-before", "2026-08-01"]);
    assert_eq!(task_keys(&excluded), vec!["T-2"]);
}

/// The bound is a typed value, not stored text: `ls` has to normalize what
/// the user typed the same way it normalizes what it read off disk.
#[test]
fn a_non_padded_due_before_bound_filters_by_calendar_date() {
    let h = hand_edited_due_fixture();
    let tasks = ls_json_tasks(&h, &["--due-before", "2026-9-1"]);
    assert_eq!(task_keys(&tasks), vec!["T-2", "T-3"]);
}

#[test]
fn reading_a_hand_edited_due_leaves_the_file_byte_identical() {
    let h = hand_edited_due_fixture();
    let hand_edited = h.vault.path().join("august.md");
    let before = std::fs::read(&hand_edited).unwrap();

    let tasks = ls_json_tasks(&h, &[]);
    h.cadet(&["show", "T-3"]).assert().success();

    let august = tasks
        .iter()
        .find(|task| task["key"].as_str() == Some("T-3"))
        .unwrap();
    assert_eq!(august["due"].as_str(), Some("2026-08-10"));
    assert_eq!(std::fs::read(&hand_edited).unwrap(), before);
}

#[test]
fn canonical_due_files_keep_existing_json_order_and_values() {
    let h = project_harness();
    h.cadet(&["add", "december", "--due", "2026-12-01"])
        .assert()
        .success();
    h.cadet(&["add", "january", "--due", "2026-01-05"])
        .assert()
        .success();
    h.cadet(&["add", "august", "--due", "2026-08-10"])
        .assert()
        .success();

    let tasks = ls_json_tasks(&h, &[]);
    assert_eq!(task_keys(&tasks), vec!["T-2", "T-3", "T-1"]);
    let due: Vec<_> = tasks.iter().map(|task| task["due"].as_str()).collect();
    assert_eq!(
        due,
        vec![Some("2026-01-05"), Some("2026-08-10"), Some("2026-12-01")]
    );
}

#[test]
fn unparseable_hand_edited_due_still_lists() {
    let h = project_harness();
    h.cadet(&["add", "bad date", "--due", "2026-08-10"])
        .assert()
        .success();
    let path = rewrite_due_line(&h, "bad-date.md", "2026-08-10", "banana");
    let before = std::fs::read(&path).unwrap();

    let tasks = ls_json_tasks(&h, &[]);

    assert_eq!(task_keys(&tasks), vec!["T-1"]);
    assert_eq!(tasks[0]["title"].as_str(), Some("bad date"));
    assert_eq!(tasks[0]["due"].as_str(), Some("banana"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn first_ls_against_a_pre_normalisation_cache_does_not_rewrite_the_file() {
    let h = project_harness();
    h.cadet(&["add", "upgrade cached", "--due", "2026-08-10"])
        .assert()
        .success();
    let task = task_from_show_json(&show_json_task(&h, "T-1"), "2026-8-10");
    let path = rewrite_due_line(&h, "upgrade-cached.md", "2026-08-10", "2026-8-10");
    seed_pre_normalisation_cache(&h, "upgrade-cached.md", &task);
    assert_eq!(
        cached_due(&h, "T-1").as_deref(),
        Some("2026-8-10"),
        "the seed must leave the cache holding the pre-normalisation spelling"
    );

    let before = std::fs::read(&path).unwrap();
    let tasks = ls_json_tasks(&h, &[]);

    assert_eq!(task_keys(&tasks), vec!["T-1"]);
    assert_eq!(tasks[0]["due"].as_str(), Some("2026-08-10"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn add_due_still_rejects_non_padded_dates() {
    let h = project_harness();
    h.cadet(&["add", "x", "--due", "2026-8-10"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "expects a date such as 2026-08-10",
        ));
}

#[test]
fn an_undeclared_field_names_the_config_file() {
    let h = project_harness();
    h.cadet(&["add", "x", "--set", "estimate=3"])
        .assert()
        .failure()
        .stderr(
            predicates::str::contains("estimate").and(predicates::str::contains("project.toml")),
        );
}

#[test]
fn a_declared_field_round_trips_through_add_and_ls() {
    let h = project_harness_with_field("estimate", "int");
    h.cadet(&["add", "sized", "--set", "estimate=3"])
        .assert()
        .success();
    h.cadet(&["ls", "--field", "estimate=3"])
        .assert()
        .success()
        .stdout(predicates::str::contains("sized"));
}

#[test]
fn a_bad_value_for_a_declared_field_is_rejected_before_writing() {
    let h = project_harness_with_field("estimate", "int");
    h.cadet(&["add", "bad", "--set", "estimate=soon"])
        .assert()
        .failure()
        .stderr(
            predicates::str::contains("estimate").and(predicates::str::contains("whole number")),
        );
    h.cadet(&["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("bad").not());
}

#[test]
fn due_before_rejects_a_non_date_bound() {
    let h = project_harness();
    h.cadet(&["ls", "--due-before", "banana"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("due-before"));
}

#[test]
fn due_after_rejects_a_non_date_bound() {
    let h = project_harness();
    h.cadet(&["ls", "--due-after", "banana"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("due-after"));
}

// --- Review round 2 fixes below ---

/// I1: an empty value on an undeclared field must still be caught by the
/// declaration check, not fall through and lose the enriched message.
#[test]
fn set_with_an_empty_value_on_an_undeclared_field_names_the_config_file() {
    let h = project_harness();
    h.cadet(&["add", "x"]).assert().success();
    h.cadet(&["set", "T-1", "estimate="])
        .assert()
        .failure()
        .stderr(
            predicates::str::contains("estimate").and(predicates::str::contains("project.toml")),
        );
}

#[test]
fn add_set_with_an_empty_value_on_an_undeclared_field_names_the_config_file() {
    let h = project_harness();
    h.cadet(&["add", "x", "--set", "estimate="])
        .assert()
        .failure()
        .stderr(
            predicates::str::contains("estimate").and(predicates::str::contains("project.toml")),
        );
}

/// I2: `ls --field` on a reserved name must redirect to the flag that
/// already covers it, not advise a `[[fields]]` declaration that would
/// fail to parse (a reserved name shadowed in `project.toml`) and brick
/// every subsequent command.
#[test]
fn ls_field_on_reserved_names_redirects_instead_of_advising_a_declaration() {
    let h = project_harness();
    h.cadet(&["add", "x"]).assert().success();
    for (name, hint) in [
        ("tags", "--tag"),
        ("due", "--due-before"),
        ("state", "--state"),
        ("priority", "--priority"),
    ] {
        h.cadet(&["ls", "--field", &format!("{name}=x")])
            .assert()
            .failure()
            .stderr(
                predicates::str::contains(hint)
                    .and(predicates::str::contains("declare it in").not()),
            );
    }
    h.cadet(&["ls", "--field", "title=x"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("declare it in").not());
}

#[test]
fn ls_field_on_a_reserved_name_never_corrupts_the_project() {
    let h = project_harness();
    h.cadet(&["add", "x"]).assert().success();
    h.cadet(&["ls", "--field", "tags=x"]).assert().failure();
    // The project must still be usable — following the old (buggy) advice
    // to `declare it in project.toml` a reserved name is what bricked
    // every later command.
    h.cadet(&["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("x"));
}

/// I3: `--tag` must trim like `--set tags=` does, and reject an embedded
/// comma outright rather than silently disagreeing with the comma-split
/// `--set` spelling.
#[test]
fn tag_flag_trims_whitespace() {
    let h = project_harness();
    h.cadet(&["add", "spaced", "--tag", "  home  "])
        .assert()
        .success();
    h.cadet(&["ls", "--tag", "home"])
        .assert()
        .success()
        .stdout(predicates::str::contains("spaced"));
}

/// The other half of the same rule: `--set tags=a,,b` drops an empty item,
/// so `--tag ""` must not quietly store one. It also split the backends —
/// markdown drops an empty tag on the way back out of frontmatter, local-db
/// keeps it.
#[test]
fn tag_flag_rejects_an_empty_tag() {
    let h = project_harness();
    h.cadet(&["add", "x", "--tag", "  "])
        .assert()
        .failure()
        .stderr(predicates::str::contains("empty"));
}

/// `--set title=` trims and the positional title did not, so the same field
/// had two spellings that disagreed — and the padded version then stored
/// differently on each backend, since a frontmatter scalar reads back trimmed
/// and a database column keeps every space. On a local-db project only, which
/// is where the difference is visible: markdown launders the padding away on
/// the read-back that fills the cache, so it cannot see this at all.
/// `show <prefix>` matches on the title, so it finds this task only if the
/// padding never reached the store.
#[test]
fn a_padded_positional_title_is_trimmed_like_set_title_is() {
    let h = harness();
    h.cadet(&["project", "add", "scratch", "--backend", "local-db"])
        .assert()
        .success();
    h.cadet(&["add", "   spaced out   "]).assert().success();
    h.cadet(&["show", "spaced"])
        .assert()
        .success()
        .stdout(predicates::str::contains("spaced out"));
}

#[test]
fn tag_flag_rejects_an_embedded_comma() {
    let h = project_harness();
    h.cadet(&["add", "x", "--tag", "home,urgent"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("comma"));
}

#[test]
fn tag_flag_and_set_tags_agree_on_two_tags() {
    let h = project_harness();
    h.cadet(&["add", "viaflags", "--tag", "home", "--tag", "urgent"])
        .assert()
        .success();
    h.cadet(&["add", "viaset", "--set", "tags=home,urgent"])
        .assert()
        .success();
    h.cadet(&["ls", "--tag", "home", "--tag", "urgent"])
        .assert()
        .success()
        .stdout(predicates::str::contains("viaflags").and(predicates::str::contains("viaset")));
}

/// Review finding 2, the twentieth instance of the signature defect.
/// `parse_field_value` rejects a newline in a custom field value because
/// frontmatter is line-oriented and a newline is an injection vector. A title
/// goes into the same frontmatter, and had no guard: `title: two\nlines`
/// writes an orphan frontmatter line and `cadet show` reads the title back as
/// `two`, with the rest unrecoverable. Every route that sets a title is
/// covered, because the one that is not is the one a user finds.
#[test]
fn a_newline_in_a_title_is_rejected_for_every_route_that_sets_one() {
    let h = project_harness();
    for args in [
        vec!["add", "two\nlines"],
        vec!["add", "--set", "title=two\nlines"],
    ] {
        h.cadet(&args)
            .assert()
            .failure()
            .stderr(predicates::str::contains("title").and(predicates::str::contains("newline")));
    }
    h.cadet(&["add", "settable"]).assert().success();
    h.cadet(&["set", "T-1", "title=two\nlines"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("title").and(predicates::str::contains("newline")));

    // Nothing may have landed on the way out.
    h.cadet(&["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("lines").not());
}

/// The same input must be rejected on a local-db project too, even though
/// that backend stores a multi-line title perfectly well. A CLI where `add`
/// succeeds on one project and fails on another for the same input is worse
/// than losing a capability nobody wants.
#[test]
fn a_newline_in_a_title_is_rejected_on_a_local_db_project_too() {
    let h = harness();
    h.cadet(&["project", "add", "scratch", "--backend", "local-db"])
        .assert()
        .success();
    h.cadet(&["add", "two\nlines"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("title").and(predicates::str::contains("newline")));
}

#[test]
fn add_set_due_with_a_bad_value_gives_the_cli_date_message() {
    let h = project_harness();
    h.cadet(&["add", "x", "--set", "due=banana"])
        .assert()
        .failure()
        .stderr(
            predicates::str::contains("expects a date")
                .and(predicates::str::contains("tomorrow").and(predicates::str::contains("aug10"))),
        );
}

#[test]
fn add_set_due_empty_is_rejected_as_nothing_to_clear() {
    let h = project_harness();
    h.cadet(&["add", "x", "--set", "due="])
        .assert()
        .failure()
        .stderr(predicates::str::contains("cannot clear").and(predicates::str::contains("due")));
}

/// Also-do: `--priority` is a clap `ValueEnum`, so its choices show in
/// `--help` and an invalid value is rejected before the app even opens.
#[test]
fn add_help_lists_the_priority_choices() {
    let h = project_harness();
    h.cadet(&["add", "--help"]).assert().success().stdout(
        predicates::str::contains("high")
            .and(predicates::str::contains("normal"))
            .and(predicates::str::contains("low")),
    );
}

#[test]
fn an_invalid_priority_is_rejected_by_the_cli_itself() {
    let h = project_harness();
    h.cadet(&["add", "x", "--priority", "medium"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("high"));
}

/// Also-do: a repeated assignment name is rejected rather than silently
/// resolved last-wins (`set`) or built into an unmatchable filter (`ls
/// --field`).
#[test]
fn set_rejects_a_repeated_assignment_name() {
    let h = project_harness();
    h.cadet(&["add", "x"]).assert().success();
    h.cadet(&["set", "T-1", "priority=low", "priority=high"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("priority"));
}

#[test]
fn add_set_rejects_a_repeated_assignment_name() {
    let h = project_harness_with_field("estimate", "int");
    h.cadet(&["add", "x", "--set", "estimate=1", "--set", "estimate=2"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("estimate"));
}

#[test]
fn ls_field_rejects_a_repeated_name() {
    let h = project_harness_with_field("estimate", "int");
    h.cadet(&["add", "x", "--set", "estimate=3"])
        .assert()
        .success();
    h.cadet(&["ls", "--field", "estimate=3", "--field", "estimate=5"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("estimate"));
}

/// Close the CLI-level test gaps the reviewer named: repeated `--state` is
/// OR'd and repeated `--tag` is AND'd at the CLI itself, not only proven at
/// the `TaskFilter` unit-test level.
#[test]
fn ls_state_filter_ors_repeated_values_at_the_cli() {
    let h = project_harness();
    h.cadet(&["add", "a"]).assert().success();
    h.cadet(&["add", "b"]).assert().success();
    h.cadet(&["mv", "T-2", "doing"]).assert().success();
    h.cadet(&["ls", "--state", "todo", "--state", "doing"])
        .assert()
        .success()
        .stdout(predicates::str::contains("a").and(predicates::str::contains("b")));
}

#[test]
fn ls_tag_filter_ands_repeated_values_at_the_cli() {
    let h = project_harness();
    h.cadet(&["add", "both", "--tag", "home", "--tag", "urgent"])
        .assert()
        .success();
    h.cadet(&["add", "one", "--tag", "home"]).assert().success();
    h.cadet(&["ls", "--tag", "home", "--tag", "urgent"])
        .assert()
        .success()
        .stdout(predicates::str::contains("both").and(predicates::str::contains("one").not()));
}

#[test]
fn ls_filters_by_priority_at_the_cli() {
    let h = project_harness();
    h.cadet(&["add", "urgent", "--priority", "high"])
        .assert()
        .success();
    h.cadet(&["add", "meh", "--priority", "low"])
        .assert()
        .success();
    h.cadet(&["ls", "--priority", "high"])
        .assert()
        .success()
        .stdout(predicates::str::contains("urgent").and(predicates::str::contains("meh").not()));
}

#[test]
fn ls_field_filters_a_non_int_type() {
    let h = project_harness_with_field("shipped", "bool");
    h.cadet(&["add", "yes", "--set", "shipped=true"])
        .assert()
        .success();
    h.cadet(&["add", "no", "--set", "shipped=false"])
        .assert()
        .success();
    h.cadet(&["ls", "--field", "shipped=true"])
        .assert()
        .success()
        .stdout(predicates::str::contains("yes").and(predicates::str::contains("no").not()));
}

fn commit_count(h: &ProjectHarness) -> u32 {
    let repo_dir = h.home.path().join("repos").join("proj.git");
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&repo_dir)
        .arg("--work-tree")
        .arg(h.vault.path())
        .args(["rev-list", "--count", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

#[test]
fn a_busy_markdown_project_times_out_then_accepts_a_retry() {
    let h = project_harness();
    h.cadet(&["ls"]).assert().success();
    let holder = cadet_registry::lock_project(h.home.path(), "proj", |_| {}).unwrap();
    h.cadet(&["add", "retry me"])
        .timeout(std::time::Duration::from_secs(15))
        .assert()
        .failure()
        .stderr(predicates::str::contains("waiting up to 10s"))
        .stderr(predicates::str::contains("project `proj` is still locked"));
    drop(holder);
    h.cadet(&["add", "retry me"])
        .assert()
        .success()
        .stdout("T-1  retry me\n");
}

#[test]
fn concurrent_markdown_adds_keep_their_keys_and_undo_independently() {
    let h = project_harness();
    h.cadet(&["add", "baseline"]).assert().success();
    fill_with_notes(h.vault.path(), 64);

    let start = std::sync::Barrier::new(2);
    let add = |title| {
        let mut cmd = h.cadet(&["add", title]);
        start.wait();
        let result = cmd.assert().success();
        let stderr = std::str::from_utf8(&result.get_output().stderr).unwrap();
        assert!(
            stderr.is_empty() || stderr == "waiting up to 10s for the lock on project `proj`\n",
            "{stderr}"
        );
        let receipt = std::str::from_utf8(&result.get_output().stdout).unwrap();
        let (key, returned_title) = receipt.trim_end().split_once("  ").unwrap();
        assert_eq!(returned_title, title);
        (key.to_owned(), title)
    };
    let receipts = std::thread::scope(|scope| {
        let first = scope.spawn(|| add("first caller"));
        let second = add("second caller");
        [first.join().unwrap(), second]
    });
    assert_ne!(receipts[0].0, receipts[1].0);
    assert_eq!(ls_json_tasks(&h, &[]).len(), 3);
    for (key, title) in &receipts {
        assert_eq!(show_json_task(&h, key)["title"], *title);
    }

    assert_eq!(commit_count(&h), 3);
    undo(h.home.path());
    let remaining = ls_json_tasks(&h, &[]);
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().any(|t| t["title"] == "baseline"));
    assert!(receipts.iter().any(|(key, title)| {
        remaining
            .iter()
            .any(|t| t["key"] == *key && t["title"] == *title)
    }));

    undo(h.home.path());
    let remaining = ls_json_tasks(&h, &[]);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["title"], "baseline");
}

#[test]
fn set_with_multiple_assignments_makes_exactly_one_commit() {
    let h = project_harness();
    h.cadet(&["add", "multi", "--due", "2026-08-10"])
        .assert()
        .success();
    let before = commit_count(&h);
    h.cadet(&[
        "set",
        "T-1",
        "priority=high",
        "state=doing",
        "due=2026-09-01",
    ])
    .assert()
    .success();
    let after = commit_count(&h);
    assert_eq!(
        after,
        before + 1,
        "set must fold every assignment into one commit, not one per assignment"
    );
}

#[test]
fn add_set_state_agrees_with_add_state_flag() {
    let h = project_harness();
    h.cadet(&["add", "viaflag", "--state", "doing"])
        .assert()
        .success();
    h.cadet(&["add", "viaset", "--set", "state=doing"])
        .assert()
        .success();
    assert!(h.read_task("viaflag.md").contains("state: doing"));
    assert!(h.read_task("viaset.md").contains("state: doing"));
}

#[test]
fn a_relative_path_is_stored_absolute_and_works_from_a_different_cwd() {
    let h = harness();
    let mut add = h.cadet(&[
        "project", "add", "rel", "--path", "relvault", "--prefix", "REL",
    ]);
    add.current_dir(h.root.path());
    add.assert().success();

    let mut from_elsewhere = h.cadet(&["--project", "rel", "add", "a task"]);
    from_elsewhere.current_dir(h.home.path());
    from_elsewhere
        .assert()
        .success()
        .stdout(predicates::str::contains("REL-1"));
}

fn stdout_of(cmd: Command) -> String {
    let mut cmd = cmd;
    let out = cmd.assert().success().get_output().stdout.clone();
    String::from_utf8(out).unwrap()
}

fn byte_column(row: &str, value: &str) -> usize {
    row.find(value)
        .unwrap_or_else(|| panic!("missing {value:?} in row {row:?}"))
}

fn listing_row<'a>(out: &'a str, title: &str) -> &'a str {
    out.lines()
        .find(|line| line.contains(title))
        .unwrap_or_else(|| panic!("missing row for {title:?} in output:\n{out}"))
}

fn assert_listing_columns(
    out: &str,
    expected_rows: &[(String, String, String)],
    priority_column: bool,
) {
    let lines = out.lines().count();
    assert_eq!(lines, expected_rows.len(), "{out:?}");

    let widest_key = expected_rows
        .iter()
        .map(|(key, _, _)| key.len())
        .max()
        .unwrap_or(0)
        .max(10);
    let widest_state = expected_rows
        .iter()
        .map(|(_, state, _)| state.len())
        .max()
        .unwrap_or(0)
        .max(8);
    let expected_state_column = widest_key + 1;
    let expected_title_column =
        expected_state_column + widest_state + 1 + if priority_column { 6 } else { 0 };

    let mut state_columns = Vec::new();
    let mut title_columns = Vec::new();
    for (_, state, title) in expected_rows {
        let row = listing_row(out, title);
        state_columns.push(byte_column(row, state));
        title_columns.push(byte_column(row, title));
    }

    assert!(
        state_columns
            .iter()
            .all(|column| *column == expected_state_column),
        "state columns should all be {expected_state_column}: {state_columns:?}\n{out}"
    );
    assert!(
        title_columns
            .iter()
            .all(|column| *column == expected_title_column),
        "title columns should all be {expected_title_column}: {title_columns:?}\n{out}"
    );
}

/// The line `show` prints for `label`, panicking with the whole output when
/// there is none — a plain `contains("nm")` would pass on a task whose title
/// happened to contain the value, which is exactly the confusion this
/// finding is about.
fn labelled_line(out: &str, label: &str) -> String {
    out.lines()
        .find(|l| l.starts_with(&format!("{label}:")))
        .unwrap_or_else(|| panic!("no `{label}:` line in show output:\n{out}"))
        .to_string()
}

fn value_of(out: &str, label: &str) -> String {
    labelled_line(out, label)
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .to_string()
}

#[test]
fn show_displays_a_custom_fields_value() {
    let h = project_harness_with_field("owner", "str");
    h.cadet(&["add", "owned", "--set", "owner=nm"])
        .assert()
        .success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert_eq!(value_of(&out, "owner"), "nm", "{out}");
}

#[test]
fn show_displays_every_scalar_field_type_readably() {
    let h = project_harness_with_fields(&[
        ("estimate", "int"),
        ("ratio", "float"),
        ("shipped", "bool"),
        ("start", "date"),
    ]);
    h.cadet(&[
        "add",
        "everything",
        "--set",
        "estimate=5",
        "--set",
        "ratio=1.5",
        "--set",
        "shipped=true",
        "--set",
        "start=2026-09-01",
    ])
    .assert()
    .success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert_eq!(value_of(&out, "estimate"), "5", "{out}");
    assert_eq!(value_of(&out, "ratio"), "1.5", "{out}");
    assert_eq!(value_of(&out, "shipped"), "true", "{out}");
    assert_eq!(value_of(&out, "start"), "2026-09-01", "{out}");
}

/// A `list<string>` must read like the `tags` line, not like `List(["ann",
/// "bob"])` — the finding calls out Rust debug output by name.
#[test]
fn show_renders_a_list_field_like_the_tags_line() {
    let h = project_harness_with_field("people", "list<string>");
    h.cadet(&["add", "shared", "--set", "people=ann,bob"])
        .assert()
        .success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert_eq!(value_of(&out, "people"), "ann, bob", "{out}");
    assert!(!out.contains("List("), "no debug formatting: {out}");
    assert!(!out.contains('['), "no debug formatting: {out}");
}

#[test]
fn show_displays_a_non_normal_priority() {
    let h = project_harness();
    h.cadet(&["add", "urgent", "--priority", "high"])
        .assert()
        .success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert_eq!(value_of(&out, "priority"), "high", "{out}");
}

/// `normal` is every task's default, so printing it would put a line on
/// every task that carries no information.
#[test]
fn show_omits_a_normal_priority() {
    let h = project_harness();
    h.cadet(&["add", "ordinary"]).assert().success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert!(!out.contains("priority"), "{out}");
}

#[test]
fn show_survives_a_field_cleared_back_to_nothing() {
    let h = project_harness_with_field("owner", "str");
    h.cadet(&["add", "owned", "--set", "owner=nm"])
        .assert()
        .success();
    h.cadet(&["set", "T-1", "owner="]).assert().success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert!(!out.contains("owner"), "{out}");
}

#[test]
fn ls_shows_a_non_normal_priority() {
    let h = project_harness();
    h.cadet(&["add", "urgent", "--priority", "high"])
        .assert()
        .success();
    h.cadet(&["add", "ordinary"]).assert().success();
    let out = stdout_of(h.cadet(&["ls"]));
    let urgent = out
        .lines()
        .find(|l| l.contains("urgent"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(urgent.contains("high"), "{out}");
    let ordinary = out
        .lines()
        .find(|l| l.contains("ordinary"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(!ordinary.contains("normal"), "{out}");
}

/// The priority column costs a task list nothing when no task has one — the
/// row stays exactly as it was before the column existed.
#[test]
fn ls_stays_compact_when_no_task_has_a_priority() {
    let h = project_harness();
    h.cadet(&["add", "plain"]).assert().success();
    let out = stdout_of(h.cadet(&["ls"]));
    assert_eq!(out, "T-1        todo     plain\n", "{out:?}");
}

#[test]
fn ls_aligns_columns_with_long_keys_and_states_when_priority_is_hidden() {
    let h = project_harness_with_prefix_and_states("LONGPREFIX", &["todo", "reviewing", "done"]);
    for i in 1..=9 {
        h.cadet(&["add", &format!("item-{i:02}")])
            .assert()
            .success();
    }
    h.cadet(&["add", "item-10", "--state", "reviewing"])
        .assert()
        .success();

    let expected = (1..=10)
        .map(|i| {
            (
                format!("LONGPREFIX-{i}"),
                if i == 10 { "reviewing" } else { "todo" }.to_string(),
                format!("item-{i:02}"),
            )
        })
        .collect::<Vec<_>>();
    let out = stdout_of(h.cadet(&["ls"]));
    assert_listing_columns(&out, &expected, false);
}

#[test]
fn ls_aligns_columns_with_long_keys_and_states_when_priority_is_shown() {
    let h = project_harness_with_prefix_and_states("LONGPREFIX", &["todo", "reviewing", "done"]);
    for i in 1..=9 {
        h.cadet(&["add", &format!("item-{i:02}")])
            .assert()
            .success();
    }
    h.cadet(&[
        "add",
        "item-10",
        "--state",
        "reviewing",
        "--priority",
        "high",
    ])
    .assert()
    .success();

    let expected = (1..=10)
        .map(|i| {
            (
                format!("LONGPREFIX-{i}"),
                if i == 10 { "reviewing" } else { "todo" }.to_string(),
                format!("item-{i:02}"),
            )
        })
        .collect::<Vec<_>>();
    let out = stdout_of(h.cadet(&["ls"]));
    assert_listing_columns(&out, &expected, true);
}

#[test]
fn ls_keeps_exact_output_for_fitting_rows_without_priority() {
    let h = project_harness();
    h.cadet(&["add", "first"]).assert().success();
    h.cadet(&["add", "second"]).assert().success();
    let out = stdout_of(h.cadet(&["ls"]));
    assert_eq!(
        out, "T-1        todo     first\nT-2        todo     second\n",
        "{out:?}"
    );
}

#[test]
fn ls_keeps_exact_output_for_fitting_rows_with_priority() {
    let h = project_harness();
    h.cadet(&["add", "urgent", "--priority", "high"])
        .assert()
        .success();
    h.cadet(&["add", "ordinary"]).assert().success();
    let out = stdout_of(h.cadet(&["ls"]));
    assert_eq!(
        out, "T-1        todo     high  urgent\nT-2        todo           ordinary\n",
        "{out:?}"
    );
}

#[test]
fn ls_handles_empty_and_single_row_listings() {
    let empty = project_harness();
    assert_eq!(stdout_of(empty.cadet(&["ls"])), "no tasks\n");

    let single =
        project_harness_with_prefix_and_states("LONGPREFIX", &["todo", "reviewing", "done"]);
    single
        .cadet(&["add", "solo", "--state", "reviewing"])
        .assert()
        .success();
    assert_eq!(
        stdout_of(single.cadet(&["ls"])),
        "LONGPREFIX-1 reviewing solo\n"
    );
}

#[test]
fn ls_json_is_unchanged_for_long_keys_and_states() {
    let h = project_harness_with_prefix_and_states("LONGPREFIX", &["todo", "reviewing", "done"]);
    h.cadet(&[
        "add",
        "json-item",
        "--state",
        "reviewing",
        "--priority",
        "high",
    ])
    .assert()
    .success();

    let output = h.cadet(&["ls", "--json"]).output().unwrap();
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schema_version"], 1);
    let tasks = json["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["project"], "proj");
    assert_eq!(tasks[0]["key"], "LONGPREFIX-1");
    assert_eq!(tasks[0]["title"], "json-item");
    assert_eq!(tasks[0]["state"], "reviewing");
    assert_eq!(tasks[0]["priority"], "high");
}

/// `--force` re-registers a project; it must not silently redefine what a
/// task *is*. Wiping `[[fields]]` strands every value already written under
/// a declaration that no longer exists, and wiping `[workflow]` strands
/// every task in a state that no longer exists.
#[test]
fn force_overwrite_preserves_declared_fields_and_workflow() {
    let h = project_harness_with_field("estimate", "int");
    h.cadet(&["add", "sized", "--set", "estimate=5"])
        .assert()
        .success();
    let path = h.vault.path().join("project.toml");
    let mut toml = std::fs::read_to_string(&path).unwrap();
    toml = toml.replace(
        r#"states = ["todo", "doing", "blocked", "done"]"#,
        r#"states = ["todo", "review", "done"]"#,
    );
    std::fs::write(&path, &toml).unwrap();
    assert!(
        toml.contains("review"),
        "harness must customise the workflow"
    );

    h.cadet(&[
        "project",
        "add",
        "proj",
        "--path",
        h.vault.path().to_str().unwrap(),
        "--force",
    ])
    .assert()
    .success();

    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("estimate"),
        "declarations must survive: {after}"
    );
    assert!(
        after.contains("review"),
        "the workflow must survive: {after}"
    );

    // The symptom, not just the file: an already-written value stays
    // reachable, and a task can still be moved into a customised state.
    h.cadet(&["set", "T-1", "estimate=9"]).assert().success();
    h.cadet(&["mv", "T-1", "review"]).assert().success();
}

/// The three keys `project add` owns are still rewritten — preservation must
/// not turn into "ignores what you asked for".
#[test]
fn force_overwrite_still_rewrites_id_name_and_prefix() {
    let h = project_harness_with_field("estimate", "int");
    h.cadet(&[
        "project",
        "add",
        "proj",
        "--path",
        h.vault.path().to_str().unwrap(),
        "--prefix",
        "ZZ",
        "--name",
        "Renamed",
        "--force",
    ])
    .assert()
    .success();
    let after = std::fs::read_to_string(h.vault.path().join("project.toml")).unwrap();
    assert!(after.contains(r#"prefix = "ZZ""#), "{after}");
    assert!(after.contains(r#"name = "Renamed""#), "{after}");
    assert!(after.contains("estimate"), "{after}");
}

#[test]
fn force_stops_at_a_project_toml_it_cannot_read_and_changes_nothing() {
    for backend in ["markdown", "local-db"] {
        let h = harness();
        let path = h.vault("proj.db");
        let add = [
            "project",
            "add",
            "proj",
            "--backend",
            backend,
            "--path",
            &path,
        ];
        h.cadet(&add).assert().success();
        let config = match backend {
            "markdown" => h.root.path().join("proj.db/project.toml"),
            _ => h.root.path().join("proj.toml"),
        };
        let registry = std::fs::read(h.home().join("config.toml")).unwrap();
        let good = std::fs::read_to_string(&config).unwrap();
        let line = good.lines().count() + 3;
        let one_quote_missing =
            format!("{good}\n# ours\n[[fields]]\nname = \"size\ntype = \"int\"\n");
        for (broken, reason) in [
            (one_quote_missing.into_bytes(), format!("line {}", line + 1)),
            (b"[project]\nname = \"\xff\"\n".to_vec(), "UTF-8".into()),
            (
                good.replace("prefix =", "prefx =").into_bytes(),
                "prefix".into(),
            ),
        ] {
            std::fs::write(&config, &broken).unwrap();
            h.cadet(&add)
                .args(["--prefix", "NEW", "--force"])
                .assert()
                .failure()
                .stderr(predicates::str::contains(config.to_str().unwrap()))
                .stderr(predicates::str::contains(&reason));
            assert_eq!(std::fs::read(&config).unwrap(), broken, "{backend}");
            assert_eq!(
                std::fs::read(h.home().join("config.toml")).unwrap(),
                registry
            );
        }
    }
}

#[test]
fn registering_again_keeps_the_dirs_unless_new_ones_are_given() {
    let h = harness();
    let path = h.vault("alpha");
    let code = h.root.path().join("code");
    std::fs::create_dir(&code).unwrap();
    let selected = || {
        let out = h
            .cadet(&["project", "which"])
            .current_dir(&code)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    for id in ["other", "alpha"] {
        h.cadet(&["project", "add", id, "--path", &h.vault(id)])
            .assert()
            .success();
    }
    let dir = code.canonicalize().unwrap();
    let dir = dir.to_str().unwrap();
    h.cadet(&["project", "dirs", "alpha", "--add", dir])
        .assert()
        .success();
    for change in [
        &["--path", &path, "--name", "Renamed"][..],
        &["--path", &h.vault("elsewhere")],
        &["--path", &h.vault("alpha.db"), "--backend", "local-db"],
    ] {
        h.cadet(&["project", "add", "alpha", "--force"])
            .args(change)
            .assert()
            .success();
        assert!(selected().starts_with("alpha "), "{change:?}");
    }
    h.cadet(&["project", "add", "alpha", "--force"])
        .args(["--backend", "markdown", "--path", &path])
        .args(["--dir", &h.vault("new-code")])
        .assert()
        .success();
    assert!(selected().starts_with("other "), "{}", selected());
}

#[test]
fn an_id_in_use_is_pointed_at_another_place_only_with_force() {
    let h = harness();
    let old = h.vault("old");
    h.cadet(&["project", "add", "alpha", "--path", &old])
        .assert()
        .success();
    h.cadet(&["add", "stays here"]).assert().success();
    let registry = std::fs::read(h.home().join("config.toml")).unwrap();
    for (backend, name) in [("markdown", "new"), ("local-db", "new.db")] {
        let new = h.vault(name);
        let add = [
            "project",
            "add",
            "alpha",
            "--backend",
            backend,
            "--path",
            &new,
        ];
        h.cadet(&add)
            .assert()
            .failure()
            .stderr(predicates::str::contains(format!("{old} (markdown)")))
            .stderr(predicates::str::contains("--force"));
        assert_eq!(
            std::fs::read(h.home().join("config.toml")).unwrap(),
            registry
        );
        assert!(!std::path::Path::new(&new).exists(), "{new}");

        h.cadet(&add)
            .arg("--force")
            .assert()
            .success()
            .stdout(predicates::str::contains(format!(
                "moved project `alpha` to {new} — it was at {old} (markdown)"
            )));
        assert!(std::path::Path::new(&old).join("stays-here.md").exists());
        h.cadet(&["project", "add", "alpha", "--path", &old, "--force"])
            .args(["--backend", "markdown"])
            .assert()
            .success();
        h.cadet(&["show", "1"]).assert().success();
    }
}

#[test]
fn registering_again_stays_at_the_place_unless_another_is_named() {
    for (backend, name) in [("markdown", "mine"), ("local-db", "mine.db")] {
        let h = harness();
        let place = h.vault(name);
        h.cadet(&["project", "root", &h.vault("root")])
            .assert()
            .success();
        h.cadet(&["project", "add", "alpha", "--backend", backend])
            .args(["--path", &place])
            .assert()
            .success();
        h.cadet(&["add", "stays here"]).assert().success();
        h.cadet(&["project", "add", "alpha", "--force", "--name", "New"])
            .assert()
            .success()
            .stdout(predicates::str::contains(format!(
                "updated project `alpha` at {place}"
            )));
        h.cadet(&["project", "ls"])
            .assert()
            .success()
            .stdout(predicates::str::contains(backend))
            .stdout(predicates::str::contains(&place));
        h.cadet(&["show", "1"]).assert().success();
    }
}

#[test]
fn a_registered_place_that_is_missing_is_not_created_anew() {
    for (backend, name, missing) in [
        ("markdown", "mine", "mine"),
        ("markdown", "mine", "mine/project.toml"),
        ("local-db", "mine.db", "mine.db"),
        ("local-db", "mine.db", "mine.toml"),
    ] {
        let h = harness();
        let place = h.vault(name);
        let add = ["project", "add", "alpha", "--force", "--name", "New"];
        h.cadet(&["project", "add", "alpha", "--backend", backend])
            .args(["--path", &place])
            .assert()
            .success();
        let gone = h.vault(missing);
        let real = h.root.path().canonicalize().unwrap().join(missing);
        std::fs::rename(&gone, h.vault("aside")).unwrap();
        let registry = std::fs::read(h.home().join("config.toml")).unwrap();
        for args in [&add[..], &add[..3]] {
            h.cadet(args)
                .assert()
                .failure()
                .stderr(predicates::str::contains(format!(
                    "registered at {place} ({backend}), but {} is missing",
                    real.display()
                )))
                .stderr(predicates::str::contains("--path"));
            assert!(!std::path::Path::new(&gone).exists(), "{gone}");
            let now = std::fs::read(h.home().join("config.toml")).unwrap();
            assert_eq!(now, registry);
        }
        h.cadet(&add)
            .args(["--path", &place])
            .assert()
            .success()
            .stdout(predicates::str::contains("updated project `alpha`"));
        assert!(std::path::Path::new(&gone).exists(), "{gone}");
    }
}

#[test]
fn a_registered_relative_path_stays_as_it_is_written() {
    let h = harness();
    let place = h.vault("mine");
    h.cadet(&["project", "add", "alpha", "--path", &place])
        .assert()
        .success();
    let registry = h.home().join("config.toml");
    let text = std::fs::read_to_string(&registry).unwrap();
    let relative = text.replace(&place, "mine");
    assert_ne!(relative, text);
    std::fs::write(&registry, &relative).unwrap();
    let elsewhere = h.vault("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let add = ["project", "add", "alpha", "--force", "--name", "New"];
    h.cadet(&add)
        .current_dir(&elsewhere)
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "registered at mine (markdown), but /",
        ))
        .stderr(predicates::str::contains("elsewhere/mine is missing"));
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    h.cadet(&add)
        .current_dir(h.root.path())
        .assert()
        .success()
        .stdout(predicates::str::contains("updated project `alpha` at mine"));
    assert_eq!(std::fs::read_to_string(&registry).unwrap(), relative);
}

#[test]
fn another_backend_alone_uses_its_default_place() {
    let h = harness();
    let old = h.vault("mine");
    h.cadet(&["project", "add", "alpha", "--path", &old])
        .assert()
        .success();
    let new = h.home().join("projects").join("alpha.db");
    h.cadet(&[
        "project",
        "add",
        "alpha",
        "--backend",
        "local-db",
        "--force",
    ])
    .assert()
    .success()
    .stdout(predicates::str::contains(format!(
        "moved project `alpha` to {} — it was at {old} (markdown)",
        new.display()
    )));
    assert!(new.is_file());
}

#[test]
fn a_config_that_does_not_change_is_not_rewritten() {
    let h = harness();
    let place = h.vault("mine");
    h.cadet(&["project", "add", "alpha", "--path", &place])
        .assert()
        .success();
    let config = std::path::Path::new(&place).join("project.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    for spelled in [
        text.replace('\n', "\r\n"),
        format!("\u{feff}{text}"),
        format!("{text}# last line without an end"),
    ] {
        std::fs::write(&config, &spelled).unwrap();
        h.cadet(&["project", "add", "alpha", "--force", "--path", &place])
            .assert()
            .success();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), spelled);
    }
}

#[cfg(unix)]
#[test]
fn a_config_that_cannot_be_written_is_named() {
    use std::os::unix::fs::PermissionsExt;

    let h = harness();
    let place = h.vault("mine");
    h.cadet(&["project", "add", "alpha", "--path", &place])
        .assert()
        .success();
    let config = std::path::Path::new(&place).join("project.toml");
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o444)).unwrap();
    for command in [
        &[
            "project", "add", "alpha", "--force", "--path", &place, "--name", "New",
        ][..],
        &["project", "state", "add", "waiting"],
    ] {
        h.cadet(command)
            .assert()
            .failure()
            .stderr(predicates::str::contains(format!(
                "could not write {}",
                config.canonicalize().unwrap().display()
            )));
    }
}

/// The template's `[[fields]]` example is the only on-ramp to the headline
/// feature, so it has to be *correct*, not just present: uncomment it as
/// written and both fields must work.
#[test]
fn the_template_field_example_works_when_uncommented() {
    let h = project_harness();
    let path = h.vault.path().join("project.toml");
    let toml = std::fs::read_to_string(&path).unwrap();
    let (head, example) = toml
        .split_once("# [[fields]]")
        .unwrap_or_else(|| panic!("the template has no [[fields]] example:\n{toml}"));
    let uncommented: String = example
        .lines()
        .map(|l| {
            l.strip_prefix("# ")
                .unwrap_or_else(|| l.strip_prefix('#').unwrap_or(l))
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&path, format!("{head}[[fields]]{uncommented}\n")).unwrap();

    h.cadet(&["add", "sized", "--set", "estimate=3", "--set", "size=m"])
        .assert()
        .success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert_eq!(value_of(&out, "estimate"), "3", "{out}");
    assert_eq!(value_of(&out, "size"), "m", "{out}");
}

/// An enum declared with `choices` used to become an enum with no options,
/// which rejected every value with an empty `expects one of:` list.
#[test]
fn an_enum_declared_with_choices_accepts_its_values() {
    let h = project_harness();
    let path = h.vault.path().join("project.toml");
    let mut toml = std::fs::read_to_string(&path).unwrap();
    toml.push_str("\n[[fields]]\nname = \"size\"\ntype = \"enum\"\nchoices = [\"s\", \"m\"]\n");
    std::fs::write(&path, toml).unwrap();
    h.cadet(&["add", "sized", "--set", "size=m"])
        .assert()
        .success();
    h.cadet(&["add", "bad", "--set", "size=xl"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("s, m"));
}

/// An enum with no options can never be satisfied, so it is a broken
/// declaration rather than a field that rejects everything.
#[test]
fn an_enum_with_no_options_is_a_config_error() {
    let h = project_harness();
    let path = h.vault.path().join("project.toml");
    let mut toml = std::fs::read_to_string(&path).unwrap();
    toml.push_str("\n[[fields]]\nname = \"size\"\ntype = \"enum\"\n");
    std::fs::write(&path, toml).unwrap();
    h.cadet(&["add", "sized", "--set", "size=m"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("size"))
        .stderr(predicates::str::contains("no options"));
}

/// `--priority high --set priority=low` silently yielded `low`. `--set` is
/// already refused when it repeats a name inside itself; the same collision
/// one level out gets the same answer.
#[test]
fn add_rejects_set_colliding_with_a_dedicated_flag() {
    let h = project_harness();
    for args in [
        vec!["add", "a", "--priority", "high", "--set", "priority=low"],
        vec!["add", "b", "--tag", "home", "--set", "tags=work"],
        vec!["add", "c", "--due", "2026-08-10", "--set", "due=2026-09-01"],
        vec!["add", "d", "--state", "doing", "--set", "state=todo"],
        vec!["add", "e", "--set", "title=other"],
    ] {
        let name = args[args.len() - 1].split('=').next().unwrap().to_string();
        h.cadet(&args)
            .assert()
            .failure()
            .stderr(predicates::str::contains(name));
    }
    h.cadet(&["ls", "--all"])
        .assert()
        .success()
        .stdout(predicates::str::contains("no tasks"));
}

#[test]
fn add_still_accepts_set_alongside_an_unrelated_flag() {
    let h = project_harness_with_field("owner", "str");
    h.cadet(&["add", "fine", "--priority", "high", "--set", "owner=nm"])
        .assert()
        .success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert_eq!(value_of(&out, "priority"), "high", "{out}");
    assert_eq!(value_of(&out, "owner"), "nm", "{out}");
}

/// `--set title=` with no positional title is the only way to give a title
/// that starts with a dash, so it must stay legal.
#[test]
fn add_accepts_set_title_when_no_positional_title_is_given() {
    let h = project_harness();
    h.cadet(&["add", "--set", "title=from set"])
        .assert()
        .success();
    let out = stdout_of(h.cadet(&["show", "T-1"]));
    assert!(out.contains("from set"), "{out}");
}

/// `--project bogus` and `CADET_PROJECT=bogus` select a project the same
/// way, so they must fail the same way. `CADET_PROJECT` used to report "no
/// default project set" — false, and it points at the wrong thing to fix.
#[test]
fn a_stale_cadet_project_env_var_names_itself_and_the_known_projects() {
    let e = env();
    let mut c = cadet(&e.home);
    c.env("CADET_PROJECT", "ghost");
    c.arg("ls")
        .assert()
        .failure()
        .stderr(predicates::str::contains("ghost"))
        .stderr(predicates::str::contains("personal"))
        .stderr(predicates::str::contains("CADET_PROJECT"))
        .stderr(predicates::str::contains("no default project set").not());
}

#[test]
fn cadet_project_still_selects_a_real_project() {
    let e = env();
    let mut c = cadet(&e.home);
    c.env("CADET_PROJECT", "personal");
    c.args(["add", "via env"]).assert().success();
    cadet(&e.home)
        .arg("ls")
        .assert()
        .success()
        .stdout(predicates::str::contains("via env"));
}

/// `--project` still wins over the environment.
#[test]
fn an_explicit_project_flag_beats_the_env_var() {
    let h = harness();
    for id in ["alpha", "beta"] {
        h.cadet(&["project", "add", id, "--path", &h.vault(id)])
            .assert()
            .success();
    }
    let mut c = h.cadet(&["--project", "beta", "add", "in beta"]);
    c.env("CADET_PROJECT", "alpha");
    c.assert()
        .success()
        .stdout(predicates::str::contains("BETA-1"));
}

/// The write path already rejects an undeclared state — `mv` and `add
/// --state` both do. `ls --state` returning `no tasks` for a typo reads as
/// "you have none of those", which is a wrong answer rather than an error.
#[test]
fn ls_state_filter_rejects_an_undeclared_state() {
    let h = project_harness();
    h.cadet(&["add", "real"]).assert().success();
    h.cadet(&["ls", "--state", "nonsense"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("nonsense"))
        .stderr(predicates::str::contains("todo"));
    // The same name the write path refuses.
    h.cadet(&["mv", "T-1", "nonsense"]).assert().failure();
}

#[test]
fn ls_state_filter_still_accepts_a_declared_state() {
    let h = project_harness();
    h.cadet(&["add", "real"]).assert().success();
    h.cadet(&["ls", "--state", "todo"])
        .assert()
        .success()
        .stdout(predicates::str::contains("real"));
    h.cadet(&["ls", "--state", "doing"])
        .assert()
        .success()
        .stdout(predicates::str::contains("no tasks"));
}

fn fill_with_notes(dir: &std::path::Path, n: usize) {
    std::fs::create_dir_all(dir).unwrap();
    for i in 0..n {
        std::fs::write(dir.join(format!("note-{i}.md")), "hand written\n").unwrap();
    }
}

#[cfg(unix)]
struct LockedDir {
    root: std::path::PathBuf,
    locked: std::path::PathBuf,
    _tmp: Option<tempfile::TempDir>,
}

#[cfg(unix)]
impl LockedDir {
    fn new() -> Option<Self> {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        Self::lock(root, Some(tmp))
    }

    fn inside(root: &std::path::Path) -> Option<Self> {
        Self::lock(root.to_path_buf(), None)
    }

    fn root(&self) -> &std::path::Path {
        &self.root
    }

    fn locked(&self) -> &std::path::Path {
        &self.locked
    }

    fn lock(root: std::path::PathBuf, tmp: Option<tempfile::TempDir>) -> Option<Self> {
        std::fs::create_dir_all(&root).unwrap();
        let locked = root.join("sub");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("hidden.md"), "hidden\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        match std::fs::read_dir(&locked) {
            Ok(_) => {
                let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
                eprintln!(
                    "skipped: this user reads a 0o000 directory, so the unreadable-directory guard was never exercised"
                );
                None
            }
            Err(_) => Some(Self {
                root,
                locked,
                _tmp: tmp,
            }),
        }
    }
}

#[cfg(unix)]
impl Drop for LockedDir {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.locked, std::fs::Permissions::from_mode(0o755));
    }
}

#[cfg(unix)]
struct LockedFile {
    path: std::path::PathBuf,
}

#[cfg(unix)]
impl LockedFile {
    fn new(path: &std::path::Path) -> Option<Self> {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        match std::fs::read_to_string(path) {
            Ok(_) => {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
                eprintln!(
                    "skipped: this user reads a 0o000 file, so the unreadable-config path was never exercised"
                );
                None
            }
            Err(_) => Some(Self {
                path: path.to_path_buf(),
            }),
        }
    }
}

#[cfg(unix)]
impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o644));
    }
}

#[cfg(unix)]
fn assert_unscannable(stderr: &[u8], locked: &std::path::Path) {
    let stderr = String::from_utf8_lossy(stderr);
    let locked = locked.display().to_string();
    assert!(stderr.contains(&locked), "{stderr}");
    assert!(stderr.contains("cannot scan"), "{stderr}");
    assert!(stderr.contains("Check file permissions"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn project_add_refuses_a_fresh_root_with_an_unreadable_subdirectory() {
    let h = harness();
    let Some(locked) = LockedDir::new() else {
        return;
    };
    let mut cmd = h.cadet(&[
        "project",
        "add",
        "locked",
        "--path",
        locked.root().to_str().unwrap(),
    ]);
    // assert_cmd never attaches a TTY, so this is also the non-interactive
    // path: the timeout is what holds it to refusing rather than blocking on
    // a prompt that can never be answered.
    cmd.timeout(std::time::Duration::from_secs(2));
    let output = cmd.assert().failure().get_output().clone();
    assert_unscannable(&output.stderr, locked.locked());
    assert!(
        !locked.root().join("project.toml").exists(),
        "nothing may be written"
    );
}

#[cfg(unix)]
#[test]
fn project_add_yes_does_not_override_an_unreadable_subdirectory() {
    let h = harness();
    let Some(locked) = LockedDir::new() else {
        return;
    };
    let output = h
        .cadet(&[
            "project",
            "add",
            "locked",
            "--path",
            locked.root().to_str().unwrap(),
            "--yes",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert_unscannable(&output.stderr, locked.locked());
    assert!(
        !locked.root().join("project.toml").exists(),
        "nothing may be written"
    );
}

#[cfg(unix)]
#[test]
fn project_add_force_refuses_an_unreadable_existing_root_without_overwriting() {
    let h = harness();
    let dir = h.root.path().join("existing");
    let project_toml = dir.join("project.toml");
    h.cadet(&[
        "project",
        "add",
        "existing",
        "--path",
        dir.to_str().unwrap(),
    ])
    .assert()
    .success();
    h.cadet(&[
        "project",
        "add",
        "existing",
        "--path",
        dir.to_str().unwrap(),
        "--force",
    ])
    .assert()
    .success();
    let baseline = std::fs::read(&project_toml).unwrap();

    let Some(locked) = LockedDir::inside(&dir) else {
        return;
    };
    let output = h
        .cadet(&[
            "project",
            "add",
            "existing",
            "--path",
            dir.to_str().unwrap(),
            "--force",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert_unscannable(&output.stderr, locked.locked());
    let after = std::fs::read(&project_toml).unwrap();
    assert_eq!(after, baseline, "nothing may be written");
}

#[cfg(unix)]
#[test]
fn project_add_force_with_an_unreadable_project_toml_skips_the_many_notes_prompt() {
    let h = harness();
    let dir = h.root.path().join("unreadable-config");
    let project_toml = dir.join("project.toml");
    fill_with_notes(&dir, 60);
    h.cadet(&[
        "project",
        "add",
        "existing",
        "--path",
        dir.to_str().unwrap(),
        "--yes",
    ])
    .assert()
    .success();
    let baseline = std::fs::read(&project_toml).unwrap();

    let Some(locked_file) = LockedFile::new(&project_toml) else {
        return;
    };
    h.cadet(&[
        "project",
        "add",
        "existing",
        "--path",
        dir.to_str().unwrap(),
        "--force",
    ])
    .assert()
    .failure()
    .stderr(predicates::str::contains("Permission denied"))
    .stderr(predicates::str::contains("markdown files").not());
    drop(locked_file);
    let after = std::fs::read(&project_toml).unwrap();
    assert_eq!(after, baseline, "nothing may be written");
}

#[cfg(unix)]
#[test]
fn project_add_yes_refuses_a_large_root_with_an_unreadable_subdirectory() {
    let h = harness();
    let dir = h.root.path().join("large");
    fill_with_notes(&dir, 51);
    let Some(locked) = LockedDir::inside(&dir) else {
        return;
    };
    let output = h
        .cadet(&[
            "project",
            "add",
            "large",
            "--path",
            dir.to_str().unwrap(),
            "--yes",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert_unscannable(&output.stderr, locked.locked());
    assert!(!dir.join("project.toml").exists(), "nothing may be written");
}

#[cfg(unix)]
#[test]
fn project_add_without_yes_refuses_large_unreadable_roots_before_readability_walk() {
    let h = harness();
    let dir = h.root.path().join("large-unapproved");
    // Load-bearing: all 51 notes sit directly in `dir`, so the bounded walk
    // trips its limit inside the same `read_dir` that only *queues* `sub`.
    // Move them into a subdirectory and the scan error wins the race instead.
    fill_with_notes(&dir, 51);
    let Some(_locked) = LockedDir::inside(&dir) else {
        return;
    };
    h.cadet(&["project", "add", "large", "--path", dir.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(predicates::str::contains("more than 50 markdown files"))
        .stderr(predicates::str::contains("--yes"))
        .stderr(predicates::str::contains("cannot scan").not());
    assert!(!dir.join("project.toml").exists(), "nothing may be written");
}

/// `--path '~'` expands correctly and then makes every `.md` in the user's
/// home directory a task. The expansion is fine; the consequence needs a
/// gate. Refuses outside a TTY rather than prompting into a pipe.
#[test]
fn project_add_refuses_a_folder_already_full_of_notes() {
    let h = harness();
    let dir = h.root.path().join("bignotes");
    fill_with_notes(&dir, 51);
    h.cadet(&["project", "add", "big", "--path", dir.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(predicates::str::contains("50"))
        .stderr(predicates::str::contains("--yes"));
    assert!(!dir.join("project.toml").exists(), "nothing may be written");
}

#[test]
fn project_add_yes_overrides_the_many_notes_guard() {
    let h = harness();
    let dir = h.root.path().join("bignotes");
    fill_with_notes(&dir, 51);
    h.cadet(&[
        "project",
        "add",
        "big",
        "--path",
        dir.to_str().unwrap(),
        "--yes",
    ])
    .assert()
    .success();
    assert!(dir.join("project.toml").exists());
}

#[test]
fn project_add_ignores_a_handful_of_notes() {
    let h = harness();
    let dir = h.root.path().join("smallnotes");
    fill_with_notes(&dir, 3);
    let output = h
        .cadet(&["project", "add", "small", "--path", dir.to_str().unwrap()])
        .assert()
        .success()
        .get_output()
        .clone();
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// A project's own task files must never make it un-re-registerable.
#[test]
fn re_adding_an_existing_project_is_not_blocked_by_its_own_notes() {
    let h = project_harness();
    fill_with_notes(h.vault.path(), 60);
    h.cadet(&[
        "project",
        "add",
        "proj",
        "--path",
        h.vault.path().to_str().unwrap(),
        "--force",
    ])
    .assert()
    .success();
}

/// The dot-entry skip has to match `MarkdownBackend::markdown_files`, or the guard
/// counts files adoption will never look at.
#[test]
fn the_many_notes_guard_ignores_dot_directories() {
    let h = harness();
    let dir = h.root.path().join("dotted");
    fill_with_notes(&dir.join(".obsidian"), 60);
    h.cadet(&["project", "add", "dotted", "--path", dir.to_str().unwrap()])
        .assert()
        .success();
}

/// "Not valid TOML" and "not a valid config" are different sets, and the
/// second is much larger — an enum that spells its options key wrong is
/// valid TOML and an invalid config. `--force` is the repair command, so it
/// must not be the thing that eats exactly the files that need repairing:
/// preserve the document, and let the validation before the write refuse.
#[test]
fn force_overwrite_of_a_config_invalid_project_toml_preserves_it_and_errors() {
    let h = project_harness_with_field("estimate", "int");
    let path = h.vault.path().join("project.toml");
    let mut toml = std::fs::read_to_string(&path).unwrap();
    toml = toml.replace(
        r#"states = ["todo", "doing", "blocked", "done"]"#,
        r#"states = ["todo", "review", "done"]"#,
    );
    // A plausible typo: valid TOML, rejected as a config.
    toml.push_str("\n[[fields]]\nname = \"size\"\ntype = \"enum\"\noptions = [\"s\", \"m\"]\n");
    std::fs::write(&path, &toml).unwrap();

    h.cadet(&[
        "project",
        "add",
        "proj",
        "--path",
        h.vault.path().to_str().unwrap(),
        "--force",
    ])
    .assert()
    .failure()
    .stderr(predicates::str::contains("size"));

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        after, toml,
        "nothing may be written when the result is invalid"
    );
}

/// Review finding 4. `project add --help` said "create its folder", which is
/// wrong for a local-db project — it is one file — and clap propagated the
/// global `--project` into a command group where selecting a project to act on
/// means nothing.
#[test]
fn project_add_help_fits_both_backends_and_drops_the_global_project_flag() {
    let h = harness();
    h.cadet(&["project", "add", "--help"])
        .assert()
        .success()
        .stdout(
            predicates::str::contains("create its folder")
                .not()
                .and(predicates::str::contains("database file"))
                .and(predicates::str::contains("--project").not()),
        );
    // Still there everywhere it means something.
    h.cadet(&["ls", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--project"));
    h.cadet(&["project", "--project", "anything", "ls"])
        .assert()
        .success()
        .stderr(predicates::str::contains("does not apply"));
}

/// The root spelling, which is the one people actually have: `alias c='cadet
/// --project work'` makes every invocation carry the flag, `c project ls`
/// included. Keeping the flag out of `project --help` must not cost that —
/// clap propagates the root global's VALUE into the variant's field, so a
/// guard written for the subcommand position fires here too. A global that
/// does not apply to one subcommand is ignored, not fatal; say so on stderr
/// so it is not silently swallowed either.
#[test]
fn the_global_project_flag_in_root_position_still_works_with_the_project_group() {
    let h = harness();
    h.cadet(&["project", "add", "work", "--backend", "local-db"])
        .assert()
        .success();
    h.cadet(&["--project", "work", "project", "ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("work"))
        .stderr(predicates::str::contains("does not apply"));
}

#[test]
fn a_local_db_project_needs_no_path_and_lands_in_cadet_home() {
    let h = harness();
    h.cadet(&["project", "add", "scratch", "--backend", "local-db"])
        .assert()
        .success();
    assert!(h.home().join("projects").join("scratch.db").exists());
    assert!(h.home().join("projects").join("scratch.toml").exists());
}

#[test]
fn tasks_round_trip_through_a_local_db_project() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "S",
    ])
    .assert()
    .success();
    h.cadet(&["add", "buy milk", "--tag", "errand"])
        .assert()
        .success();
    h.cadet(&["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("S-1").and(predicates::str::contains("buy milk")));
    h.cadet(&["ls", "--tag", "errand"])
        .assert()
        .success()
        .stdout(predicates::str::contains("buy milk"));
    h.cadet(&["done", "S-1"]).assert().success();
    h.cadet(&["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("buy milk").not());
}

#[test]
fn local_db_commands_that_read_tasks_fail_loudly_on_malformed_project_config() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "SCR",
    ])
    .assert()
    .success();
    h.cadet(&["--project", "scratch", "add", "try an idea"])
        .assert()
        .success();
    let config_path = break_local_db_config(h.home(), "scratch");

    for args in [
        &["--project", "scratch", "ls"][..],
        &["--project", "scratch", "show", "SCR-1"][..],
    ] {
        let output = h.cadet(args).output().unwrap();
        assert_malformed_project_config(output, &config_path);
    }
}

#[test]
fn ls_all_projects_groups_tasks_from_every_backend() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "notes",
        "--path",
        &h.vault("notes"),
        "--prefix",
        "NOTE",
    ])
    .assert()
    .success();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "SCR",
    ])
    .assert()
    .success();
    h.cadet(&["--project", "notes", "add", "write it down"])
        .assert()
        .success();
    h.cadet(&["--project", "scratch", "add", "try an idea"])
        .assert()
        .success();
    h.cadet(&["--project", "scratch", "done", "SCR-1"])
        .assert()
        .success();

    h.cadet(&["ls", "--all-projects"])
        .assert()
        .success()
        .stdout(predicates::str::contains("notes:"))
        .stdout(predicates::str::contains("NOTE-1"))
        .stdout(predicates::str::contains("write it down"));

    h.cadet(&["ls", "--all-projects", "--all"])
        .assert()
        .success()
        .stdout(predicates::str::contains("notes:"))
        .stdout(predicates::str::contains("NOTE-1"))
        .stdout(predicates::str::contains("scratch:"))
        .stdout(predicates::str::contains("SCR-1"))
        .stdout(predicates::str::contains("try an idea"));
}

#[test]
fn ls_all_projects_lists_healthy_projects_when_local_db_project_config_is_malformed() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "notes",
        "--path",
        &h.vault("notes"),
        "--prefix",
        "NOTE",
    ])
    .assert()
    .success();
    h.cadet(&["--project", "notes", "add", "Healthy note"])
        .assert()
        .success();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "SCR",
    ])
    .assert()
    .success();
    let config_path = break_local_db_config(h.home(), "scratch");

    let output = h.cadet(&["ls", "--all-projects"]).output().unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("notes:") && stdout.contains("Healthy note"),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("scratch") && stderr.contains(&config_path.display().to_string()),
        "{stderr}"
    );
}

#[test]
fn ls_all_projects_conflicts_with_selecting_one_project() {
    let h = harness();
    h.cadet(&["ls", "--all-projects", "--project", "notes"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("cannot be used with"));
}

#[test]
fn listing_does_not_initialize_git_but_the_first_write_does() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "notes",
        "--path",
        &h.vault("notes"),
        "--prefix",
        "N",
    ])
    .assert()
    .success();
    let repo = h.home().join("repos").join("notes.git");

    h.cadet(&["--project", "notes", "ls"]).assert().success();
    assert!(!repo.exists(), "a read must not initialize the safety net");

    h.cadet(&["--project", "notes", "add", "first"])
        .assert()
        .success();
    assert!(repo.join("HEAD").exists(), "a write must initialize it");
}

#[test]
fn undo_reports_that_a_local_db_project_has_none() {
    let h = harness();
    h.cadet(&["project", "add", "scratch", "--backend", "local-db"])
        .assert()
        .success();
    h.cadet(&["add", "a task"]).assert().success();
    h.cadet(&["undo"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("undo"));
}

#[test]
fn adopt_reports_that_a_local_db_project_has_nothing_to_adopt() {
    let h = harness();
    h.cadet(&["project", "add", "scratch", "--backend", "local-db"])
        .assert()
        .success();
    h.cadet(&["add", "a task"]).assert().success();
    h.cadet(&["adopt"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("adopt"));
}

#[test]
fn the_listing_shows_each_project_backend() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "notes",
        "--path",
        &h.vault("notes"),
        "--prefix",
        "N",
    ])
    .assert()
    .success();
    h.cadet(&["project", "add", "scratch", "--backend", "local-db"])
        .assert()
        .success();
    h.cadet(&["project"])
        .assert()
        .success()
        .stdout(predicates::str::contains("markdown").and(predicates::str::contains("local-db")));
}

#[test]
fn an_unknown_backend_on_the_flag_is_rejected_with_the_choices() {
    let h = harness();
    h.cadet(&["project", "add", "x", "--backend", "telepathy"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("markdown").and(predicates::str::contains("local-db")));
}

#[test]
fn a_markdown_and_a_local_db_project_coexist_with_separate_key_spaces() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "notes",
        "--path",
        &h.vault("notes"),
        "--prefix",
        "N",
    ])
    .assert()
    .success();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "S",
    ])
    .assert()
    .success();
    h.cadet(&["--project", "notes", "add", "a note task"])
        .assert()
        .success();
    h.cadet(&["--project", "scratch", "add", "a scratch task"])
        .assert()
        .success();
    h.cadet(&["--project", "notes", "ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("N-1").and(predicates::str::contains("scratch").not()));
    h.cadet(&["--project", "scratch", "ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("S-1"));
}

/// Directory-associated projects: a command run from inside a configured
/// directory selects that project without `--project`.
#[test]
fn a_configured_directory_selects_its_project() {
    let h = harness();
    h.cadet(&["project", "root", h.root.path().to_str().unwrap()])
        .assert()
        .success();
    let repo = h.root.path().join("code").join("cadet");
    std::fs::create_dir_all(repo.join("crates").join("cli")).unwrap();
    h.cadet(&["project", "add", "general", "--prefix", "GEN"])
        .assert()
        .success();
    h.cadet(&[
        "project",
        "add",
        "cadet",
        "--prefix",
        "CAD",
        "--dir",
        repo.to_str().unwrap(),
    ])
    .assert()
    .success();

    let mut from_repo = h.cadet(&["add", "inside"]);
    from_repo.current_dir(&repo);
    from_repo
        .assert()
        .success()
        .stdout(predicates::str::contains("CAD-1"));

    // A subdirectory counts: configuring a repo root covers everything in it.
    let mut nested = h.cadet(&["add", "nested"]);
    nested.current_dir(repo.join("crates").join("cli"));
    nested
        .assert()
        .success()
        .stdout(predicates::str::contains("CAD-2"));

    // Anywhere else still gets the default.
    let mut outside = h.cadet(&["add", "elsewhere"]);
    outside.current_dir(h.home.path());
    outside
        .assert()
        .success()
        .stdout(predicates::str::contains("GEN-1"));
}

/// An explicit selector always beats a directory the user merely happens to
/// be standing in.
#[test]
fn a_flag_and_the_env_var_both_beat_a_matching_directory() {
    let h = harness();
    h.cadet(&["project", "root", h.root.path().to_str().unwrap()])
        .assert()
        .success();
    let repo = h.root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    h.cadet(&["project", "add", "general", "--prefix", "GEN"])
        .assert()
        .success();
    h.cadet(&[
        "project",
        "add",
        "cadet",
        "--prefix",
        "CAD",
        "--dir",
        repo.to_str().unwrap(),
    ])
    .assert()
    .success();

    let mut flagged = h.cadet(&["--project", "general", "add", "by flag"]);
    flagged.current_dir(&repo);
    flagged
        .assert()
        .success()
        .stdout(predicates::str::contains("GEN-1"));

    let mut env = h.cadet(&["add", "by env"]);
    env.current_dir(&repo).env("CADET_PROJECT", "general");
    env.assert()
        .success()
        .stdout(predicates::str::contains("GEN-2"));
}

/// Two projects claiming the same directory is ambiguous. Guessing would
/// silently write into the wrong one.
#[test]
fn two_projects_claiming_one_directory_is_an_error_naming_both() {
    let h = harness();
    h.cadet(&["project", "root", h.root.path().to_str().unwrap()])
        .assert()
        .success();
    let repo = h.root.path().join("shared");
    std::fs::create_dir_all(&repo).unwrap();
    for id in ["alpha", "beta"] {
        h.cadet(&[
            "project",
            "add",
            id,
            "--prefix",
            &id[..3].to_uppercase(),
            "--dir",
            repo.to_str().unwrap(),
        ])
        .assert()
        .success();
    }
    let mut ambiguous = h.cadet(&["add", "which one"]);
    ambiguous.current_dir(&repo);
    ambiguous.assert().failure().stderr(
        predicates::str::contains("alpha")
            .and(predicates::str::contains("beta"))
            .and(predicates::str::contains("more than one project")),
    );
}

/// `project dirs` inspects and edits the list, and `project which` reports
/// the same answer the real commands act on.
#[test]
fn project_dirs_round_trips_and_which_reports_the_source() {
    let h = harness();
    h.cadet(&["project", "root", h.root.path().to_str().unwrap()])
        .assert()
        .success();
    let repo = h.root.path().join("later");
    std::fs::create_dir_all(&repo).unwrap();
    h.cadet(&["project", "add", "solo", "--prefix", "SOL"])
        .assert()
        .success();

    h.cadet(&["project", "dirs", "solo"])
        .assert()
        .success()
        .stdout(predicates::str::contains("(none)"));

    h.cadet(&["project", "dirs", "solo", "--add", repo.to_str().unwrap()])
        .assert()
        .success();

    let mut which = h.cadet(&["project", "which"]);
    which.current_dir(&repo);
    which
        .assert()
        .success()
        .stdout(predicates::str::contains("solo").and(predicates::str::contains("cwd matches")));

    h.cadet(&["project", "dirs", "solo", "--rm", repo.to_str().unwrap()])
        .assert()
        .success();
    h.cadet(&["project", "dirs", "solo"])
        .assert()
        .success()
        .stdout(predicates::str::contains("(none)"));
}

#[test]
fn a_registry_with_no_directories_preserves_its_shape() {
    let h = harness();
    h.cadet(&["project", "root", h.root.path().to_str().unwrap()])
        .assert()
        .success();
    h.cadet(&["project", "add", "only", "--prefix", "ONL"])
        .assert()
        .success();
    let mut add = h.cadet(&["add", "a task"]);
    add.current_dir(h.root.path());
    add.assert()
        .success()
        .stdout(predicates::str::contains("ONL-1"));
    // And the stored registry gains no `dirs` key at all.
    let raw = std::fs::read_to_string(h.home.path().join("config.toml")).unwrap();
    assert!(!raw.contains("dirs"), "{raw}");
}

fn project_toml(e: &Env) -> String {
    std::fs::read_to_string(e.vault.join("project.toml")).unwrap()
}

#[test]
fn state_ls_shows_the_declared_order_and_marks_initial_and_terminal() {
    let e = env();
    cadet(&e.home)
        .args(["project", "state", "ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("todo  (initial)"))
        .stdout(predicates::str::contains("done  (terminal)"));
}

#[test]
fn state_add_places_a_state_where_asked() {
    let e = env();
    cadet(&e.home)
        .args(["project", "state", "add", "review", "--after", "doing"])
        .assert()
        .success();
    let raw = project_toml(&e);
    assert!(
        raw.contains(r#"states = ["todo", "doing", "review", "blocked", "done"]"#),
        "{raw}"
    );
}

#[test]
fn state_add_refuses_a_name_that_is_already_a_state() {
    let e = env();
    cadet(&e.home)
        .args(["project", "state", "add", "todo"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("already a state"));
}

#[cfg(target_os = "macos")]
#[test]
fn state_rm_moves_tasks_added_while_the_destination_prompt_is_open() {
    for backend in ["markdown", "local-db"] {
        let h = harness();
        let path = h.vault("tasks");
        h.cadet(&[
            "project",
            "add",
            "proj",
            "--backend",
            backend,
            "--path",
            &path,
            "--prefix",
            "T",
        ])
        .assert()
        .success();
        h.cadet(&["add", "first", "--state", "doing"])
            .assert()
            .success();
        let mut expect = std::process::Command::new("/usr/bin/expect");
        shared::isolate(&mut expect);
        Command::from_std(expect)
            .env("CADET_HOME", h.home())
            .env("CADET_BIN", assert_cmd::cargo::cargo_bin("cadet"))
            .timeout(std::time::Duration::from_secs(15))
            .args(["-f", "-"])
            .write_stdin(
                r#"
set timeout 5
spawn $env(CADET_BIN) project state rm doing
expect {
    "Move them to which state?" {}
    timeout {error "timed out waiting for the destination prompt"}
    eof {error "state removal exited before asking for a destination"}
}
# Keep stderr in the pipe so Tcl does not need a temporary file.
puts [exec $env(CADET_BIN) add second --state doing 2>@1]
send "todo\r"
expect {
    eof {}
    timeout {error "state removal did not exit after the destination response"}
}
set result [wait]
if {[llength $result] != 4 || [lindex $result 2] != 0 || [lindex $result 3] != 0} {
    error "state removal child failed: $result"
}
"#,
            )
            .assert()
            .success();
        for key in ["T-1", "T-2"] {
            let shown = stdout_of(h.cadet(&["show", key, "--json"]));
            let task: Value = serde_json::from_str(&shown).unwrap();
            assert_eq!(task["task"]["state"], "todo", "{backend} {key}");
        }
    }
}

#[test]
fn state_rm_with_no_tasks_in_it_just_removes_it() {
    let e = env();
    cadet(&e.home)
        .args(["project", "state", "rm", "blocked"])
        .assert()
        .success();
    let raw = project_toml(&e);
    assert!(!raw.contains("blocked"), "{raw}");
    assert!(
        raw.contains("[[fields]]") || raw.contains("# [[fields]]"),
        "{raw}"
    );
}

#[test]
fn state_rm_refuses_non_interactively_while_tasks_hold_it_and_changes_nothing() {
    let e = env();
    cadet(&e.home).args(["add", "stuck"]).assert().success();
    cadet(&e.home)
        .args(["mv", "PERS-1", "blocked"])
        .assert()
        .success();
    let before = project_toml(&e);

    cadet(&e.home)
        .args(["project", "state", "rm", "blocked"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("--move-to"));

    assert_eq!(project_toml(&e), before, "a refusal must change nothing");
    cadet(&e.home)
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("blocked"));
}

#[test]
fn state_rm_with_move_to_migrates_the_tasks_then_removes_the_state() {
    let e = env();
    for t in ["one", "two"] {
        cadet(&e.home).args(["add", t]).assert().success();
    }
    for k in ["PERS-1", "PERS-2"] {
        cadet(&e.home).args(["mv", k, "blocked"]).assert().success();
    }
    cadet(&e.home)
        .args(["project", "state", "rm", "blocked", "--move-to", "doing"])
        .assert()
        .success()
        .stdout(predicates::str::contains("moved 2 task(s)"));

    assert!(!project_toml(&e).contains("blocked"));
    cadet(&e.home)
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("doing").and(predicates::str::contains("blocked").not()));
}

#[test]
fn state_rm_refuses_an_unknown_state_and_the_initial_one() {
    let e = env();
    cadet(&e.home)
        .args(["project", "state", "rm", "ghost"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("unknown state"));
    cadet(&e.home)
        .args(["project", "state", "rm", "todo"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("new tasks start"));
}

#[test]
fn state_rm_rejects_an_undeclared_move_to_target_before_touching_anything() {
    let e = env();
    cadet(&e.home).args(["add", "stuck"]).assert().success();
    cadet(&e.home)
        .args(["mv", "PERS-1", "blocked"])
        .assert()
        .success();
    let before = project_toml(&e);
    cadet(&e.home)
        .args(["project", "state", "rm", "blocked", "--move-to", "ghost"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("unknown state"));
    assert_eq!(project_toml(&e), before);
}

#[test]
fn state_rename_moves_every_task_that_holds_it() {
    let e = env();
    cadet(&e.home).args(["add", "one"]).assert().success();
    cadet(&e.home)
        .args(["mv", "PERS-1", "blocked"])
        .assert()
        .success();
    cadet(&e.home)
        .args(["project", "state", "rename", "blocked", "waiting"])
        .assert()
        .success();

    let raw = project_toml(&e);
    assert!(raw.contains("waiting"), "{raw}");
    assert!(!raw.contains("blocked"), "{raw}");
    cadet(&e.home)
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("waiting"));
    // The task is not stranded: an ordinary write still works on it.
    cadet(&e.home)
        .args(["mv", "PERS-1", "todo"])
        .assert()
        .success();
}

#[test]
fn state_rename_refuses_a_name_already_in_use() {
    let e = env();
    cadet(&e.home)
        .args(["project", "state", "rename", "blocked", "done"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("already exists"));
}

#[test]
fn set_default_makes_new_projects_inherit_the_workflow() {
    let h = harness();
    h.cadet(&["project", "add", "a", "--path", &h.vault("a")])
        .assert()
        .success();
    h.cadet(&["project", "state", "add", "review", "--after", "doing", "a"])
        .assert()
        .success();
    h.cadet(&["project", "state", "set-default", "a"])
        .assert()
        .success();

    let registry = std::fs::read_to_string(h.home().join("config.toml")).unwrap();
    assert!(registry.contains("[workflow]"), "{registry}");

    h.cadet(&["project", "add", "b", "--path", &h.vault("b")])
        .assert()
        .success();
    let raw =
        std::fs::read_to_string(std::path::Path::new(&h.vault("b")).join("project.toml")).unwrap();
    assert!(
        raw.contains("review"),
        "the new project must inherit: {raw}"
    );
}

#[test]
fn a_project_created_without_a_registry_workflow_still_gets_the_template() {
    let h = harness();
    h.cadet(&["project", "add", "a", "--path", &h.vault("a")])
        .assert()
        .success();
    let raw =
        std::fs::read_to_string(std::path::Path::new(&h.vault("a")).join("project.toml")).unwrap();
    assert!(
        raw.contains(r#"states = ["todo", "doing", "blocked", "done"]"#),
        "{raw}"
    );
}

#[test]
fn doctor_reports_a_stranded_task_and_repair_state_frees_it() {
    let e = env();
    cadet(&e.home).args(["add", "stuck"]).assert().success();
    cadet(&e.home)
        .args(["mv", "PERS-1", "blocked"])
        .assert()
        .success();
    // A hand edit — exactly what the `state rm` command exists to prevent,
    // and what a pull from another machine can do anyway.
    let cfg = project_toml(&e).replace(
        r#"states = ["todo", "doing", "blocked", "done"]"#,
        r#"states = ["todo", "doing", "done"]"#,
    );
    std::fs::write(e.vault.join("project.toml"), cfg).unwrap();

    cadet(&e.home)
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicates::str::contains("stranded: 1"))
        .stdout(predicates::str::contains("blocked"));
    cadet(&e.home)
        .args(["mv", "PERS-1", "todo"])
        .assert()
        .failure();

    cadet(&e.home)
        .args(["doctor", "repair-state", "blocked", "todo"])
        .assert()
        .success()
        .stdout(predicates::str::contains("moved 1 task(s)"));

    cadet(&e.home)
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicates::str::contains("stranded").not());
    cadet(&e.home)
        .args(["mv", "PERS-1", "doing"])
        .assert()
        .success();
}

#[test]
fn ls_groups_tasks_by_the_declared_state_order() {
    let e = env();
    for t in ["first", "second"] {
        cadet(&e.home).args(["add", t]).assert().success();
    }
    cadet(&e.home)
        .args(["mv", "PERS-1", "blocked"])
        .assert()
        .success();
    let out = cadet(&e.home).arg("ls").assert().success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    let todo_at = stdout.find("PERS-2").unwrap();
    let blocked_at = stdout.find("PERS-1").unwrap();
    assert!(todo_at < blocked_at, "todo must precede blocked:\n{stdout}");
}

fn day(offset: i64) -> String {
    jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .date()
        .checked_add(jiff::Span::new().days(offset))
        .unwrap()
        .to_string()
}

#[test]
fn due_buckets_select_the_right_tasks() {
    let e = env();
    for (title, offset) in [("past", -3), ("now", 0), ("soon", 3), ("later", 30)] {
        cadet(&e.home)
            .args(["add", title, "--due", &day(offset)])
            .assert()
            .success();
    }
    cadet(&e.home).args(["add", "undated"]).assert().success();

    let out = |bucket: &str| {
        let a = cadet(&e.home)
            .args(["ls", "--due", bucket])
            .assert()
            .success();
        String::from_utf8_lossy(&a.get_output().stdout).to_string()
    };

    let today = out("today");
    assert!(today.contains("now"), "{today}");
    assert!(
        !today.contains("past") && !today.contains("soon"),
        "{today}"
    );

    let overdue = out("overdue");
    assert!(overdue.contains("past"), "{overdue}");
    assert!(!overdue.contains("now"), "{overdue}");

    let week = out("week");
    assert!(week.contains("now") && week.contains("soon"), "{week}");
    assert!(!week.contains("past") && !week.contains("later"), "{week}");

    for b in ["today", "week", "overdue"] {
        assert!(
            !out(b).contains("undated"),
            "bucket {b} matched an undated task"
        );
    }
}

#[test]
fn due_bucket_and_explicit_bounds_are_refused_together() {
    let e = env();
    cadet(&e.home)
        .args(["ls", "--due", "today", "--due-before", "2030-01-01"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("one or the other"));
}

#[test]
fn add_accepts_a_relative_due_date() {
    let e = env();
    cadet(&e.home)
        .args(["add", "soon", "--due", "+7d"])
        .assert()
        .success();
    cadet(&e.home)
        .args(["show", "PERS-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains(day(7)));
}

#[test]
fn set_accepts_and_resolves_the_same_due_shorthand_as_add() {
    let e = env();
    cadet(&e.home).args(["add", "soon"]).assert().success();
    cadet(&e.home)
        .args(["set", "PERS-1", "due=tomorrow"])
        .assert()
        .success();
    cadet(&e.home)
        .args(["show", "PERS-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains(day(1)));
}

#[test]
fn due_bounds_normalize_calendar_valid_input_before_filtering() {
    let e = env();
    cadet(&e.home)
        .args(["add", "bounded", "--due", "2026-08-10"])
        .assert()
        .success();
    cadet(&e.home)
        .args(["ls", "--due-before", "20260811"])
        .assert()
        .success()
        .stdout(predicates::str::contains("bounded"));
}

#[test]
fn add_rejects_a_due_value_that_is_neither_a_date_nor_an_offset() {
    let e = env();
    cadet(&e.home)
        .args(["add", "x", "--due", "banana"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("tomorrow"));
}

#[test]
fn a_failed_add_still_runs_reconciliation() {
    let e = env();
    std::fs::write(
        e.vault.join("note.md"),
        "---\nstate: todo\ntitle: Hand made\n---\nbody\n",
    )
    .unwrap();

    cadet(&e.home)
        .args(["add", "invalid", "--due", "banana"])
        .assert()
        .failure()
        .stderr(
            predicates::str::contains("ready to adopt").and(predicates::str::contains("tomorrow")),
        );
}

#[test]
fn a_default_due_applies_and_the_project_beats_the_global() {
    let e = env();
    let registry = e.home.join("config.toml");
    let mut raw = std::fs::read_to_string(&registry).unwrap();
    raw.push_str("\n[defaults]\ndue = \"+3d\"\n");
    std::fs::write(&registry, raw).unwrap();

    cadet(&e.home)
        .args(["add", "from global"])
        .assert()
        .success();
    cadet(&e.home)
        .args(["show", "PERS-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains(day(3)));

    let cfg = e.vault.join("project.toml");
    let mut raw = std::fs::read_to_string(&cfg).unwrap();
    raw.push_str("\n[defaults]\ndue = \"tomorrow\"\n");
    std::fs::write(&cfg, raw).unwrap();

    cadet(&e.home)
        .args(["add", "from project"])
        .assert()
        .success();
    cadet(&e.home)
        .args(["show", "PERS-2"])
        .assert()
        .success()
        .stdout(predicates::str::contains(day(1)));

    cadet(&e.home)
        .args(["add", "explicit", "--due", "+10d"])
        .assert()
        .success();
    cadet(&e.home)
        .args(["show", "PERS-3"])
        .assert()
        .success()
        .stdout(predicates::str::contains(day(10)));

    cadet(&e.home)
        .args(["add", "none", "--no-due"])
        .assert()
        .success();
    cadet(&e.home)
        .args(["show", "PERS-4"])
        .assert()
        .success()
        .stdout(predicates::str::contains("due").not());
}

#[test]
fn a_registry_with_no_defaults_table_creates_undated_tasks() {
    let e = env();
    cadet(&e.home).args(["add", "plain"]).assert().success();
    cadet(&e.home)
        .args(["show", "PERS-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("due").not());
}

#[test]
fn a_malformed_default_due_is_a_loud_error() {
    let e = env();
    let registry = e.home.join("config.toml");
    let mut raw = std::fs::read_to_string(&registry).unwrap();
    raw.push_str("\n[defaults]\ndue = \"next tuesday\"\n");
    std::fs::write(&registry, raw).unwrap();
    cadet(&e.home)
        .args(["add", "x"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("defaults"));
}

#[test]
fn done_and_rm_take_many_keys_and_leave_one_commit_each() {
    let h = project_harness();
    for t in ["a", "b", "c", "d"] {
        h.cadet(&["add", t]).assert().success();
    }
    let before = commit_count(&h);
    h.cadet(&["done", "T-1", "T-2"])
        .assert()
        .success()
        .stdout(predicates::str::contains("T-1 done").and(predicates::str::contains("T-2 done")));
    assert_eq!(commit_count(&h) - before, 1, "one commit for the batch");

    let before = commit_count(&h);
    h.cadet(&["rm", "T-3", "T-4"]).assert().success();
    assert_eq!(commit_count(&h) - before, 1, "one commit for the batch");
    h.cadet(&["ls", "--all"])
        .assert()
        .success()
        .stdout(predicates::str::contains("T-3").not());
}

#[test]
fn a_bad_key_anywhere_in_a_batch_leaves_every_task_untouched() {
    let e = env();
    for t in ["a", "b"] {
        cadet(&e.home).args(["add", t]).assert().success();
    }
    cadet(&e.home)
        .args(["done", "PERS-1", "PERS-9"])
        .assert()
        .failure();
    cadet(&e.home)
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("done").not());

    cadet(&e.home)
        .args(["rm", "PERS-1", "PERS-9"])
        .assert()
        .failure();
    cadet(&e.home)
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("PERS-1"));
}

#[test]
fn naming_one_task_twice_in_a_batch_writes_it_once() {
    let h = project_harness();
    h.cadet(&["add", "only"]).assert().success();
    let before = commit_count(&h);
    let out = h.cadet(&["done", "T-1", "T-1"]).assert().success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    assert_eq!(stdout.matches("T-1 done").count(), 1, "{stdout}");
    assert_eq!(commit_count(&h) - before, 1);
}

#[test]
fn a_single_key_batch_keeps_the_original_commit_messages() {
    let h = project_harness();
    h.cadet(&["add", "one"]).assert().success();
    h.cadet(&["add", "two"]).assert().success();
    h.cadet(&["done", "T-1"]).assert().success();
    h.cadet(&["rm", "T-2"]).assert().success();

    let repo_dir = h.home.path().join("repos").join("proj.git");
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&repo_dir)
        .arg("--work-tree")
        .arg(h.vault.path())
        .args(["log", "--format=%s"])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(log.contains("T-1 -> done"), "{log}");
    assert!(log.contains("remove T-2"), "{log}");
}

/// A script that records that it ran, so "the editor was never launched" is
/// an assertion rather than an assumption.
fn fake_editor(dir: &std::path::Path, body: &str) -> String {
    let path = dir.join("fake-editor.sh");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\ntouch \"{}\"\n{body}\n",
            dir.join("ran").display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_str().unwrap().to_string()
}

#[test]
fn edit_opens_the_task_file_and_records_the_change() {
    let h = project_harness();
    h.cadet(&["add", "editable"]).assert().success();
    let scratch = tempfile::tempdir().unwrap();
    let editor = fake_editor(
        scratch.path(),
        "sed -e 's/^priority: normal/priority: high/' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"",
    );

    let before = commit_count(&h);
    h.cadet(&["edit", "T-1"])
        .env("EDITOR", &editor)
        .assert()
        .success();
    assert!(scratch.path().join("ran").exists(), "the editor must run");
    assert_eq!(commit_count(&h) - before, 1);
    h.cadet(&["show", "T-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("high"));
}

#[test]
fn edit_on_a_local_db_project_refuses_without_launching_an_editor() {
    let h = harness();
    h.cadet(&["project", "add", "scratch", "--backend", "local-db"])
        .assert()
        .success();
    h.cadet(&["--project", "scratch", "add", "x"])
        .assert()
        .success();
    let scratch = tempfile::tempdir().unwrap();
    let editor = fake_editor(scratch.path(), "");

    h.cadet(&["--project", "scratch", "edit", "SCRA-1"])
        .env("EDITOR", &editor)
        .assert()
        .failure()
        .stderr(predicates::str::contains("edit"));
    assert!(
        !scratch.path().join("ran").exists(),
        "an unsupported backend must not launch an editor"
    );
}

#[test]
fn edit_refuses_text_that_is_no_longer_a_task_and_keeps_copy() {
    let h = project_harness();
    h.cadet(&["add", "keep me"]).assert().success();
    let task_file = std::fs::read_dir(&h.vault)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "md"))
        .unwrap();
    let before_bytes = std::fs::read(&task_file).unwrap();

    let scratch = tempfile::tempdir().unwrap();
    let editor = fake_editor(
        scratch.path(),
        "printf 'just some words, no frontmatter\\n' > \"$1\"",
    );
    h.cadet(&["edit", "T-1"])
        .env("EDITOR", &editor)
        .assert()
        .failure()
        .stderr(
            predicates::str::contains("no longer a task").and(predicates::str::contains("edits/")),
        );
    assert_eq!(std::fs::read(&task_file).unwrap(), before_bytes);

    let editor_unclosed = fake_editor(
        scratch.path(),
        "sed '0,/^---$/!{/^---$/d;}' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"",
    );
    h.cadet(&["edit", "T-1"])
        .env("EDITOR", &editor_unclosed)
        .assert()
        .failure()
        .stderr(
            predicates::str::contains("no longer a task").and(predicates::str::contains("edits/")),
        );
    assert_eq!(std::fs::read(&task_file).unwrap(), before_bytes);
}

fn body_of(e: &Env, key: &str, body: &str) {
    let f = std::fs::read_dir(&e.vault)
        .unwrap()
        .filter_map(|d| {
            let p = d.unwrap().path();
            let s = std::fs::read_to_string(&p).ok()?;
            s.contains(&format!("key: {key}")).then_some((p, s))
        })
        .next()
        .unwrap();
    std::fs::write(&f.0, format!("{}{body}", f.1)).unwrap();
}

#[test]
fn show_prints_a_multi_line_body_across_the_lines_its_author_wrote() {
    let e = env();
    cadet(&e.home)
        .args(["add", "with a body"])
        .assert()
        .success();
    body_of(&e, "PERS-1", "first para\n\n- bullet one\n- bullet two\n");

    cadet(&e.home)
        .args(["show", "PERS-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "first para\n\n- bullet one\n- bullet two",
        ));
}

#[test]
fn show_escapes_a_carriage_return_in_a_body_and_keeps_the_line_break_after_it() {
    let e = env();
    cadet(&e.home)
        .args(["add", "with a body"])
        .assert()
        .success();
    body_of(&e, "PERS-1", "keep\rOVERWRITE\nsecond line\n");

    cadet(&e.home)
        .args(["show", "PERS-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "keep\\u{000D}OVERWRITE\nsecond line",
        ));
}

#[test]
fn ls_escapes_a_control_character_in_a_hand_written_state() {
    let e = env();
    cadet(&e.home).args(["add", "alpha"]).assert().success();
    std::fs::write(
        e.vault.join("hider.md"),
        "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5FAV\nkey: PERS-9\ntitle: hider\n\
         state: \"todo\u{001B}[2J\"\ncreated: 2026-01-01T00:00:00Z\n\
         updated: 2026-01-01T00:00:00Z\n---\n",
    )
    .unwrap();

    cadet(&e.home)
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("todo\\u{001B}[2J"));
}

#[cfg(unix)]
#[test]
fn project_state_rename_refuses_while_the_scan_is_rejected() {
    let e = env();
    cadet(&e.home).args(["add", "keeper"]).assert().success();
    cadet(&e.home).args(["add", "second"]).assert().success();
    let Some(_locked) = LockedFile::new(
        &e.vault.join(
            std::fs::read_dir(&e.vault)
                .unwrap()
                .map(|d| d.unwrap().file_name())
                .find(|n| n.to_string_lossy().contains("keeper"))
                .unwrap(),
        ),
    ) else {
        return;
    };

    cadet(&e.home)
        .args(["project", "state", "rename", "todo", "parked"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "the scan is incomplete, so the tasks in `todo` cannot be enumerated",
        ));

    let toml = std::fs::read_to_string(e.vault.join("project.toml")).unwrap();
    assert!(toml.contains("\"todo\""), "{toml}");
}

#[cfg(unix)]
#[test]
fn a_mutating_command_still_names_the_hidden_duplicate_while_the_scan_is_rejected() {
    let e = env_at_the_key_ceiling();
    cadet(&e.home).args(["ls"]).assert().success();
    let Some(_locked) = LockedFile::new(
        &e.vault.join(
            std::fs::read_dir(&e.vault)
                .unwrap()
                .map(|d| d.unwrap().file_name())
                .find(|n| n.to_string_lossy().contains("oat"))
                .unwrap(),
        ),
    ) else {
        return;
    };

    cadet(&e.home)
        .args(["set", "PERS-4294967295", "priority=high"])
        .assert()
        .success()
        .stderr(predicates::str::contains(THEIRS_HIDDEN));
}

#[test]
fn ls_and_show_json_omit_metadata_when_fresh_and_report_incomplete_warnings() {
    let h = harness();
    let vault = h.vault("notes");
    h.cadet(&["project", "add", "notes", "--path", &vault, "--prefix", "N"])
        .assert()
        .success();
    h.cadet(&["add", "Fresh task"]).assert().success();
    h.cadet(&["add", "Unreadable task"]).assert().success();

    let ls_out = h
        .cadet(&["ls", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let ls_val: serde_json::Value = serde_json::from_slice(&ls_out).unwrap();
    assert!(ls_val.get("cached").is_none(), "{ls_val}");
    assert!(ls_val.get("as_of").is_none(), "{ls_val}");
    assert!(ls_val.get("warnings").is_none(), "{ls_val}");

    let show_out = h
        .cadet(&["show", "N-1", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let show_val: serde_json::Value = serde_json::from_slice(&show_out).unwrap();
    assert!(show_val.get("cached").is_none(), "{show_val}");
    assert!(show_val.get("as_of").is_none(), "{show_val}");
    assert!(show_val.get("warnings").is_none(), "{show_val}");

    let unreadable = std::fs::read_dir(&vault)
        .unwrap()
        .map(|d| d.unwrap().path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("unreadable"))
        })
        .unwrap();
    let Some(_locked) = LockedFile::new(&unreadable) else {
        return;
    };
    let partial_out = h
        .cadet(&["ls", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let partial_val: serde_json::Value = serde_json::from_slice(&partial_out).unwrap();
    assert!(partial_val.get("cached").is_none(), "{partial_val}");
    assert!(partial_val.get("as_of").is_none(), "{partial_val}");
    let warnings = partial_val["warnings"]
        .as_array()
        .expect("warnings should be present");
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains("unreadable"))),
        "{partial_val}"
    );
}

fn backup_sqlite(src: &std::path::Path, dst: &std::path::Path) {
    let _ = std::fs::remove_file(dst);
    let conn = rusqlite::Connection::open(src).unwrap();
    conn.execute("VACUUM INTO ?1", [dst.to_str().unwrap()])
        .unwrap();
}

fn restore_sqlite(backup: &std::path::Path, dst: &std::path::Path) {
    for suffix in ["-wal", "-shm"] {
        let sidecar = std::path::PathBuf::from(format!("{}{}", dst.display(), suffix));
        let _ = std::fs::remove_file(sidecar);
    }
    std::fs::copy(backup, dst).unwrap();
}

fn listed_keys(h: &Harness) -> Vec<String> {
    let out = h
        .cadet(&["ls", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let val: Value = serde_json::from_slice(&out).unwrap();
    val["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn local_db_restore_from_backup_replaces_list_and_keeps_high_water() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "S",
    ])
    .assert()
    .success();

    for i in 1..=20 {
        h.cadet(&["add", &format!("Task {i}")]).assert().success();
    }
    let expected_20: Vec<String> = (1..=20).map(|i| format!("S-{i}")).collect();
    assert_eq!(listed_keys(&h), expected_20);

    let db = h.home().join("projects/scratch.db");
    let backup = h.root.path().join("backup.db");
    backup_sqlite(&db, &backup);

    for i in 21..=30 {
        h.cadet(&["add", &format!("Extra {i}")]).assert().success();
    }
    let expected_30: Vec<String> = (1..=30).map(|i| format!("S-{i}")).collect();
    assert_eq!(listed_keys(&h), expected_30);

    restore_sqlite(&backup, &db);
    assert_eq!(listed_keys(&h), expected_20);
    h.cadet(&["show", "S-21"]).assert().failure();
    h.cadet(&["show", "S-20"]).assert().success();

    for i in 31..=40 {
        h.cadet(&["add", &format!("After {i}")]).assert().success();
    }
    let mut expected_after = expected_20;
    expected_after.extend((31..=40).map(|i| format!("S-{i}")));
    assert_eq!(listed_keys(&h), expected_after);
    h.cadet(&["show", "S-31"]).assert().success();
    h.cadet(&["show", "S-40"]).assert().success();
    h.cadet(&["show", "S-21"]).assert().failure();
}

#[test]
fn local_db_slightly_older_backup_drops_removed_task_immediately() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "S",
    ])
    .assert()
    .success();

    for i in 1..=5 {
        h.cadet(&["add", &format!("Task {i}")]).assert().success();
    }
    let db = h.home().join("projects/scratch.db");
    let backup = h.root.path().join("backup.db");
    backup_sqlite(&db, &backup);

    h.cadet(&["add", "Task 6"]).assert().success();
    assert_eq!(listed_keys(&h), ["S-1", "S-2", "S-3", "S-4", "S-5", "S-6"]);

    restore_sqlite(&backup, &db);
    assert_eq!(listed_keys(&h), ["S-1", "S-2", "S-3", "S-4", "S-5"]);
    h.cadet(&["show", "S-6"]).assert().failure();
}

#[test]
fn local_db_missing_blank_and_stand_in_refuse_with_path_and_recover() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "S",
    ])
    .assert()
    .success();
    h.cadet(&["add", "Kept task"]).assert().success();
    assert_eq!(listed_keys(&h), ["S-1"]);

    let db = h.home().join("projects/scratch.db");
    let wal = h.home().join("projects/scratch.db-wal");
    let shm = h.home().join("projects/scratch.db-shm");
    let saved = h.root.path().join("saved.db");
    backup_sqlite(&db, &saved);

    // Missing file: error names path, exit != 0, nothing created.
    std::fs::remove_file(&db).unwrap();
    let _ = std::fs::remove_file(&wal);
    let _ = std::fs::remove_file(&shm);
    for args in [vec!["ls"], vec!["show", "S-1"], vec!["add", "Should fail"]] {
        let out = h.cadet(&args).assert().failure().get_output().clone();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&db.display().to_string()), "{args:?}: {err}");
        assert!(err.contains("is missing"), "{args:?}: {err}");
        assert!(!db.exists(), "{args:?} must not create .db");
        assert!(!wal.exists(), "{args:?} must not create -wal");
        assert!(!shm.exists(), "{args:?} must not create -shm");
    }

    // Blank file: error names path, exit != 0, file stays 0 bytes.
    std::fs::write(&db, "").unwrap();
    for args in [vec!["ls"], vec!["show", "S-1"], vec!["add", "Should fail"]] {
        let out = h.cadet(&args).assert().failure().get_output().clone();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&db.display().to_string()), "{args:?}: {err}");
        assert!(err.contains("is empty"), "{args:?}: {err}");
        assert_eq!(std::fs::metadata(&db).unwrap().len(), 0);
    }

    // Stand-in file (meta with stand_in = '1' and no store_id): error names path.
    std::fs::remove_file(&db).unwrap();
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (uid TEXT PRIMARY KEY, key_prefix TEXT NOT NULL, key_num INTEGER NOT NULL, title TEXT NOT NULL, state TEXT NOT NULL, created TEXT NOT NULL, updated TEXT NOT NULL, due TEXT, priority INTEGER NOT NULL, body TEXT NOT NULL, renumbered_from TEXT, possible_duplicate_of TEXT, seq INTEGER NOT NULL);
             CREATE TABLE task_tags (uid TEXT NOT NULL, ord INTEGER NOT NULL, tag TEXT NOT NULL, PRIMARY KEY (uid, ord));
             CREATE TABLE task_dependencies (uid TEXT NOT NULL, ord INTEGER NOT NULL, prerequisite TEXT NOT NULL, PRIMARY KEY (uid, ord));
             CREATE TABLE task_fields (uid TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (uid, name));
             CREATE TABLE deleted (uid TEXT PRIMARY KEY, seq INTEGER NOT NULL);
             CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             INSERT INTO meta (k, v) VALUES ('change_seq', '0'), ('prune_floor', '-1'), ('stand_in', '1');",
        )
        .unwrap();
    }
    let out = h.cadet(&["ls"]).assert().failure().get_output().clone();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(&db.display().to_string()), "{err}");
    assert!(err.contains("is empty"), "{err}");

    // Putting the real file back restores everything.
    restore_sqlite(&saved, &db);
    assert_eq!(listed_keys(&h), ["S-1"]);
    h.cadet(&["show", "S-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("Kept task"));

    // project rm works while missing or blank, deletes no db file; and the exact command in the
    // error message starts empty while keeping high_water and registered dirs.
    std::fs::remove_file(&db).unwrap();
    h.cadet(&["project", "rm", "scratch"]).assert().success();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "S",
        "--force",
    ])
    .assert()
    .success();

    let run_suggested_recovery = |h: &Harness, id: &str, err: &str| {
        let (_, rest) = err.split_once("start empty with `").unwrap();
        let (add_cmd, _) = rest.split_once('`').unwrap();
        let bin = assert_cmd::cargo::cargo_bin("cadet");
        let bin_quoted = format!("'{}'", bin.to_string_lossy().replace('\'', "'\\''"));
        let line = add_cmd.replace("<id>", id);
        let shell_cmd = format!(
            "{bin_quoted}{}",
            line.strip_prefix("cadet")
                .expect("command starts with cadet")
        );
        let mut sh = std::process::Command::new("sh");
        shared::isolate(&mut sh);
        let out = sh
            .args(["-c", &shell_cmd])
            .env("CADET_HOME", h.home())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{shell_cmd}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    let scratch_dir = h.root.path().join("scratch_work_dir");
    let custom_dir = h.root.path().join("custom_work_dir");
    std::fs::create_dir_all(&scratch_dir).unwrap();
    std::fs::create_dir_all(&custom_dir).unwrap();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "S",
        "--dir",
        scratch_dir.to_str().unwrap(),
        "--force",
    ])
    .assert()
    .success();
    h.cadet(&["--project", "scratch", "add", "First S"])
        .assert()
        .success();

    let custom_db = h.root.path().join("my 'custom' dir/tasks.db");
    h.cadet(&[
        "project",
        "add",
        "custom",
        "--backend",
        "local-db",
        "--path",
        custom_db.to_str().unwrap(),
        "--prefix",
        "C",
        "--dir",
        custom_dir.to_str().unwrap(),
    ])
    .assert()
    .success();
    h.cadet(&["--project", "custom", "add", "First C"])
        .assert()
        .success();

    for (id, prefix, db_path, reg_dir) in [
        ("scratch", "S", &db, &scratch_dir),
        ("custom", "C", &custom_db, &custom_dir),
    ] {
        for (expected_num, kind) in (2..).zip(["missing", "blank", "stand_in"]) {
            match kind {
                "missing" => {
                    let _ = std::fs::remove_file(db_path);
                }
                "blank" => {
                    std::fs::write(db_path, "").unwrap();
                }
                "stand_in" => {
                    let _ = std::fs::remove_file(db_path);
                    let conn = rusqlite::Connection::open(db_path).unwrap();
                    conn.execute_batch(
                        "CREATE TABLE tasks (uid TEXT PRIMARY KEY, key_prefix TEXT NOT NULL, key_num INTEGER NOT NULL, title TEXT NOT NULL, state TEXT NOT NULL, created TEXT NOT NULL, updated TEXT NOT NULL, due TEXT, priority INTEGER NOT NULL, body TEXT NOT NULL, renumbered_from TEXT, possible_duplicate_of TEXT, seq INTEGER NOT NULL);
                         CREATE TABLE task_tags (uid TEXT NOT NULL, ord INTEGER NOT NULL, tag TEXT NOT NULL, PRIMARY KEY (uid, ord));
                         CREATE TABLE task_dependencies (uid TEXT NOT NULL, ord INTEGER NOT NULL, prerequisite TEXT NOT NULL, PRIMARY KEY (uid, ord));
                         CREATE TABLE task_fields (uid TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (uid, name));
                         CREATE TABLE deleted (uid TEXT PRIMARY KEY, seq INTEGER NOT NULL);
                         CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                         INSERT INTO meta (k, v) VALUES ('change_seq', '0'), ('prune_floor', '-1'), ('stand_in', '1');",
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }
            let out = h
                .cadet(&["--project", id, "ls"])
                .assert()
                .failure()
                .get_output()
                .clone();
            let err = String::from_utf8_lossy(&out.stderr);
            run_suggested_recovery(&h, id, &err);
            let ls_out = h
                .cadet(&["--project", id, "ls", "--json"])
                .assert()
                .success()
                .get_output()
                .stdout
                .clone();
            let ls_val: Value = serde_json::from_slice(&ls_out).unwrap();
            assert!(
                ls_val["tasks"].as_array().unwrap().is_empty(),
                "{id}/{kind}"
            );
            let add_out = h
                .cadet(&["--project", id, "add", &format!("Next {kind}")])
                .assert()
                .success()
                .get_output()
                .stdout
                .clone();
            let add_str = String::from_utf8_lossy(&add_out);
            assert!(
                add_str.contains(&format!("{prefix}-{expected_num}")),
                "{id}/{kind}: {add_str}"
            );

            let dirs_out = h
                .cadet(&["project", "dirs", id])
                .assert()
                .success()
                .get_output()
                .stdout
                .clone();
            let dirs_str = String::from_utf8_lossy(&dirs_out);
            assert!(
                dirs_str.contains(&reg_dir.display().to_string()),
                "{id}/{kind}: {dirs_str}"
            );
        }
    }
}

#[test]
fn local_db_empty_new_and_v0_1_0_databases_keep_working() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "empty",
        "--backend",
        "local-db",
        "--prefix",
        "E",
    ])
    .assert()
    .success();
    assert!(listed_keys(&h).is_empty());

    // v0.1.0 project whose first command never ran (no .db file at all).
    let no_file_dir = h.root.path().join("v010_no_file");
    std::fs::create_dir_all(&no_file_dir).unwrap();
    let no_file_db = no_file_dir.join("legacy.db");
    std::fs::write(
        no_file_dir.join("legacy.toml"),
        "[project]\nid = \"legacy-missing\"\nprefix = \"LM\"\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\n",
    )
    .unwrap();
    h.cadet(&["config", "set", "default", "legacy-missing"]);
    {
        let mut reg = cadet_registry::Registry::load_from(h.home().to_path_buf()).unwrap();
        reg.upsert_project(cadet_registry::Project {
            id: "legacy-missing".into(),
            path: Some(no_file_db.clone()),
            place: None,
            backend: cadet_registry::BackendKind::LocalDb,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.save().unwrap();
    }
    let out = h
        .cadet(&["--project", "legacy-missing", "ls"])
        .assert()
        .failure()
        .get_output()
        .clone();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(&no_file_db.display().to_string()), "{err}");
    assert!(err.contains("is missing"), "{err}");

    // v0.1.0 database holding tasks, without task_dependencies or store_id.
    let v010_dir = h.root.path().join("v010_with_tasks");
    std::fs::create_dir_all(&v010_dir).unwrap();
    let v010_db = v010_dir.join("old.db");
    std::fs::write(
        v010_dir.join("old.toml"),
        "[project]\nid = \"v010\"\nprefix = \"OLD\"\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\n",
    )
    .unwrap();
    {
        let conn = rusqlite::Connection::open(&v010_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (uid TEXT PRIMARY KEY, key_prefix TEXT NOT NULL, key_num INTEGER NOT NULL, title TEXT NOT NULL, state TEXT NOT NULL, created TEXT NOT NULL, updated TEXT NOT NULL, due TEXT, priority INTEGER NOT NULL, body TEXT NOT NULL, renumbered_from TEXT, possible_duplicate_of TEXT, seq INTEGER NOT NULL);
             CREATE TABLE task_tags (uid TEXT NOT NULL, ord INTEGER NOT NULL, tag TEXT NOT NULL, PRIMARY KEY (uid, ord));
             CREATE TABLE task_fields (uid TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (uid, name));
             CREATE TABLE deleted (uid TEXT PRIMARY KEY, seq INTEGER NOT NULL);
             CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             INSERT INTO meta (k, v) VALUES ('change_seq', '1'), ('prune_floor', '-1');
             INSERT INTO tasks VALUES ('01J00000000000000000000001', 'OLD', 1, 'Legacy task', 'todo', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL, 1, '', NULL, NULL, 1);",
        )
        .unwrap();
    }
    {
        let mut reg = cadet_registry::Registry::load_from(h.home().to_path_buf()).unwrap();
        reg.upsert_project(cadet_registry::Project {
            id: "v010".into(),
            path: Some(v010_db),
            place: None,
            backend: cadet_registry::BackendKind::LocalDb,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.save().unwrap();
    }
    h.cadet(&["--project", "v010", "ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("OLD-1").and(predicates::str::contains("Legacy task")));
    h.cadet(&["--project", "v010", "add", "New task"])
        .assert()
        .success();
    h.cadet(&["--project", "v010", "show", "OLD-2"])
        .assert()
        .success();
}

#[test]
fn local_db_changed_field_declaration_re_reads_cached_values() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "scratch",
        "--backend",
        "local-db",
        "--prefix",
        "S",
    ])
    .assert()
    .success();

    let toml_path = h.home().join("projects/scratch.toml");
    let mut toml_src = std::fs::read_to_string(&toml_path).unwrap();
    toml_src.push_str("\n[[fields]]\nname = \"points\"\ntype = \"str\"\n");
    std::fs::write(&toml_path, toml_src).unwrap();

    h.cadet(&["add", "Scored", "--set", "points=5"])
        .assert()
        .success();
    let out = h
        .cadet(&["show", "S-1", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let val: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(val["task"]["fields"]["points"], Value::String("5".into()));

    // Change declaration from str to int; the next read must re-read and coerce to integer 5.
    let updated_toml = std::fs::read_to_string(&toml_path)
        .unwrap()
        .replace("type = \"str\"", "type = \"int\"");
    std::fs::write(&toml_path, updated_toml).unwrap();

    let out = h
        .cadet(&["show", "S-1", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let val: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(val["task"]["fields"]["points"], Value::Number(5.into()));
}

#[test]
fn project_add_refuses_duplicate_and_case_variant_prefixes_but_ignores_sources() {
    let h = harness();
    let alpha_dir = h.root.path().join("alpha");
    let gamma_dir = h.root.path().join("gamma");
    let moved_dir = h.root.path().join("moved");

    h.cadet(&[
        "project",
        "add",
        "alpha",
        "--backend",
        "markdown",
        "--path",
        alpha_dir.to_str().unwrap(),
        "--prefix",
        "WRK",
    ])
    .assert()
    .success();

    h.cadet(&[
        "project",
        "add",
        "beta",
        "--backend",
        "local-db",
        "--prefix",
        "WRK",
    ])
    .assert()
    .failure()
    .stderr(predicates::str::contains("WRK").and(predicates::str::contains("alpha")));
    assert!(!h.home().join("projects/beta.db").exists());

    h.cadet(&[
        "project",
        "add",
        "beta",
        "--backend",
        "local-db",
        "--prefix",
        "wrk",
    ])
    .assert()
    .failure()
    .stderr(predicates::str::contains("wrk").and(predicates::str::contains("alpha")));
    assert!(!h.home().join("projects/beta.db").exists());

    h.cadet(&[
        "project",
        "add",
        "beta",
        "--backend",
        "local-db",
        "--prefix",
        "BET",
    ])
    .assert()
    .success();

    h.cadet(&[
        "project",
        "add",
        "beta",
        "--backend",
        "local-db",
        "--force",
        "--prefix",
        "WRK",
    ])
    .assert()
    .failure()
    .stderr(predicates::str::contains("WRK").and(predicates::str::contains("alpha")));

    std::fs::create_dir_all(&moved_dir).unwrap();
    std::fs::write(
        moved_dir.join("project.toml"),
        "[project]\nid = \"beta\"\nname = \"beta\"\nprefix = \"NEW\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    h.cadet(&[
        "project",
        "add",
        "beta",
        "--backend",
        "markdown",
        "--path",
        moved_dir.to_str().unwrap(),
        "--force",
        "--prefix",
        "WRK",
    ])
    .assert()
    .failure()
    .stderr(predicates::str::contains("WRK").and(predicates::str::contains("alpha")));

    let source_cfg = "\n[sources.studio]\nurl = \"http://127.0.0.1:1\"\nprojects = [\"other\"]\n";
    let config_path = h.home().join("config.toml");
    let mut cfg = std::fs::read_to_string(&config_path).unwrap();
    cfg.push_str(source_cfg);
    std::fs::write(&config_path, cfg).unwrap();
    let index = cadet_store_sqlite::SqliteIndex::open(&h.home().join("index.db")).unwrap();
    index
        .cache_project_config(
            "studio/other",
            "[project]\nid = \"other\"\nprefix = \"GAM\"\n\n[workflow]\nstates = [\"todo\"]\ninitial = \"todo\"\nterminal = []\n",
        )
        .unwrap();

    h.cadet(&[
        "project",
        "add",
        "gamma",
        "--backend",
        "markdown",
        "--path",
        gamma_dir.to_str().unwrap(),
        "--prefix",
        "GAM",
    ])
    .assert()
    .success();
}

#[test]
fn concurrent_project_add_with_same_prefix_picks_one_winner_and_leaves_no_artifacts() {
    let h = harness();
    let count = 6;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(count));
    let mut handles = Vec::new();
    for i in 0..count {
        let barrier = barrier.clone();
        let home = h.home().to_path_buf();
        let root = h.root.path().to_path_buf();
        handles.push(std::thread::spawn(move || {
            let id = format!("proj-{i}");
            let dir = root.join(&id);
            barrier.wait();
            let out = Command::from_std(shared::cadet(&home))
                .env("HOME", &root)
                .env("XDG_CONFIG_HOME", &root)
                .args([
                    "project",
                    "add",
                    &id,
                    "--backend",
                    "markdown",
                    "--path",
                    dir.to_str().unwrap(),
                    "--prefix",
                    "SAME",
                ])
                .output()
                .unwrap();
            (id, dir, out)
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let winners: Vec<_> = results
        .iter()
        .filter(|(_, _, o)| o.status.success())
        .collect();
    let losers: Vec<_> = results
        .iter()
        .filter(|(_, _, o)| !o.status.success())
        .collect();
    assert_eq!(winners.len(), 1, "expected exactly 1 winner");
    assert_eq!(losers.len(), count - 1);
    let winner_id = &winners[0].0;
    for (_, dir, out) in losers {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("SAME") && stderr.contains(winner_id),
            "{stderr}"
        );
        assert!(!dir.exists(), "{} should not exist", dir.display());
    }
}

#[test]
fn existing_shared_prefix_projects_keep_working_and_doctor_reports_them() {
    let h = harness();
    let one_dir = h.root.path().join("one");
    let two_dir = h.root.path().join("two");
    std::fs::create_dir_all(&one_dir).unwrap();
    std::fs::create_dir_all(&two_dir).unwrap();

    let cfg = |id: &str| {
        format!(
            "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"DUP\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
        )
    };
    std::fs::write(one_dir.join("project.toml"), cfg("one")).unwrap();
    std::fs::write(two_dir.join("project.toml"), cfg("two")).unwrap();
    std::fs::write(
        h.home().join("config.toml"),
        format!(
            "default = \"one\"\n\n[projects.one]\nbackend = \"markdown\"\npath = \"{}\"\n\n[projects.two]\nbackend = \"markdown\"\npath = \"{}\"\n",
            one_dir.display(),
            two_dir.display()
        ),
    )
    .unwrap();

    h.cadet(&["--project", "one", "add", "First task"])
        .assert()
        .success();
    h.cadet(&["--project", "two", "add", "Second task"])
        .assert()
        .success();
    h.cadet(&["--project", "one", "ls"])
        .assert()
        .success()
        .stdout(predicates::str::contains("DUP-1").and(predicates::str::contains("First task")));

    let work_dir = h.root.path().join("workdir");
    std::fs::create_dir_all(&work_dir).unwrap();
    h.cadet(&[
        "project",
        "dirs",
        "one",
        "--add",
        work_dir.to_str().unwrap(),
    ])
    .assert()
    .success();

    h.cadet(&[
        "project",
        "add",
        "one",
        "--backend",
        "markdown",
        "--path",
        one_dir.to_str().unwrap(),
        "--force",
        "--name",
        "One Renamed",
    ])
    .assert()
    .success();

    h.cadet(&["--project", "one", "doctor"])
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "shared prefix: `DUP` is used by one, two",
        ));
}

#[test]
fn unreadable_project_does_not_block_project_add_and_existing_folder_keeps_prefix() {
    let h = harness();
    let other_home = h.root.path().join("other-home");
    let shared_dir = h.root.path().join("shared");
    let one_dir = h.root.path().join("one");
    let two_dir = h.root.path().join("two");
    let three_dir = h.root.path().join("three");

    // Another home creates `shared` with WRK-1.
    let mut cmd = Command::from_std(shared::cadet(&other_home));
    cmd.env("HOME", h.root.path())
        .env("XDG_CONFIG_HOME", h.root.path())
        .args([
            "project",
            "add",
            "shared",
            "--backend",
            "markdown",
            "--path",
            shared_dir.to_str().unwrap(),
            "--prefix",
            "WRK",
        ])
        .assert()
        .success();
    let mut cmd = Command::from_std(shared::cadet(&other_home));
    cmd.env("HOME", h.root.path())
        .env("XDG_CONFIG_HOME", h.root.path())
        .args(["--project", "shared", "add", "Shared task"])
        .assert()
        .success();

    // This home already has `one` (WRK) and `two` (TWO), then `one` becomes unreadable.
    h.cadet(&[
        "project",
        "add",
        "one",
        "--backend",
        "markdown",
        "--path",
        one_dir.to_str().unwrap(),
        "--prefix",
        "WRK",
    ])
    .assert()
    .success();
    h.cadet(&[
        "project",
        "add",
        "two",
        "--backend",
        "markdown",
        "--path",
        two_dir.to_str().unwrap(),
        "--prefix",
        "TWO",
    ])
    .assert()
    .success();
    std::fs::remove_dir_all(&one_dir).unwrap();

    // Unreadable `one` does not block adding `three`, and prints a note; taken `TWO` is still refused.
    h.cadet(&[
        "project",
        "add",
        "three",
        "--backend",
        "markdown",
        "--path",
        three_dir.to_str().unwrap(),
        "--prefix",
        "THR",
    ])
    .assert()
    .success()
    .stderr(predicates::str::contains("one").and(predicates::str::contains("cadet doctor")));

    h.cadet(&[
        "project",
        "add",
        "four",
        "--backend",
        "local-db",
        "--prefix",
        "TWO",
    ])
    .assert()
    .failure()
    .stderr(predicates::str::contains("TWO").and(predicates::str::contains("two")));

    // Recreate `one` so `WRK` is readable again, then register `shared` keeping its existing prefix.
    std::fs::create_dir_all(&one_dir).unwrap();
    std::fs::write(
        one_dir.join("project.toml"),
        "[project]\nid = \"one\"\nname = \"one\"\nprefix = \"WRK\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    h.cadet(&[
        "project",
        "add",
        "shared",
        "--backend",
        "markdown",
        "--path",
        shared_dir.to_str().unwrap(),
        "--force",
    ])
    .assert()
    .success()
    .stderr(predicates::str::contains("WRK").and(predicates::str::contains("--project shared")));

    h.cadet(&["--project", "shared", "mv", "WRK-1", "done"])
        .assert()
        .success();

    let mut cmd = Command::from_std(shared::cadet(&other_home));
    cmd.env("HOME", h.root.path())
        .env("XDG_CONFIG_HOME", h.root.path())
        .args(["--project", "shared", "show", "WRK-1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("done"));
}

#[test]
fn bad_due_specs_and_defaults_exit_1_instead_of_panicking() {
    let h = project_harness();
    h.cadet(&["add", "ok"]).assert().success();

    for spec in ["10é", "今日", "+99999999w", "99999999999d"] {
        h.cadet(&["add", "bad", "--due", spec])
            .assert()
            .code(1)
            .stderr(predicates::str::contains("due"));
        h.cadet(&["set", "T-1", &format!("due={spec}")])
            .assert()
            .code(1)
            .stderr(predicates::str::contains("due"));
    }

    let project_toml = h.vault.path().join("project.toml");
    let orig_project = std::fs::read_to_string(&project_toml).unwrap();
    std::fs::write(
        &project_toml,
        format!("{orig_project}\n[defaults]\ndue = \"10é\"\n"),
    )
    .unwrap();
    h.cadet(&["ls"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("due"));
    std::fs::write(&project_toml, &orig_project).unwrap();

    let config_toml = h.home.path().join("config.toml");
    let orig_config = std::fs::read_to_string(&config_toml).unwrap();
    std::fs::write(
        &config_toml,
        format!("{orig_config}\n[defaults]\ndue = \"10é\"\n"),
    )
    .unwrap();
    h.cadet(&["project", "ls"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("due"));
    std::fs::write(&config_toml, &orig_config).unwrap();
}

#[test]
fn odd_bad_and_missing_required_fields_do_not_block_local_writes_and_preserve_bytes() {
    let h = project_harness();
    std::fs::write(
        h.vault.path().join("project.toml"),
        r#"
[project]
id = "t"
name = "Test"
prefix = "T"

[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[[fields]]
name = "owner"
type = "str"

[[fields]]
name = "estimate"
type = "int"

[[fields]]
name = "size"
type = "enum"
values = ["s", "m", "l"]

[[fields]]
name = "flag"
type = "bool"

[[fields]]
name = "flag_false"
type = "bool"

[[fields]]
name = "score"
type = "float"

[[fields]]
name = "target"
type = "date"

[[fields]]
name = "note"
type = "str"

[[fields]]
name = "labels"
type = "list<string>"

[[fields]]
name = "req"
type = "str"
required = true
"#,
    )
    .unwrap();

    h.cadet(&["add", "prereq", "--set", "req=ok"])
        .assert()
        .success();
    h.cadet(&["mv", "T-1", "done"]).assert().success();
    h.cadet(&["add", "target", "--set", "req=ok"])
        .assert()
        .success();

    let path = h.vault.path().join("target.md");
    let raw = std::fs::read_to_string(&path).unwrap();
    let uid = serde_json::from_slice::<serde_json::Value>(
        &h.cadet(&["show", "T-2", "--json"]).output().unwrap().stdout,
    )
    .unwrap()["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();

    let odd_lines = "estimate: 3h\n\
size: xxl\n\
flag: True # reviewed\n\
flag_false: FALSE\n\
score: null # unset\n\
target: 2026-08-10 # Q3\n\
note:\n\
labels: ~\n";
    let edited = raw
        .replace("req: \"ok\"\n", "")
        .replace("state: todo\n", &format!("state: todo\n{odd_lines}"));
    std::fs::write(&path, &edited).unwrap();

    let shown: serde_json::Value =
        serde_json::from_slice(&h.cadet(&["show", "T-2", "--json"]).output().unwrap().stdout)
            .unwrap();
    assert_eq!(shown["task"]["fields"]["estimate"], "3h");
    assert_eq!(shown["task"]["fields"]["flag"], true);
    assert_eq!(shown["task"]["fields"]["flag_false"], false);
    assert_eq!(shown["task"]["fields"]["target"], "2026-08-10");
    assert!(shown["task"]["fields"].get("score").is_none());
    assert!(shown["task"]["fields"].get("note").is_none());
    assert!(shown["task"]["fields"].get("labels").is_none());
    let listed = ls_json_tasks(&h, &[]);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["key"], "T-2");

    h.cadet(&[
        "claim", "T-2", "--uid", &uid, "--owner", "alice", "--from", "todo", "--to", "doing",
    ])
    .assert()
    .success();
    h.cadet(&[
        "release", "T-2", "--uid", &uid, "--owner", "alice", "--from", "doing", "--to", "todo",
    ])
    .assert()
    .success();
    let before_mv = std::fs::read_to_string(&path).unwrap();
    assert!(before_mv.contains("state: todo\n"), "{before_mv}");
    h.cadet(&["mv", "T-2", "doing"]).assert().success();
    let after_mv = std::fs::read_to_string(&path).unwrap();
    let strip_updated = |s: &str| {
        s.split_inclusive('\n')
            .filter(|l| !l.starts_with("updated:"))
            .collect::<String>()
    };
    assert_eq!(
        strip_updated(&after_mv),
        strip_updated(&before_mv.replace("state: todo\n", "state: doing\n"))
    );

    h.cadet(&["depends", "add", "T-2", "T-1"])
        .assert()
        .success();
    h.cadet(&["depends", "remove", "T-2", "T-1"])
        .assert()
        .success();

    h.cadet(&["set", "T-2", "priority=high"]).assert().success();

    h.cadet(&["set", "T-2", "estimate=4h"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("estimate").and(predicates::str::contains("4h")));

    h.cadet(&["set", "T-2", "estimate=5"]).assert().success();
    let after_repair = std::fs::read_to_string(&path).unwrap();
    assert!(after_repair.contains("estimate: 5\n"), "{after_repair}");
    assert!(after_repair.contains("size: xxl\n"), "{after_repair}");
    assert!(
        after_repair.contains("flag: True # reviewed\n"),
        "{after_repair}"
    );
    assert!(
        after_repair.contains("target: 2026-08-10 # Q3\n"),
        "{after_repair}"
    );
    assert!(
        after_repair.contains("score: null # unset\n"),
        "{after_repair}"
    );
    assert!(after_repair.contains("note:\n"), "{after_repair}");
    assert!(after_repair.contains("labels: ~\n"), "{after_repair}");

    h.cadet(&["set", "T-2", "req=filled"]).assert().success();
    h.cadet(&["set", "T-2", "req="])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("req"));

    h.cadet(&["done", "T-2"]).assert().success();

    let final_disk = std::fs::read_to_string(&path).unwrap();
    assert!(final_disk.contains("req: \"filled\"\n"), "{final_disk}");
    assert!(final_disk.contains("state: done\n"), "{final_disk}");

    let nested_disk = final_disk.replace("req: \"filled\"\n", "req:\n  nested: true\n");
    std::fs::write(&path, &nested_disk).unwrap();
    h.cadet(&["set", "T-2", "req="])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("req"));
    let after_nested_clear = std::fs::read_to_string(&path).unwrap();
    assert_eq!(after_nested_clear, nested_disk);
}

#[test]
fn quoted_strings_enum_hashes_nan_floats_empty_required_and_stale_index_work() {
    let h = project_harness();
    std::fs::write(
        h.vault.path().join("project.toml"),
        r#"
[project]
id = "t"
name = "Test"
prefix = "T"

[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[[fields]]
name = "owner"
type = "str"

[[fields]]
name = "note"
type = "str"

[[fields]]
name = "estimate"
type = "int"

[[fields]]
name = "num"
type = "float"

[[fields]]
name = "flag"
type = "bool"

[[fields]]
name = "kind"
type = "enum"
values = ["foo #bar", "m"]

[[fields]]
name = "labels"
type = "list<string>"

[[fields]]
name = "req_str"
type = "str"
required = true

[[fields]]
name = "req_int"
type = "int"
required = true
"#,
    )
    .unwrap();

    h.cadet(&["add", "missing required"])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("req_str"));

    h.cadet(&[
        "add",
        "quoted-roundtrip",
        "--set",
        "req_str=ok",
        "--set",
        "req_int=1",
    ])
    .assert()
    .success();
    for val in ["null", "~", "True", "fix #12"] {
        h.cadet(&["set", "T-1", &format!("note={val}")])
            .assert()
            .success();
        let shown: serde_json::Value =
            serde_json::from_slice(&h.cadet(&["show", "T-1", "--json"]).output().unwrap().stdout)
                .unwrap();
        assert_eq!(shown["task"]["fields"]["note"], val, "round-trip `{val}`");
    }
    let path1 = h.vault.path().join("quoted-roundtrip.md");
    let raw1 = std::fs::read_to_string(&path1).unwrap();
    std::fs::write(&path1, raw1.replace("note: \"fix #12\"\n", "note: \"\"\n")).unwrap();
    let shown_empty: serde_json::Value =
        serde_json::from_slice(&h.cadet(&["show", "T-1", "--json"]).output().unwrap().stdout)
            .unwrap();
    assert_eq!(shown_empty["task"]["fields"]["note"], "");

    h.cadet(&[
        "add",
        "nan-and-req",
        "--set",
        "req_str=ok",
        "--set",
        "req_int=1",
    ])
    .assert()
    .success();
    let path2 = h.vault.path().join("nan-and-req.md");
    let raw2 = std::fs::read_to_string(&path2).unwrap();
    let edited2 = raw2
        .replace("req_str: \"ok\"\n", "req_str: null\n")
        .replace("req_int: 1\n", "req_int:\n")
        .replace(
            "state: todo\n",
            "state: todo\nnum: nan\nkind: foo #bar\nlabels:\n  - fix #12\n",
        );
    std::fs::write(&path2, &edited2).unwrap();

    let shown2: serde_json::Value =
        serde_json::from_slice(&h.cadet(&["show", "T-2", "--json"]).output().unwrap().stdout)
            .unwrap();
    let uid2 = shown2["task"]["uid"].as_str().unwrap().to_string();
    assert_eq!(shown2["task"]["fields"]["num"], "nan");
    assert_eq!(shown2["task"]["fields"]["kind"], "foo #bar");
    assert_eq!(
        shown2["task"]["fields"]["labels"],
        serde_json::json!(["fix #12"])
    );

    h.cadet(&["set", "T-2", "priority=high"]).assert().success();
    h.cadet(&[
        "claim", "T-2", "--uid", &uid2, "--owner", "alice", "--from", "todo", "--to", "doing",
    ])
    .assert()
    .success();
    h.cadet(&["set", "T-2", "req_str="])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("req_str"));
    h.cadet(&["set", "T-2", "req_int="])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("req_int"));
    let disk2 = std::fs::read_to_string(&path2).unwrap();
    assert!(disk2.contains("num: nan\n"), "{disk2}");
    assert!(disk2.contains("req_str: null\n"), "{disk2}");
    assert!(disk2.contains("req_int:\n"), "{disk2}");
    assert!(disk2.contains("  - fix #12\n"), "{disk2}");

    h.cadet(&[
        "add",
        "reindexed",
        "--set",
        "req_str=ok",
        "--set",
        "req_int=2",
    ])
    .assert()
    .success();
    let path3 = h.vault.path().join("reindexed.md");
    let raw3 = std::fs::read_to_string(&path3).unwrap();
    let edited3 = raw3.replace(
        "state: todo\n",
        "state: todo\nflag: True\nestimate: 5 # hours\nnote: null\n",
    );
    std::fs::write(&path3, &edited3).unwrap();
    let shown3: serde_json::Value =
        serde_json::from_slice(&h.cadet(&["show", "T-3", "--json"]).output().unwrap().stdout)
            .unwrap();
    let uid3 = shown3["task"]["uid"].as_str().unwrap().to_string();
    let updated_before = shown3["task"]["updated"].as_str().unwrap().to_string();
    let bytes_before = std::fs::read_to_string(&path3).unwrap();

    let conn = rusqlite::Connection::open(h.home.path().join("index.db")).unwrap();
    conn.execute(
        "UPDATE entries SET revision = 'old-build-revision' WHERE project = 't' AND uid = ?1",
        [&uid3],
    )
    .unwrap();
    conn.execute(
        "DELETE FROM task_fields WHERE project = 't' AND uid = ?1 AND name IN ('flag', 'estimate', 'note')",
        [&uid3],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO task_fields (project, uid, name, kind, value) VALUES \
         ('t', ?1, 'flag', 'bool', 'false'), \
         ('t', ?1, 'estimate', 'str', '5 # hours'), \
         ('t', ?1, 'note', 'str', 'null')",
        [&uid3],
    )
    .unwrap();
    drop(conn);

    let ls_out = h.cadet(&["ls", "--json"]).output().unwrap();
    assert!(
        ls_out.status.success(),
        "{}",
        String::from_utf8_lossy(&ls_out.stderr)
    );
    assert!(
        ls_out.stderr.is_empty(),
        "first ls after reader change must print no warning: {}",
        String::from_utf8_lossy(&ls_out.stderr)
    );
    assert_eq!(std::fs::read_to_string(&path3).unwrap(), bytes_before);
    let ls_json: serde_json::Value = serde_json::from_slice(&ls_out.stdout).unwrap();
    let task3 = ls_json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "T-3")
        .unwrap();
    assert_eq!(task3["updated"], updated_before);
    assert_eq!(task3["fields"]["flag"], true);
    assert_eq!(task3["fields"]["estimate"], 5);
    assert!(task3["fields"].get("note").is_none());

    h.cadet(&[
        "claim", "T-3", "--uid", &uid3, "--owner", "bob", "--from", "todo", "--to", "doing",
    ])
    .assert()
    .success();
}

#[test]
fn cli_deleting_highest_markdown_key_and_rebuilding_index_mints_fresh_key() {
    let e = env();
    for title in ["First", "Second", "Third"] {
        cadet(&e.home).args(["add", title]).assert().success();
    }
    cadet(&e.home).args(["rm", "PERS-3"]).assert().success();

    for suffix in ["", "-wal", "-shm"] {
        let p = e.home.join(format!("index.db{suffix}"));
        if p.exists() {
            std::fs::remove_file(p).unwrap();
        }
    }

    let added = cadet(&e.home)
        .args(["add", "Fourth after rebuild"])
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&added.stdout),
        "PERS-4  Fourth after rebuild\n"
    );

    let listed = cadet(&e.home).args(["ls", "--json"]).output().unwrap();
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    let keys: Vec<&str> = json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, vec!["PERS-1", "PERS-2", "PERS-4"]);
}

#[test]
fn cli_deleting_highest_local_db_key_and_rebuilding_index_mints_fresh_key() {
    let h = harness();
    h.cadet(&[
        "project",
        "add",
        "demo",
        "--backend",
        "local-db",
        "--prefix",
        "DEMO",
    ])
    .assert()
    .success();

    for title in ["First", "Second", "Third"] {
        h.cadet(&["add", title]).assert().success();
    }
    h.cadet(&["rm", "DEMO-3"]).assert().success();

    for suffix in ["", "-wal", "-shm"] {
        let p = h.home().join(format!("index.db{suffix}"));
        if p.exists() {
            std::fs::remove_file(p).unwrap();
        }
    }

    assert_eq!(listed_keys(&h), ["DEMO-1", "DEMO-2"]);

    let added = h.cadet(&["add", "Fourth after rebuild"]).output().unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&added.stdout),
        "DEMO-4  Fourth after rebuild\n"
    );
    assert_eq!(listed_keys(&h), ["DEMO-1", "DEMO-2", "DEMO-4"]);

    let db = h.home().join("projects/demo.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    let high_water: String = conn
        .query_row("SELECT v FROM meta WHERE k = 'high_water'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(high_water, "4");
}

#[cfg(unix)]
#[test]
fn cli_add_fails_bounded_and_actionably_when_project_folder_is_locked() {
    let e = env();
    let held = std::fs::File::open(&e.vault).unwrap();
    held.lock().unwrap();

    let start = std::time::Instant::now();
    let blocked = cadet(&e.home)
        .args(["add", "Blocked task"])
        .output()
        .unwrap();
    let elapsed = start.elapsed();

    assert!(
        !blocked.status.success(),
        "expected bounded busy failure while project folder is locked"
    );
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        stderr.contains("the project is busy — try again"),
        "expected actionable busy message, got: {stderr}"
    );
    assert!(
        elapsed >= std::time::Duration::from_secs(4)
            && elapsed < std::time::Duration::from_secs(15),
        "expected ~5s bounded wait, got {elapsed:?}"
    );
    assert!(!e.vault.join("blocked-task.md").exists());
    assert!(!e.vault.join("high-water.toml").exists());

    drop(held);

    let added = cadet(&e.home)
        .args(["add", "After unlock"])
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&added.stdout),
        "PERS-1  After unlock\n"
    );
}
