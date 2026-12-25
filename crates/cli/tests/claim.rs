use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn command(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cadet"));
    cmd.env("CADET_HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args);
    cmd
}

fn success(home: &Path, args: &[&str]) -> Output {
    let out = command(home, args).output().unwrap();
    assert!(
        out.status.success(),
        "{:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn show(home: &Path) -> Value {
    serde_json::from_slice(&success(home, &["show", "T-1", "--json"]).stdout).unwrap()
}

fn setup(local: bool) -> (tempfile::TempDir, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let vault = tempfile::tempdir().unwrap();
    if local {
        success(
            home.path(),
            &[
                "project",
                "add",
                "proj",
                "--backend",
                "local-db",
                "--prefix",
                "T",
            ],
        );
    } else {
        success(
            home.path(),
            &[
                "project",
                "add",
                "proj",
                "--path",
                vault.path().to_str().unwrap(),
                "--prefix",
                "T",
            ],
        );
    }
    let path = if local {
        home.path().join("projects/proj.toml")
    } else {
        vault.path().join("project.toml")
    };
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        path,
        format!("{config}\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n"),
    )
    .unwrap();
    success(home.path(), &["add", "work"]);
    (home, vault)
}

fn operation(home: &Path, action: &str, uid: &str, owner: &str, from: &str, to: &str) -> Output {
    command(
        home,
        &[
            action, "T-1", "--uid", uid, "--owner", owner, "--from", from, "--to", to, "--json",
        ],
    )
    .output()
    .unwrap()
}

#[test]
fn concurrent_claims_have_one_winner_and_release_restores_eligibility() {
    let (home, _vault) = setup(false);
    let uid = show(home.path())["task"]["uid"]
        .as_str()
        .unwrap()
        .to_owned();
    let initial = show(home.path());
    for owner in [" ", " alice", "alice\nother"] {
        assert_eq!(
            operation(home.path(), "claim", &uid, owner, "todo", "doing")
                .status
                .code(),
            Some(1)
        );
        assert_eq!(show(home.path()), initial);
    }
    let lock = cadet_registry::lock_project(home.path(), "proj", |_| {}).unwrap();
    let spawn = |owner: &str| {
        command(
            home.path(),
            &[
                "claim", "T-1", "--uid", &uid, "--owner", owner, "--from", "todo", "--to", "doing",
                "--json",
            ],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
    };
    let mut a = spawn("alice");
    let mut b = spawn("bob");
    let mut a_err = BufReader::new(a.stderr.take().unwrap());
    let mut b_err = BufReader::new(b.stderr.take().unwrap());
    let mut a_wait = String::new();
    let mut b_wait = String::new();
    a_err.read_line(&mut a_wait).unwrap();
    b_err.read_line(&mut b_wait).unwrap();
    assert!(a_wait.contains("waiting up to"), "{a_wait}");
    assert!(b_wait.contains("waiting up to"), "{b_wait}");
    drop(lock);
    let a_out = a.wait_with_output().unwrap();
    let b_out = b.wait_with_output().unwrap();
    let mut a_rest = String::new();
    let mut b_rest = String::new();
    a_err.read_to_string(&mut a_rest).unwrap();
    b_err.read_to_string(&mut b_rest).unwrap();
    assert_ne!(
        a_out.status.success(),
        b_out.status.success(),
        "{a_rest} {b_rest}"
    );
    let (winner, won, lost, lost_err) = if a_out.status.success() {
        ("alice", a_out, b_out, b_rest)
    } else {
        ("bob", b_out, a_out, a_rest)
    };
    assert_eq!(lost.status.code(), Some(1));
    assert!(lost.stdout.is_empty());
    assert!(lost_err.contains("no longer matches"), "{lost_err}");
    let receipt: Value = serde_json::from_slice(&won.stdout).unwrap();
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["task"]["fields"]["owner"], winner);
    assert_eq!(receipt["task"]["state"], "doing");
    let stored = show(home.path());
    assert_eq!(stored["task"]["fields"]["owner"], winner);
    assert_eq!(stored["task"]["state"], "doing");
    for (action, other_uid, owner, from, to) in [
        ("release", uid.as_str(), "wrong", "doing", "todo"),
        ("claim", uid.as_str(), "other", "todo", "doing"),
        (
            "release",
            "01ARZ3NDEKTSV4RRFFQ69G5F45",
            winner,
            "doing",
            "todo",
        ),
    ] {
        let out = operation(home.path(), action, other_uid, owner, from, to);
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(show(home.path()), stored);
    }
    assert!(
        operation(home.path(), "release", &uid, winner, "doing", "todo")
            .status
            .success()
    );
    let released = show(home.path());
    assert_eq!(released["task"]["state"], "todo");
    assert_eq!(released["task"]["fields"].get("owner"), None);
    assert!(
        operation(home.path(), "claim", &uid, "next", "todo", "doing")
            .status
            .success()
    );
}

#[test]
fn local_db_checks_owner_state_and_workflow() {
    let (home, _vault) = setup(true);
    let task = show(home.path());
    let uid = task["task"]["uid"].as_str().unwrap();
    let path = home.path().join("projects/proj.toml");
    let cfg = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!("{cfg}\n[workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"done\"]\n"),
    )
    .unwrap();
    assert!(
        operation(home.path(), "claim", uid, "alice", "todo", "doing")
            .status
            .success()
    );
    let claimed = show(home.path());
    assert_eq!(claimed["task"]["fields"]["owner"], "alice");
    let denied = operation(home.path(), "release", uid, "alice", "doing", "todo");
    assert_eq!(denied.status.code(), Some(1));
    assert_eq!(show(home.path()), claimed);
    std::fs::write(
        &path,
        format!("{cfg}\n[workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"todo\"]\n"),
    )
    .unwrap();
    assert!(
        operation(home.path(), "release", uid, "alice", "doing", "todo")
            .status
            .success()
    );
    assert_eq!(show(home.path())["task"]["state"], "todo");
}

#[test]
fn malformed_markdown_owner_is_not_unowned() {
    let (home, vault) = setup(false);
    let uid = show(home.path())["task"]["uid"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = std::fs::read_dir(vault.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "md"))
        .unwrap();
    let original = std::fs::read_to_string(&path).unwrap();
    let malformed = original.replacen("---\n", "---\nowner:\n  - alice\n", 1);
    std::fs::write(&path, &malformed).unwrap();
    let out = operation(home.path(), "claim", &uid, "bob", "todo", "doing");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
    success(home.path(), &["mv", "T-1", "doing"]);
    let updated = std::fs::read_to_string(path).unwrap();
    assert!(updated.contains("owner:\n  - alice\n"));
    assert_eq!(show(home.path())["task"]["state"], "doing");
}

#[test]
fn occupied_or_malformed_owner_is_not_claimed() {
    for value in [
        "",
        "\"\"",
        "null",
        "~",
        "[alice]",
        "{name: alice}",
        "|",
        ">",
    ] {
        let (home, vault) = setup(false);
        let uid = show(home.path())["task"]["uid"]
            .as_str()
            .unwrap()
            .to_owned();
        let path = vault.path().join("work.md");
        let original = std::fs::read_to_string(&path).unwrap();
        let edited = original.replacen("---\n", &format!("---\nowner: {value}\n"), 1);
        std::fs::write(&path, &edited).unwrap();
        let out = operation(home.path(), "claim", &uid, "bob", "todo", "doing");
        assert_eq!(out.status.code(), Some(1), "{value}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), edited, "{value}");
    }
}

#[test]
fn duplicate_fields_cannot_produce_a_false_receipt() {
    for field in [
        "state: todo\n",
        "owner: alice\nowner: alice\n",
        "'owner': alice\n",
        "\"owner\": alice\n",
    ] {
        let (home, vault) = setup(false);
        let uid = show(home.path())["task"]["uid"]
            .as_str()
            .unwrap()
            .to_owned();
        let path = vault.path().join("work.md");
        let original = std::fs::read_to_string(&path).unwrap();
        let edited = original.replacen("---\n", &format!("---\n{field}"), 1);
        std::fs::write(&path, &edited).unwrap();
        let out = operation(home.path(), "claim", &uid, "bob", "todo", "doing");
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(std::fs::read_to_string(path).unwrap(), edited);
    }
    let (home, vault) = setup(false);
    let uid = show(home.path())["task"]["uid"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        operation(home.path(), "claim", &uid, "alice", "todo", "doing")
            .status
            .success()
    );
    let path = vault.path().join("work.md");
    let owned = std::fs::read_to_string(&path).unwrap();
    let duplicated = owned.replacen("---\n", "---\nowner: alice\n", 1);
    std::fs::write(&path, &duplicated).unwrap();
    assert_eq!(
        operation(home.path(), "release", &uid, "alice", "doing", "todo")
            .status
            .code(),
        Some(1)
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), duplicated);
}

#[test]
fn pending_copy_cannot_be_claimed_as_the_owned_original() {
    let (home, vault) = setup(false);
    let uid = show(home.path())["task"]["uid"]
        .as_str()
        .unwrap()
        .to_owned();
    let original = vault.path().join("work.md");
    let stale = std::fs::read_to_string(&original).unwrap();
    assert!(
        operation(home.path(), "claim", &uid, "alice", "todo", "doing")
            .status
            .success()
    );
    let owned = std::fs::read_to_string(&original).unwrap();
    let copy = vault.path().join("a-copy.md");
    std::fs::write(&copy, &stale).unwrap();
    assert_eq!(
        operation(home.path(), "claim", &uid, "bob", "todo", "doing")
            .status
            .code(),
        Some(1)
    );
    assert_eq!(std::fs::read_to_string(original).unwrap(), owned);
    assert_eq!(std::fs::read_to_string(copy).unwrap(), stale);
}

#[test]
fn padded_workflow_state_round_trips() {
    let (home, vault) = setup(false);
    let uid = show(home.path())["task"]["uid"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = vault.path().join("project.toml");
    let config = std::fs::read_to_string(&path)
        .unwrap()
        .replace("\"doing\"", "\"doing \"");
    std::fs::write(path, config).unwrap();
    assert!(
        operation(home.path(), "claim", &uid, "alice", "todo", "doing ")
            .status
            .success()
    );
    assert_eq!(show(home.path())["task"]["state"], "doing ");
    assert!(
        operation(home.path(), "release", &uid, "alice", "doing ", "todo")
            .status
            .success()
    );
}

#[test]
fn quoted_workflow_states_round_trip() {
    for (toml_name, state) in [("\\\"doing\\\"", "\"doing\""), ("'doing'", "'doing'")] {
        let (home, vault) = setup(false);
        let uid = show(home.path())["task"]["uid"]
            .as_str()
            .unwrap()
            .to_owned();
        let path = vault.path().join("project.toml");
        let config = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\"doing\"", &format!("\"{toml_name}\""));
        std::fs::write(path, config).unwrap();
        assert!(
            operation(home.path(), "claim", &uid, "alice", "todo", state)
                .status
                .success()
        );
        assert_eq!(show(home.path())["task"]["state"], state);
        assert!(
            operation(home.path(), "release", &uid, "alice", state, "todo")
                .status
                .success()
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn placeholder_prevents_claiming_a_stale_copy() {
    let (home, vault) = setup(false);
    let uid = show(home.path())["task"]["uid"]
        .as_str()
        .unwrap()
        .to_owned();
    let original = vault.path().join("work.md");
    let stale = std::fs::read_to_string(&original).unwrap();
    assert!(
        operation(home.path(), "claim", &uid, "alice", "todo", "doing")
            .status
            .success()
    );
    let owned = std::fs::read_to_string(&original).unwrap();
    let copy = vault.path().join("a-copy.md");
    std::fs::write(&copy, &stale).unwrap();
    std::fs::write(vault.path().join(".work.md.icloud"), "").unwrap();
    assert_eq!(
        operation(home.path(), "claim", &uid, "bob", "todo", "doing")
            .status
            .code(),
        Some(1)
    );
    assert_eq!(std::fs::read_to_string(original).unwrap(), owned);
    assert_eq!(std::fs::read_to_string(copy).unwrap(), stale);
}

#[test]
fn unowned_list_excludes_malformed_owners_even_after_index_rebuild() {
    let (home, vault) = setup(false);
    for (name, owner) in [
        ("bare", "owner:\n"),
        ("quoted", "owner: \"\"\n"),
        ("inline", "owner: [alice]\n"),
        ("block", "owner:\n  - alice\n"),
        ("nested", "owner:\n  name: alice\n"),
    ] {
        success(home.path(), &["add", name]);
        let path = vault.path().join(format!("{name}.md"));
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, raw.replacen("---\n", &format!("---\n{owner}"), 1)).unwrap();
    }
    let check = || {
        let out = success(
            home.path(),
            &["ls", "--state", "todo", "--unowned", "--json"],
        );
        let data: Value = serde_json::from_slice(&out.stdout).unwrap();
        let tasks = data["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1, "{data}");
        assert_eq!(tasks[0]["title"], "work");
        assert_eq!(tasks[0]["key"], "T-1");
    };
    check();
    std::fs::remove_file(home.path().join("index.db")).unwrap();
    check();
}

#[test]
fn unowned_list_supports_local_db() {
    let (home, _vault) = setup(true);
    success(home.path(), &["add", "owned", "--set", "owner=alice"]);
    let output = success(home.path(), &["ls", "--unowned", "--json"]);
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    let tasks = data["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1, "{data}");
    assert_eq!(tasks[0]["title"], "work");
}

#[test]
fn unowned_list_refuses_a_rejected_reconciliation() {
    let (home, vault) = setup(false);
    for i in 0..6 {
        success(home.path(), &["add", &format!("extra-{i}")]);
    }
    success(home.path(), &["ls", "--json"]);
    for i in 0..6 {
        std::fs::remove_file(vault.path().join(format!("extra-{i}.md"))).unwrap();
    }
    let single = command(home.path(), &["ls", "--unowned", "--json"])
        .output()
        .unwrap();
    assert_eq!(single.status.code(), Some(1));
    assert!(single.stdout.is_empty());
    assert!(String::from_utf8_lossy(&single.stderr).contains("reconciliation is incomplete"));

    let healthy = tempfile::tempdir().unwrap();
    success(
        home.path(),
        &[
            "project",
            "add",
            "healthy",
            "--path",
            healthy.path().to_str().unwrap(),
            "--prefix",
            "H",
        ],
    );
    let mut cfg = std::fs::read_to_string(healthy.path().join("project.toml")).unwrap();
    cfg.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n");
    std::fs::write(healthy.path().join("project.toml"), cfg).unwrap();
    success(
        home.path(),
        &["--project", "healthy", "add", "healthy task"],
    );

    let all = command(
        home.path(),
        &["ls", "--all-projects", "--unowned", "--json"],
    )
    .output()
    .unwrap();
    assert_eq!(all.status.code(), Some(1));
    let data: Value = serde_json::from_slice(&all.stdout).unwrap();
    let tasks = data["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1, "{data}");
    assert_eq!(tasks[0]["project"], "healthy");
    let warnings = data["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .unwrap_or("")
            .contains("reconciliation is incomplete")),
        "{warnings:?}"
    );
    assert!(String::from_utf8_lossy(&all.stderr).contains("reconciliation is incomplete"));
}

#[test]
fn unowned_all_projects_skips_missing_owner_field_and_warns_on_wrong_kind() {
    let (home, _vault) = setup(false);
    let no_owner = tempfile::tempdir().unwrap();
    success(
        home.path(),
        &[
            "project",
            "add",
            "plain",
            "--path",
            no_owner.path().to_str().unwrap(),
            "--prefix",
            "P",
        ],
    );
    success(home.path(), &["--project", "plain", "add", "plain task"]);

    let ok_out = success(
        home.path(),
        &["ls", "--all-projects", "--unowned", "--json"],
    );
    let ok_data: Value = serde_json::from_slice(&ok_out.stdout).unwrap();
    assert_eq!(ok_data["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(ok_data["tasks"][0]["project"], "proj");
    assert!(ok_data.get("warnings").is_none());

    let wrong_owner = tempfile::tempdir().unwrap();
    success(
        home.path(),
        &[
            "project",
            "add",
            "badowner",
            "--path",
            wrong_owner.path().to_str().unwrap(),
            "--prefix",
            "B",
        ],
    );
    let mut cfg = std::fs::read_to_string(wrong_owner.path().join("project.toml")).unwrap();
    cfg.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"int\"\n");
    std::fs::write(wrong_owner.path().join("project.toml"), cfg).unwrap();

    let bad_out = command(
        home.path(),
        &["ls", "--all-projects", "--unowned", "--json"],
    )
    .output()
    .unwrap();
    assert_eq!(bad_out.status.code(), Some(1));
    let bad_data: Value = serde_json::from_slice(&bad_out.stdout).unwrap();
    assert_eq!(bad_data["tasks"].as_array().unwrap().len(), 1);
    assert!(
        bad_data["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("badowner"))
    );
    assert!(String::from_utf8_lossy(&bad_out.stderr).contains("badowner"));
}
