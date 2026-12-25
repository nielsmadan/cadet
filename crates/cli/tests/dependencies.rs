mod shared;

use serde_json::Value;
use shared::last_change;
use std::path::Path;
use std::process::{Command, Output};

struct Fixture {
    home: tempfile::TempDir,
    vault: tempfile::TempDir,
}

impl Fixture {
    fn new(local: bool) -> Self {
        let fixture = Self {
            home: tempfile::tempdir().unwrap(),
            vault: tempfile::tempdir().unwrap(),
        };
        let mut args = vec!["project", "add", "fleet", "--prefix", "FLEET"];
        if local {
            args.extend(["--backend", "local-db"]);
        } else {
            args.extend(["--path", fixture.vault.path().to_str().unwrap()]);
        }
        fixture.ok(&args);
        let config_path = if local {
            fixture.home.path().join("projects/fleet.toml")
        } else {
            fixture.vault.path().join("project.toml")
        };
        let config = std::fs::read_to_string(&config_path).unwrap();
        std::fs::write(config_path, config.replace("todo", "ready").replace("done", "closed") + "\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n\n[[fields]]\nname = \"kind\"\ntype = \"string\"\nrequired = false\n").unwrap();
        fixture
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cadet"));
        cmd.env("CADET_HOME", self.home.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        if args[0] != "project" {
            cmd.args(["--project", "fleet"]);
        }
        cmd.args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn undo(&self) {
        self.ok(&["undo", "--op", &last_change(&self.run(&["undo"]))]);
    }

    fn fail(&self, args: &[&str], message: &str) {
        let output = self.run(args);
        assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{args:?}: {stderr}");
    }

    fn show(&self, key: &str) -> Value {
        serde_json::from_str::<Value>(&self.ok(&["show", key, "--json"])).unwrap()["task"].clone()
    }

    fn pickup(&self) -> Vec<String> {
        let output: Value = serde_json::from_str(&self.ok(&[
            "ls",
            "--state",
            "ready",
            "--unowned",
            "--eligible",
            "--field",
            "kind=work",
            "--json",
        ]))
        .unwrap();
        assert_eq!(output["schema_version"], 1);
        output["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["key"].as_str().unwrap().to_string())
            .collect()
    }

    fn add(&self, title: &str) {
        self.ok(&["add", title, "--set", "kind=work"]);
    }

    fn file(&self, title: &str) -> std::path::PathBuf {
        self.vault.path().join(format!("{title}.md"))
    }
}

fn exercise(local: bool) {
    let f = Fixture::new(local);
    for title in ["root", "middle", "leaf", "shared"] {
        f.add(title);
    }
    f.ok(&["add", "other kind", "--set", "kind=other"]);
    f.ok(&["add", "owned", "--set", "kind=work", "--set", "owner=alice"]);
    f.ok(&[
        "add",
        "manual hold",
        "--state",
        "blocked",
        "--set",
        "kind=work",
    ]);
    assert_eq!(f.show("FLEET-1")["depends_on"], serde_json::json!([]));
    for (task, prerequisite) in [
        ("FLEET-2", "FLEET-1"),
        ("FLEET-3", "FLEET-2"),
        ("FLEET-3", "FLEET-1"),
        ("FLEET-4", "FLEET-1"),
        ("FLEET-2", "FLEET-1"),
    ] {
        f.ok(&["depends", "add", task, prerequisite]);
    }
    assert_eq!(f.pickup(), vec!["FLEET-1"]);
    let before = f.show("FLEET-2");
    assert_eq!(before["depends_on"].as_array().unwrap().len(), 1);
    assert_eq!(before["waits"][0]["key"], "FLEET-1");
    assert_eq!(before["waits"][0]["title"], "root");
    let inventory: Value = serde_json::from_str(&f.ok(&[
        "ls",
        "--state",
        "ready",
        "--unowned",
        "--field",
        "kind=work",
        "--json",
    ]))
    .unwrap();
    assert_eq!(inventory["tasks"].as_array().unwrap().len(), 4);
    assert_eq!(inventory["tasks"][1]["waits"][0]["key"], "FLEET-1");
    let root_before = f.show("FLEET-1");
    f.fail(&["depends", "add", "FLEET-1", "FLEET-3"], "cycle");
    f.fail(&["depends", "add", "FLEET-1", "FLEET-1"], "itself");
    f.fail(
        &["depends", "add", "FLEET-1", "OTHER-1"],
        "does not match any project in this home",
    );
    f.fail(&["depends", "add", "FLEET-1", "FLEET-999"], "FLEET-999");
    f.fail(&["rm", "FLEET-5", "FLEET-1"], "cannot delete FLEET-1");
    assert_eq!(f.show("FLEET-1"), root_before);
    assert_eq!(f.show("FLEET-5")["title"], "other kind");
    f.ok(&["mv", "FLEET-1", "closed"]);
    assert_eq!(f.pickup(), vec!["FLEET-2", "FLEET-4"]);
    assert_eq!(f.show("FLEET-3")["waits"].as_array().unwrap().len(), 1);
    f.ok(&["mv", "FLEET-2", "closed"]);
    assert_eq!(f.pickup(), vec!["FLEET-3", "FLEET-4"]);
    let leaf = f.show("FLEET-3");
    let leaf_uid = leaf["uid"].as_str().unwrap();
    f.ok(&["mv", "FLEET-1", "ready"]);
    assert_eq!(f.pickup(), vec!["FLEET-1"]);
    let claim = [
        "claim", "FLEET-3", "--uid", leaf_uid, "--owner", "bob", "--from", "ready", "--to",
        "doing", "--json",
    ];
    f.fail(&claim, "FLEET-1");
    assert_eq!(f.show("FLEET-3")["state"], "ready");
    f.ok(&["mv", "FLEET-1", "closed"]);
    f.ok(&claim);
    f.ok(&["mv", "FLEET-1", "ready"]);
    let claimed = f.show("FLEET-3");
    assert_eq!(claimed["fields"]["owner"], "bob");
    assert_eq!(claimed["state"], "doing");
    assert_eq!(claimed["waits"][0]["key"], "FLEET-1");
    f.ok(&[
        "release", "FLEET-3", "--uid", leaf_uid, "--owner", "bob", "--from", "doing", "--to",
        "ready",
    ]);
    for task in ["FLEET-2", "FLEET-3", "FLEET-4", "FLEET-4"] {
        f.ok(&["depends", "remove", task, "FLEET-1"]);
    }
    f.ok(&["rm", "FLEET-1"]);
    assert_eq!(f.pickup(), vec!["FLEET-3", "FLEET-4"]);
}

#[test]
fn markdown_prerequisites() {
    exercise(false);
}

#[test]
fn local_db_prerequisites() {
    exercise(true);
}

fn set_links(path: &Path, links: &str) {
    let old = std::fs::read_to_string(path).unwrap();
    let new = old.replacen("---\n", &format!("---\n{links}\n"), 1);
    std::fs::write(path, new).unwrap();
}

#[test]
fn hand_edits_remain_visible_and_fail_closed() {
    let f = Fixture::new(false);
    f.add("root");
    f.add("leaf");
    let missing = cadet_core::TaskUid::generate();
    set_links(
        &f.file("leaf"),
        &format!("depends_on: [\"{}\"]", missing.as_str()),
    );
    assert_eq!(f.show("FLEET-2")["waits"][0]["reason"], "missing");
    assert_eq!(f.pickup(), vec!["FLEET-1"]);
    let uid = f.show("FLEET-2")["uid"].as_str().unwrap().to_string();
    f.fail(
        &[
            "claim", "FLEET-2", "--uid", &uid, "--owner", "bob", "--from", "ready", "--to", "doing",
        ],
        missing.as_str(),
    );
    f.ok(&["depends", "remove", "FLEET-2", missing.as_str()]);
    assert_eq!(f.pickup(), vec!["FLEET-1", "FLEET-2"]);
    f.ok(&["depends", "add", "FLEET-2", "FLEET-1"]);
    set_links(&f.file("root"), &format!("depends_on: [\"{uid}\"]"));
    assert_eq!(f.show("FLEET-2")["waits"][0]["reason"], "cycle");
    assert!(f.pickup().is_empty());
    f.ok(&["depends", "remove", "FLEET-1", "FLEET-2"]);
    assert_eq!(f.pickup(), vec!["FLEET-1"]);
    set_links(&f.file("root"), "depends_on:\n  nested: broken");
    assert_eq!(f.show("FLEET-1")["waits"][0]["reason"], "invalid_uid");
    assert!(f.pickup().is_empty());
    let text = std::fs::read_to_string(f.file("root")).unwrap();
    std::fs::write(
        f.file("root"),
        text.replace("depends_on:\n  nested: broken\n", ""),
    )
    .unwrap();
    assert_eq!(f.pickup(), vec!["FLEET-1"]);
}

#[test]
fn markdown_relation_writes_preserve_unrelated_bytes_and_undo() {
    let f = Fixture::new(false);
    f.add("root");
    f.add("leaf");
    let path = f.file("leaf");
    let original = std::fs::read_to_string(&path).unwrap().replacen(
        "---\n",
        "---\n# someone's note\nunknown:\n  nested: 'original'\n",
        1,
    ) + "\n body with trailing spaces  \n";
    std::fs::write(&path, &original).unwrap();
    f.ok(&["depends", "add", "FLEET-2", "FLEET-1"]);
    let updated = std::fs::read_to_string(&path).unwrap();
    assert!(updated.contains("# someone's note\nunknown:\n  nested: 'original'\n"));
    assert!(updated.ends_with("\n body with trailing spaces  \n"));
    f.fail(&["depends", "add", "FLEET-2", "FLEET-2"], "itself");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);
    f.undo();
    assert_eq!(f.show("FLEET-2")["depends_on"], serde_json::json!([]));
}

#[test]
fn a_changed_display_key_keeps_the_uid_link() {
    let f = Fixture::new(false);
    f.add("root");
    f.add("leaf");
    let root = f.show("FLEET-1");
    f.ok(&["depends", "add", "FLEET-2", "FLEET-1"]);
    let path = f.file("root");
    let old = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, old.replace("key: FLEET-1", "key: FLEET-12")).unwrap();
    let wait = f.show("FLEET-2")["waits"][0].clone();
    assert_eq!(wait["uid"], root["uid"]);
    assert_eq!(wait["key"], "FLEET-12");
    f.ok(&["mv", "FLEET-12", "closed"]);
    assert_eq!(f.pickup(), vec!["FLEET-2"]);
}

#[test]
fn a_block_list_with_separators_keeps_every_prerequisite() {
    let f = Fixture::new(false);
    f.add("root");
    f.add("open");
    f.add("leaf");
    f.ok(&["mv", "FLEET-1", "closed"]);
    let first = f.show("FLEET-1")["uid"].as_str().unwrap().to_string();
    let second = f.show("FLEET-2")["uid"].as_str().unwrap().to_string();
    let leaf = f.show("FLEET-3")["uid"].as_str().unwrap().to_string();
    set_links(
        &f.file("leaf"),
        &format!("depends_on:\n  - \"{first}\"\n\n# another requirement\n  - \"{second}\""),
    );
    assert_eq!(f.show("FLEET-3")["depends_on"].as_array().unwrap().len(), 2);
    assert_eq!(f.pickup(), vec!["FLEET-2"]);
    f.fail(&["rm", "FLEET-2"], "FLEET-3");
    f.fail(
        &[
            "claim", "FLEET-3", "--uid", &leaf, "--owner", "bob", "--from", "ready", "--to",
            "doing",
        ],
        "FLEET-2",
    );
    f.ok(&["depends", "remove", "FLEET-3", "FLEET-2"]);
    assert_eq!(f.pickup(), vec!["FLEET-2", "FLEET-3"]);
    assert!(
        std::fs::read_to_string(f.file("leaf"))
            .unwrap()
            .contains("# another requirement\n")
    );
    assert_eq!(f.show("FLEET-3")["depends_on"].as_array().unwrap().len(), 1);
}

#[test]
fn a_pending_dependent_protects_its_prerequisite_from_deletion() {
    let f = Fixture::new(false);
    f.add("root");
    f.add("leaf");
    f.ok(&["depends", "add", "FLEET-2", "FLEET-1"]);
    let path = f.file("leaf");
    let temporary = f.home.path().join("leaf.md");
    std::fs::rename(&path, &temporary).unwrap();
    f.fail(&["rm", "FLEET-1"], "FLEET-2");
    std::fs::rename(&temporary, &path).unwrap();
    f.ok(&["depends", "remove", "FLEET-2", "FLEET-1"]);
    let uid = f.show("FLEET-1")["uid"].as_str().unwrap().to_string();
    std::fs::write(
        f.file("pending"),
        format!("---\nstate: ready\ntitle: pending\ndepends_on: [\"{uid}\"] # wait\n---\n"),
    )
    .unwrap();
    f.fail(&["rm", "FLEET-1"], "pending.md");
}

#[test]
fn a_prerequisite_with_ambiguous_state_cannot_satisfy_a_link() {
    let f = Fixture::new(false);
    f.add("root");
    f.add("leaf");
    let root = f.show("FLEET-1")["uid"].as_str().unwrap().to_string();
    let leaf = f.show("FLEET-2")["uid"].as_str().unwrap().to_string();
    set_links(
        &f.file("leaf"),
        &format!("depends_on: [\"{root}\",] # explanation"),
    );
    f.ok(&["mv", "FLEET-1", "closed"]);
    assert_eq!(f.pickup(), vec!["FLEET-2"]);
    let path = f.file("root");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace("state: closed", "state: ready\nstate: closed"),
    )
    .unwrap();
    assert!(f.pickup().is_empty());
    assert_eq!(
        f.show("FLEET-2")["waits"][0]["reason"],
        "invalid_dependency"
    );
    f.fail(
        &[
            "claim", "FLEET-2", "--uid", &leaf, "--owner", "bob", "--from", "ready", "--to",
            "doing",
        ],
        "FLEET-1",
    );
}

#[test]
fn a_state_receipt_never_reports_an_unwritten_duplicate_state() {
    let f = Fixture::new(false);
    f.add("root");
    let path = f.file("root");
    let text = std::fs::read_to_string(&path)
        .unwrap()
        .replace("state: ready", "state: closed\nstate: ready");
    std::fs::write(&path, &text).unwrap();
    f.fail(
        &["mv", "FLEET-1", "closed", "--json"],
        "ambiguous task UID, key or state",
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(f.show("FLEET-1")["state"], "ready");
}

#[test]
fn a_nested_dependency_list_is_malformed() {
    let f = Fixture::new(false);
    f.add("root");
    f.add("leaf");
    f.ok(&["mv", "FLEET-1", "closed"]);
    let root = f.show("FLEET-1")["uid"].as_str().unwrap().to_string();
    set_links(&f.file("leaf"), &format!("depends_on:\n  - - \"{root}\""));
    assert!(f.pickup().is_empty());
    assert_eq!(f.show("FLEET-2")["waits"][0]["reason"], "invalid_uid");
}

#[test]
fn a_misaligned_dependency_list_is_malformed() {
    let f = Fixture::new(false);
    f.add("root");
    f.add("other");
    f.add("leaf");
    f.ok(&["mv", "FLEET-1", "closed"]);
    f.ok(&["mv", "FLEET-2", "closed"]);
    let first = f.show("FLEET-1")["uid"].as_str().unwrap().to_string();
    let second = f.show("FLEET-2")["uid"].as_str().unwrap().to_string();
    set_links(
        &f.file("leaf"),
        &format!("depends_on:\n  - {first}\n    - {second}"),
    );
    assert!(f.pickup().is_empty());
    assert_eq!(f.show("FLEET-3")["waits"][0]["reason"], "invalid_uid");
    f.fail(&["rm", "FLEET-2"], "FLEET-3");
}

#[test]
fn dependency_mutation_rejects_stale_keys_after_rejected_reconciliation() {
    let f = Fixture::new(false);
    for title in [
        "root", "other", "leaf", "four", "five", "six", "seven", "eight", "nine",
    ] {
        f.add(title);
    }
    f.ok(&["ls", "--all", "--json"]);
    let root = std::fs::read_to_string(f.file("root")).unwrap();
    let other = std::fs::read_to_string(f.file("other")).unwrap();
    std::fs::write(f.file("root"), root.replace("key: FLEET-1", "key: FLEET-2")).unwrap();
    std::fs::write(
        f.file("other"),
        other.replace("key: FLEET-2", "key: FLEET-1"),
    )
    .unwrap();
    for title in ["four", "five", "six", "seven", "eight", "nine"] {
        std::fs::rename(f.file(title), f.home.path().join(format!("{title}.md"))).unwrap();
    }
    f.fail(
        &["depends", "add", "FLEET-3", "FLEET-1"],
        "reconciliation is incomplete",
    );
    assert_eq!(f.show("FLEET-3")["depends_on"], serde_json::json!([]));
}

fn completion_results(local: bool) {
    let f = Fixture::new(local);
    let path = if local {
        f.home.path().join("projects/fleet.toml")
    } else {
        f.vault.path().join("project.toml")
    };
    let old = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, old.replace("\"closed\"", "\"closed\", \"done\"")).unwrap();
    for title in ["first", "second", "leaf", "shared"] {
        f.add(title);
    }
    f.ok(&["add", "held", "--state", "blocked", "--set", "owner=bob"]);
    for (source, target) in [
        ("FLEET-3", "FLEET-1"),
        ("FLEET-3", "FLEET-2"),
        ("FLEET-4", "FLEET-1"),
        ("FLEET-5", "FLEET-1"),
    ] {
        f.ok(&["depends", "add", source, target]);
    }
    let receipt: Value =
        serde_json::from_str(&f.ok(&["mv", "FLEET-1", "closed", "--json"])).unwrap();
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["tasks"][0]["key"], "FLEET-1");
    assert_eq!(
        receipt["unblocked"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["key"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["FLEET-4", "FLEET-5"]
    );
    assert_eq!(f.show("FLEET-5")["fields"]["owner"], "bob");
    assert_eq!(f.show("FLEET-5")["state"], "blocked");
    let no_change: Value = serde_json::from_str(&f.ok(&["done", "FLEET-1", "--json"])).unwrap();
    assert_eq!(no_change["unblocked"], serde_json::json!([]));
    assert_eq!(f.ok(&["mv", "FLEET-1", "ready"]), "FLEET-1 -> ready\n");
    let receipt: Value =
        serde_json::from_str(&f.ok(&["done", "FLEET-1", "FLEET-2", "FLEET-1", "--json"])).unwrap();
    assert_eq!(receipt["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(
        receipt["unblocked"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["key"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["FLEET-3", "FLEET-4", "FLEET-5"]
    );
    let leaf = f.show("FLEET-3");
    assert_eq!(receipt["unblocked"][0]["uid"], leaf["uid"]);
    f.ok(&["mv", "FLEET-2", "ready"]);
    assert_eq!(
        f.ok(&["done", "FLEET-2"]),
        "FLEET-2 done\nunblocked FLEET-3  leaf\n"
    );
}

#[test]
fn markdown_completion_results() {
    completion_results(false);
}
#[test]
fn local_db_completion_results() {
    completion_results(true);
}

#[test]
fn legacy_dependency_field_requires_migration_before_writes() {
    for local in [false, true] {
        let f = Fixture::new(local);
        f.add("root");
        let path = if local {
            f.home.path().join("projects/fleet.toml")
        } else {
            f.vault.path().join("project.toml")
        };
        let original_config = std::fs::read_to_string(&path).unwrap();
        let original = f.show("FLEET-1");
        std::fs::write(
            &path,
            format!(
                "{original_config}\n[[fields]]\nname = \"depends_on\"\ntype = \"list<string>\"\n"
            ),
        )
        .unwrap();
        f.fail(&["ls", "--json"], "rename the existing custom field");
        f.fail(
            &["mv", "FLEET-1", "doing"],
            "rename the existing custom field",
        );
        std::fs::write(&path, original_config).unwrap();
        assert_eq!(f.show("FLEET-1"), original);
    }
}

#[test]
fn blocked_reason_rule_is_project_local_and_survives_config_edits() {
    for local in [false, true] {
        let f = Fixture::new(local);
        let path = if local {
            f.home.path().join("projects/fleet.toml")
        } else {
            f.vault.path().join("project.toml")
        };
        let config = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{config}\n[[fields]]\nname = \"hold_reason\"\ntype = \"text\"\n\n[rules]\nrequire_hold_reason = true\n")).unwrap();
        f.fail(&["add", "missing", "--state", "blocked"], "hold_reason");
        f.fail(
            &[
                "add",
                "blank",
                "--state",
                "blocked",
                "--set",
                "hold_reason=   ",
            ],
            "hold_reason",
        );
        f.ok(&[
            "add",
            "valid",
            "--state",
            "blocked",
            "--set",
            "hold_reason=waiting",
        ]);
        f.ok(&["add", "open"]);
        let before = f.show("FLEET-2");
        f.fail(&["mv", "FLEET-2", "blocked"], "hold_reason");
        assert_eq!(f.show("FLEET-2"), before);
        f.ok(&["set", "FLEET-2", "hold_reason=waiting"]);
        f.ok(&["mv", "FLEET-2", "blocked"]);
        f.ok(&["project", "state", "add", "review"]);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("require_hold_reason = true")
        );
        f.fail(
            &["add", "still enforced", "--state", "blocked"],
            "hold_reason",
        );
    }
}

#[test]
fn existing_blocked_tasks_and_batch_repair_respect_entry_rule() {
    for local in [false, true] {
        let f = Fixture::new(local);
        f.ok(&["add", "old", "--state", "blocked"]);
        f.ok(&["add", "first", "--state", "doing"]);
        f.ok(&["add", "second", "--state", "doing"]);
        let path = if local {
            f.home.path().join("projects/fleet.toml")
        } else {
            f.vault.path().join("project.toml")
        };
        let config = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{config}\n[[fields]]\nname = \"hold_reason\"\ntype = \"text\"\n\n[rules]\nrequire_hold_reason = true\n")).unwrap();
        f.ok(&["set", "FLEET-1", "owner=alice"]);
        f.ok(&["mv", "FLEET-1", "ready"]);
        f.ok(&["set", "FLEET-2", "hold_reason=waiting"]);
        let first = f.show("FLEET-2");
        let second = f.show("FLEET-3");
        f.fail(
            &["project", "state", "rm", "doing", "--move-to", "blocked"],
            "hold_reason",
        );
        assert_eq!(f.show("FLEET-2"), first);
        assert_eq!(f.show("FLEET-3"), second);
    }
}

#[test]
fn invalid_hold_reason_declarations_are_rejected() {
    for declaration in ["", "[[fields]]\nname = \"hold_reason\"\ntype = \"int\"\n"] {
        let f = Fixture::new(false);
        let path = f.vault.path().join("project.toml");
        let config = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            format!("{config}\n{declaration}\n[rules]\nrequire_hold_reason = true\n"),
        )
        .unwrap();
        f.fail(&["ls"], "string or text hold_reason");
    }
}

#[test]
fn rename_to_blocked_fails_before_changing_config() {
    let f = Fixture::new(false);
    f.ok(&["project", "state", "rm", "blocked"]);
    f.ok(&["add", "held", "--state", "doing"]);
    let path = f.vault.path().join("project.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{config}\n[[fields]]\nname = \"hold_reason\"\ntype = \"text\"\n\n[rules]\nrequire_hold_reason = true\n")).unwrap();
    let before = std::fs::read_to_string(&path).unwrap();
    f.fail(
        &["project", "state", "rename", "doing", "blocked"],
        "hold_reason",
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    assert_eq!(f.show("FLEET-1")["state"], "doing");
}
