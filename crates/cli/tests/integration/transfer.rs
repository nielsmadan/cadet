use crate::shared::isolate;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Barrier};

struct Home {
    dir: tempfile::TempDir,
    root: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            root: tempfile::tempdir().unwrap(),
        }
    }

    fn run_bin(&self, bin: &Path, project: Option<&str>, args: &[&str]) -> Output {
        let mut cmd = Command::new(bin);
        isolate(&mut cmd);
        cmd.env("CADET_HOME", self.dir.path())
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path());
        if let Some(p) = project {
            cmd.args(["--project", p]);
        }
        cmd.args(args).output().unwrap()
    }

    fn run(&self, project: Option<&str>, args: &[&str]) -> Output {
        self.run_bin(Path::new(env!("CARGO_BIN_EXE_cadet")), project, args)
    }

    fn ok(&self, project: Option<&str>, args: &[&str]) -> String {
        let out = self.run(project, args);
        assert!(
            out.status.success(),
            "{args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn fail(&self, project: Option<&str>, args: &[&str], needle: &str) -> String {
        let out = self.run(project, args);
        assert!(
            !out.status.success(),
            "{args:?} unexpectedly succeeded:\nstdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            stderr.contains(needle),
            "{args:?}: expected {needle:?} in stderr, got:\nstdout: {}\nstderr: {stderr}",
            String::from_utf8_lossy(&out.stdout),
        );
        stderr
    }

    fn fail_output(&self, project: Option<&str>, args: &[&str]) -> (String, String) {
        let out = self.run(project, args);
        assert!(
            !out.status.success(),
            "{args:?} unexpectedly succeeded:\nstdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    fn add_markdown(&self, id: &str, prefix: &str) -> PathBuf {
        let path = self.root.path().join(id);
        self.ok(
            None,
            &[
                "project",
                "add",
                id,
                "--backend",
                "markdown",
                "--path",
                path.to_str().unwrap(),
                "--prefix",
                prefix,
            ],
        );
        path
    }

    fn add_local_db(&self, id: &str, prefix: &str) -> PathBuf {
        let path = self.root.path().join(format!("{id}.db"));
        self.ok(
            None,
            &[
                "project",
                "add",
                id,
                "--backend",
                "local-db",
                "--path",
                path.to_str().unwrap(),
                "--prefix",
                prefix,
            ],
        );
        path
    }

    fn show_json(&self, project: &str, key: &str) -> Value {
        let out = self.ok(Some(project), &["show", key, "--json"]);
        serde_json::from_str::<Value>(&out).unwrap()
    }
}

fn append_toml(path: &Path, extra: &str) {
    let mut cfg = std::fs::read_to_string(path).unwrap();
    cfg.push_str(extra);
    std::fs::write(path, cfg).unwrap();
}

#[test]
fn help_cross_references_mv_and_transfer() {
    let h = Home::new();
    let mv_help = h.ok(None, &["mv", "--help"]);
    let transfer_help = h.ok(None, &["transfer", "--help"]);
    assert!(mv_help.contains("transfer"), "{mv_help}");
    assert!(transfer_help.contains("mv"), "{transfer_help}");
}

#[test]
fn restoring_both_local_databases_immediately_after_a_transfer_rebuilds_both_lists() {
    let h = Home::new();
    let source = h.add_local_db("source", "S");
    let target = h.add_local_db("target", "T");
    h.ok(Some("source"), &["add", "source task"]);
    h.ok(Some("target"), &["add", "target task"]);
    let listed = |id| {
        let json = h.ok(Some(id), &["ls", "--all", "--json"]);
        let value: Value = serde_json::from_str(&json).unwrap();
        value["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["title"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(listed("source"), ["source task"]);
    assert_eq!(listed("target"), ["target task"]);
    for db in [&source, &target] {
        let backup = db.with_extension("backup");
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
            .unwrap();
    }

    h.ok(Some("source"), &["transfer", "S-1", "--to", "target"]);
    for db in [&source, &target] {
        std::fs::rename(db.with_extension("backup"), db).unwrap();
    }

    assert_eq!(listed("source"), ["source task"]);
    assert_eq!(listed("target"), ["target task"]);
    let next = h.ok(Some("target"), &["add", "after restore"]);
    assert!(next.starts_with("T-3"), "{next}");
}

#[test]
fn markdown_to_local_db_and_back_preserves_uid_created_and_fields() {
    let h = Home::new();
    let md_dir = h.add_markdown("alpha", "ALF");
    let db_path = h.add_local_db("beta", "BET");
    let fields_toml = "\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n\
                       \n[[fields]]\nname = \"size\"\ntype = \"int\"\nrequired = false\n";
    append_toml(&md_dir.join("project.toml"), fields_toml);
    append_toml(&db_path.with_extension("toml"), fields_toml);

    h.ok(
        Some("alpha"),
        &[
            "add",
            "Round trip task | Detailed body text",
            "--priority",
            "high",
            "--due",
            "2026-09-15",
            "--tag",
            "backend",
            "--tag",
            "urgent",
            "--set",
            "size=5",
        ],
    );
    let before = h.show_json("alpha", "ALF-1")["task"].clone();
    let uid = before["uid"].as_str().unwrap().to_string();
    let created = before["created"].as_str().unwrap().to_string();

    // Claim in alpha so owner moves along too.
    h.ok(
        Some("alpha"),
        &[
            "claim", "ALF-1", "--uid", &uid, "--owner", "alice", "--from", "todo", "--to", "doing",
        ],
    );

    // Dry-run preview shows claimed owner and moves nothing.
    let preview = h.ok(
        Some("alpha"),
        &["transfer", "ALF-1", "--to", "beta", "--dry-run"],
    );
    assert!(preview.contains("ALF-1 -> beta"), "{preview}");
    assert!(preview.contains("claimed by alice"), "{preview}");
    assert_eq!(h.show_json("alpha", "ALF-1")["task"]["key"], "ALF-1");

    // Transfer Markdown -> local-db.
    let moved_out = h.ok(Some("alpha"), &["transfer", "ALF-1", "--to", "beta"]);
    assert!(moved_out.contains("ALF-1 -> beta/BET-1"), "{moved_out}");

    let in_beta = h.show_json("beta", "BET-1")["task"].clone();
    assert_eq!(in_beta["uid"], uid);
    assert_eq!(in_beta["created"], created);
    assert_eq!(in_beta["title"], "Round trip task");
    assert_eq!(
        in_beta["body"].as_str().unwrap().trim(),
        "Detailed body text"
    );
    assert_eq!(in_beta["priority"], "high");
    assert_eq!(in_beta["due"], "2026-09-15");
    assert_eq!(in_beta["state"], "doing");
    assert_eq!(in_beta["fields"]["owner"], "alice");
    assert_eq!(in_beta["fields"]["size"], 5);
    assert_eq!(in_beta["tags"], serde_json::json!(["backend", "urgent"]));

    // Transfer back local-db -> Markdown.
    let back_out = h.ok(Some("beta"), &["transfer", "BET-1", "--to", "alpha"]);
    assert!(back_out.contains("BET-1 -> alpha/ALF-2"), "{back_out}");

    let back = h.show_json("alpha", "ALF-2")["task"].clone();
    assert_eq!(back["uid"], uid);
    assert_eq!(back["created"], created);
    assert_eq!(back["title"], "Round trip task");
    assert_eq!(back["body"].as_str().unwrap().trim(), "Detailed body text");
    assert_eq!(back["fields"]["owner"], "alice");
    assert_eq!(back["fields"]["size"], 5);
    assert_eq!(back["state"], "doing");
}

#[test]
fn incompatible_state_and_fields_refused_all_or_nothing_then_accepted_with_flags() {
    let h = Home::new();
    let src_dir = h.add_markdown("src", "SRC");
    let dst_dir = h.add_markdown("dst", "DST");

    let mut src_cfg = std::fs::read_to_string(src_dir.join("project.toml")).unwrap();
    src_cfg = src_cfg.replace("\"doing\"", "\"review\", \"doing\"");
    src_cfg.push_str(
        "\n[[fields]]\nname = \"shared\"\ntype = \"string\"\nrequired = false\n\
         \n[[fields]]\nname = \"extra\"\ntype = \"string\"\nrequired = false\n\
         \n[[fields]]\nname = \"kind\"\ntype = \"enum\"\nvalues = [\"a\", \"b\"]\nrequired = false\n\
         \n[[fields]]\nname = \"score\"\ntype = \"int\"\nrequired = false\n",
    );
    std::fs::write(src_dir.join("project.toml"), src_cfg).unwrap();

    append_toml(
        &dst_dir.join("project.toml"),
        "\n[[fields]]\nname = \"shared\"\ntype = \"string\"\nrequired = false\n\
         \n[[fields]]\nname = \"kind\"\ntype = \"enum\"\nvalues = [\"a\"]\nrequired = false\n\
         \n[[fields]]\nname = \"score\"\ntype = \"string\"\nrequired = false\n",
    );

    h.ok(Some("src"), &["add", "Clean task", "--set", "shared=keep"]);
    h.ok(
        Some("src"),
        &[
            "add",
            "Mismatched task",
            "--state",
            "review",
            "--set",
            "shared=yes",
            "--set",
            "extra=dropme",
            "--set",
            "kind=b",
            "--set",
            "score=42",
        ],
    );

    // Without flags: refused, all-or-nothing (SRC-1 must NOT move either).
    let (refused_out, refused_err) =
        h.fail_output(Some("src"), &["transfer", "SRC-1", "SRC-2", "--to", "dst"]);
    assert!(refused_err.contains("cannot transfer"), "{refused_err}");
    assert!(refused_out.contains("review"), "{refused_out}");
    assert!(refused_out.contains("extra"), "{refused_out}");
    assert!(refused_out.contains("kind"), "{refused_out}");
    assert!(refused_out.contains("score"), "{refused_out}");
    let dst_ls: Value =
        serde_json::from_str(&h.ok(Some("dst"), &["ls", "--all", "--json"])).unwrap();
    assert!(dst_ls["tasks"].as_array().unwrap().is_empty());

    // JSON preview reports schema_version=1, ready=false and lists mismatches by task.
    let prev_out = h.run(
        Some("src"),
        &[
            "transfer",
            "SRC-1",
            "SRC-2",
            "--to",
            "dst",
            "--dry-run",
            "--json",
        ],
    );
    assert!(!prev_out.status.success());
    let prev: Value = serde_json::from_slice(&prev_out.stdout).unwrap();
    assert_eq!(prev["schema_version"], 1);
    assert_eq!(prev["ready"], false);
    assert_eq!(prev["tasks"][1]["from_key"], "SRC-2");
    assert!(
        prev["tasks"][1]["state_error"]
            .as_str()
            .unwrap()
            .contains("review")
    );
    assert_eq!(
        prev["tasks"][1]["incompatible_fields"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // With --state todo --drop-fields --json: moves both and reports dropped fields.
    let run_out = h.ok(
        Some("src"),
        &[
            "transfer",
            "SRC-1",
            "SRC-2",
            "--to",
            "dst",
            "--state",
            "todo",
            "--drop-fields",
            "--json",
        ],
    );
    let parsed: Value = serde_json::from_str(&run_out).unwrap();
    assert_eq!(parsed["schema_version"], 1);
    assert_eq!(parsed["moved"].as_array().unwrap().len(), 2);
    let m2 = &parsed["moved"][1];
    assert_eq!(m2["from_key"], "SRC-2");
    assert_eq!(m2["state"], "todo");
    assert_eq!(m2["state_from"], "review");
    let dropped: Vec<&str> = m2["dropped_fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(dropped, vec!["extra", "kind", "score"]);

    let dst2 = h.show_json("dst", "DST-2")["task"].clone();
    assert_eq!(dst2["fields"]["shared"], "yes");
    assert!(dst2["fields"].get("extra").is_none());
    assert!(dst2["fields"].get("kind").is_none());
    assert!(dst2["fields"].get("score").is_none());
}

#[test]
fn old_key_single_and_double_hop_deleted_index_never_reused_and_synced_rename() {
    let h = Home::new();
    let dir_a = h.add_markdown("a", "A");
    let dir_b = h.add_markdown("b", "B");
    let dir_c = h.add_markdown("c", "C");

    h.ok(Some("a"), &["add", "Traveler"]);
    h.ok(Some("a"), &["add", "Stayer"]);
    let orig_uid = h.show_json("a", "A-1")["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();

    // Move 1: a -> b
    h.ok(Some("a"), &["transfer", "A-1", "--to", "b"]);
    let show1 = h.ok(Some("a"), &["show", "A-1"]);
    assert!(show1.contains("A-1 is now b/B-1"), "{show1}");
    assert!(show1.contains("Traveler"), "{show1}");

    // Move 2: b -> c
    h.ok(Some("b"), &["transfer", "B-1", "--to", "c"]);
    let show2 = h.ok(Some("a"), &["show", "A-1"]);
    assert!(show2.contains("A-1 is now c/C-1"), "{show2}");
    let show2_json = h.show_json("a", "A-1");
    assert_eq!(show2_json["moved_from"]["project"], "a");
    assert_eq!(show2_json["moved_from"]["key"], "A-1");
    assert_eq!(show2_json["task"]["project"], "c");
    assert_eq!(show2_json["task"]["key"], "C-1");
    assert_eq!(show2_json["task"]["uid"], orig_uid);

    // depends add/remove follows old key A-1 all the way to c/C-1.
    h.ok(Some("a"), &["depends", "add", "A-2", "A-1"]);
    let a2 = h.show_json("a", "A-2")["task"].clone();
    assert_eq!(a2["waits"][0]["project"], "c");
    assert_eq!(a2["waits"][0]["key"], "C-1");
    h.ok(Some("a"), &["depends", "remove", "A-2", "A-1"]);
    let a2_after = h.show_json("a", "A-2")["task"].clone();
    assert!(a2_after["waits"].as_array().is_none_or(Vec::is_empty));

    // Mutating commands on old key A-1 fail naming c/C-1.
    h.fail(Some("a"), &["set", "A-1", "title=No"], "c/C-1");
    h.fail(Some("a"), &["mv", "A-1", "doing"], "c/C-1");
    h.fail(Some("a"), &["done", "A-1"], "c/C-1");
    h.fail(Some("a"), &["rm", "A-1"], "c/C-1");

    // Delete index.db -> show A-1 still works, AND new tasks in a & b never reuse A-1 or B-1.
    let index_db = h.dir.path().join("index.db");
    assert!(index_db.exists());
    std::fs::remove_file(&index_db).unwrap();

    let show_after_del_idx = h.ok(Some("a"), &["show", "A-1"]);
    assert!(
        show_after_del_idx.contains("A-1 is now c/C-1"),
        "{show_after_del_idx}"
    );
    let added_a = h.ok(Some("a"), &["add", "New in A"]);
    assert!(added_a.contains("A-3"), "must not reuse A-1: {added_a}");
    let added_b = h.ok(Some("b"), &["add", "New in B"]);
    assert!(added_b.contains("B-2"), "must not reuse B-1: {added_b}");

    // On a second machine where `c` is registered under a different project ID,
    // `show A-1` still finds the task by UID; and when neither `b` nor `c` exists, it prints
    // where it was recorded without failing as corrupt.
    let h2 = Home::new();
    h2.ok(
        None,
        &[
            "project",
            "add",
            "a-copy",
            "--backend",
            "markdown",
            "--path",
            dir_a.to_str().unwrap(),
            "--prefix",
            "A",
            "--force",
        ],
    );
    h2.ok(
        None,
        &[
            "project",
            "add",
            "c-renamed",
            "--backend",
            "markdown",
            "--path",
            dir_c.to_str().unwrap(),
            "--prefix",
            "C",
            "--force",
        ],
    );
    let synced_show = h2.ok(Some("a-copy"), &["show", "A-1"]);
    assert!(
        synced_show.contains("A-1 is now c-renamed/C-1"),
        "{synced_show}"
    );

    let h3 = Home::new();
    h3.ok(
        None,
        &[
            "project",
            "add",
            "a-only",
            "--backend",
            "markdown",
            "--path",
            dir_a.to_str().unwrap(),
            "--prefix",
            "A",
            "--force",
        ],
    );
    let recorded_only = h3.fail(Some("a-only"), &["show", "A-1"], "b/B-1");
    assert!(
        recorded_only.contains("is not on this machine"),
        "{recorded_only}"
    );

    // Removing C-1 in c makes `show A-1` exit 1 naming c/C-1,
    // while `depends remove A-2 A-1` still succeeds using the forwarding record's UID.
    h.ok(Some("a"), &["depends", "add", "A-2", "A-1"]);
    for entry in std::fs::read_dir(&dir_c).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "md") {
            std::fs::remove_file(p).unwrap();
        }
    }
    h.fail(Some("a"), &["show", "A-1"], "c/C-1");
    h.ok(Some("a"), &["depends", "remove", "A-2", "A-1"]);
    let a2_cleaned = h.show_json("a", "A-2")["task"].clone();
    assert!(a2_cleaned["waits"].as_array().is_none_or(Vec::is_empty));
    let _ = dir_b;
}

#[test]
fn links_three_tasks_together_and_staying_waiter_both_directions_and_unreadable_project() {
    let h = Home::new();
    let dir_a = h.add_markdown("a", "A");
    let dir_b = h.add_markdown("b", "B");
    let dir_c = h.add_markdown("c", "C");
    let owner = "\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n";
    append_toml(&dir_a.join("project.toml"), owner);
    append_toml(&dir_b.join("project.toml"), owner);

    // 3 linked tasks: A-3 -> A-2 -> A-1, moved together in reverse CLI order to verify topological ordering.
    h.ok(Some("a"), &["add", "Chain 1"]);
    h.ok(Some("a"), &["add", "Chain 2"]);
    h.ok(Some("a"), &["add", "Chain 3"]);
    h.ok(Some("a"), &["depends", "add", "A-2", "A-1"]);
    h.ok(Some("a"), &["depends", "add", "A-3", "A-2"]);

    // Staying task waits on moved task: A-4 -> A-5 (A-5 moves).
    h.ok(Some("a"), &["add", "Stay waiter"]);
    h.ok(Some("a"), &["add", "Moved prereq"]);
    h.ok(Some("a"), &["depends", "add", "A-4", "A-5"]);

    // Moved task waits on staying task: A-6 -> A-7 (A-6 moves).
    h.ok(Some("a"), &["add", "Moved waiter"]);
    h.ok(Some("a"), &["add", "Stay prereq"]);
    h.ok(Some("a"), &["depends", "add", "A-6", "A-7"]);

    // Unreadable third project blocks transfer (broken project.toml, and unreadable file on unix).
    let orig_c_toml = std::fs::read_to_string(dir_c.join("project.toml")).unwrap();
    std::fs::write(dir_c.join("project.toml"), "not [ valid toml").unwrap();
    h.fail(
        Some("a"),
        &["transfer", "A-3", "A-2", "A-1", "--to", "b"],
        "c",
    );
    std::fs::write(dir_c.join("project.toml"), orig_c_toml).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let stray = dir_c.join("broken.md");
        std::fs::write(&stray, "---\ntitle: broken\n---\n").unwrap();
        std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o000)).unwrap();
        h.fail(
            Some("a"),
            &["transfer", "A-3", "A-2", "A-1", "--to", "b"],
            "c",
        );
        std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&stray).unwrap();
    }

    // Transfer chain + A-5 + A-6 together.
    h.ok(
        Some("a"),
        &["transfer", "A-3", "A-2", "A-1", "A-5", "A-6", "--to", "b"],
    );

    // Verify chain links intact in b.
    let b2 = h.show_json("b", "B-2")["task"].clone();
    let b3 = h.show_json("b", "B-3")["task"].clone();
    assert_eq!(b2["waits"][0]["key"], "B-1");
    assert_eq!(b3["waits"][0]["key"], "B-2");

    // Staying A-4 waits on moved b/B-4, and claim is refused until B-4 is done.
    let a4 = h.show_json("a", "A-4")["task"].clone();
    assert_eq!(a4["waits"][0]["project"], "b");
    assert_eq!(a4["waits"][0]["key"], "B-4");
    let a4_uid = a4["uid"].as_str().unwrap().to_string();
    h.fail(
        Some("a"),
        &[
            "claim", "A-4", "--uid", &a4_uid, "--owner", "bob", "--from", "todo", "--to", "doing",
        ],
        "b/B-4",
    );
    h.ok(Some("b"), &["done", "B-4"]);
    h.ok(
        Some("a"),
        &[
            "claim", "A-4", "--uid", &a4_uid, "--owner", "bob", "--from", "todo", "--to", "doing",
        ],
    );

    // Moved b/B-5 waits on staying a/A-7.
    let b5 = h.show_json("b", "B-5")["task"].clone();
    assert_eq!(b5["waits"][0]["project"], "a");
    assert_eq!(b5["waits"][0]["key"], "A-7");
    let _ = dir_b;
}

#[test]
fn undo_refused_on_source_and_target_even_with_force_and_later_edits_undoable() {
    let h = Home::new();
    h.add_markdown("a", "A");
    h.add_markdown("b", "B");
    h.ok(Some("a"), &["add", "Undo check"]);
    h.ok(Some("a"), &["transfer", "A-1", "--to", "b"]);

    let expected_reverse = "cadet --project b transfer B-1 --to a";
    h.fail(Some("a"), &["undo"], expected_reverse);
    h.fail(Some("a"), &["undo", "--force"], expected_reverse);
    h.fail(Some("b"), &["undo"], expected_reverse);
    h.fail(Some("b"), &["undo", "--force"], expected_reverse);

    // A later normal edit in b is still undoable.
    h.ok(Some("b"), &["set", "B-1", "title=Updated in B"]);
    assert_eq!(h.show_json("b", "B-1")["task"]["title"], "Updated in B");
    let (undo_stdout, undo_stderr) = h.fail_output(Some("b"), &["undo"]);
    let undo_preview = format!("{undo_stdout}{undo_stderr}");
    assert!(undo_preview.contains("--op "), "{undo_preview}");
    let op = undo_preview
        .split("--op ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .trim_end_matches(['.', ')', '`'])
        .to_string();
    h.ok(Some("b"), &["undo", "--op", &op]);
    assert_eq!(h.show_json("b", "B-1")["task"]["title"], "Undo check");
}

#[test]
fn concurrent_opposite_direction_transfers_both_finish_without_deadlock() {
    let h = Arc::new(Home::new());
    let dir_a = h.add_markdown("a", "A");
    let dir_b = h.add_markdown("b", "B");

    // Seed 60 tasks in each project (3 chunks per direction) directly for fast setup.
    for (dir, prefix, label) in [(&dir_a, "A", "From A"), (&dir_b, "B", "From B")] {
        for i in 1..=60 {
            let uid = cadet_core::TaskUid::generate();
            std::fs::write(
                dir.join(format!("{prefix}-{i}-seed-{i}.md")),
                format!(
                    "---\nuid: {}\nkey: {prefix}-{i}\ntitle: {label} {i}\nstate: todo\n\
                     created: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n",
                    uid.as_str()
                ),
            )
            .unwrap();
        }
    }
    // Create and initialize index.db before the two concurrent transfers start.
    h.ok(Some("a"), &["ls"]);
    h.ok(Some("b"), &["ls"]);

    let barrier = Arc::new(Barrier::new(2));
    let h1 = Arc::clone(&h);
    let b1 = Arc::clone(&barrier);
    let t1 = std::thread::spawn(move || {
        let keys: Vec<String> = (1..=60).map(|i| format!("A-{i}")).collect();
        let mut args = vec!["transfer"];
        args.extend(keys.iter().map(String::as_str));
        args.extend(["--to", "b"]);
        b1.wait();
        h1.ok(Some("a"), &args);
    });

    let h2 = Arc::clone(&h);
    let b2 = Arc::clone(&barrier);
    let t2 = std::thread::spawn(move || {
        let keys: Vec<String> = (1..=60).map(|i| format!("B-{i}")).collect();
        let mut args = vec!["transfer"];
        args.extend(keys.iter().map(String::as_str));
        args.extend(["--to", "a"]);
        b2.wait();
        h2.ok(Some("b"), &args);
    });

    t1.join().unwrap();
    t2.join().unwrap();

    let ls_a: Value = serde_json::from_str(&h.ok(Some("a"), &["ls", "--all", "--json"])).unwrap();
    let ls_b: Value = serde_json::from_str(&h.ok(Some("b"), &["ls", "--all", "--json"])).unwrap();
    assert_eq!(ls_a["tasks"].as_array().unwrap().len(), 60);
    assert_eq!(ls_b["tasks"].as_array().unwrap().len(), 60);
    // CLI uses the registry's fair FIFO lock under locks/, leaving zero lock files in transfers/.
    let leftover: Vec<String> = std::fs::read_dir(h.dir.path().join("transfers"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        leftover.is_empty(),
        "expected transfers/ to be empty after completion, found {leftover:?}"
    );
}

#[test]
fn doctor_reports_open_transfers_malformed_records_and_reused_keys() {
    let h = Home::new();
    let dir_a = h.add_markdown("a", "A");
    h.add_markdown("b", "B");
    h.ok(Some("a"), &["add", "Healthy task"]);
    h.ok(Some("a"), &["add", "Reused key task"]);
    let a1 = h.show_json("a", "A-1")["task"].clone();
    let uid = a1["uid"].as_str().unwrap().to_string();
    let a2 = h.show_json("a", "A-2")["task"].clone();
    let uid2 = a2["uid"].as_str().unwrap().to_string();

    // 1. Open transfer intent for A-1 (with forwarding record already present, e.g. AfterForwardingRecord).
    std::fs::create_dir_all(h.dir.path().join("transfers")).unwrap();
    let intent_json = serde_json::json!({
        "version": 1,
        "uid": uid,
        "source_project": "a",
        "source_key": "A-1",
        "source_revision": "rev",
        "target_project": "b",
        "target_is_remote": false,
        "target_key": "B-1",
        "target_written_revision": null,
        "stage": "written",
        "state_override": null,
        "drop_fields": false,
        "dropped_fields": [],
        "state_mapped_from": null,
        "batch_uids": [uid],
        "target_task": null,
        "created_at": "2026-01-01T00:00:00Z"
    });
    std::fs::write(
        h.dir.path().join("transfers").join(format!("{uid}.json")),
        serde_json::to_string_pretty(&intent_json).unwrap(),
    )
    .unwrap();

    // 2. Malformed transfer record in transferred/BAD.toml.
    std::fs::create_dir_all(dir_a.join("transferred")).unwrap();
    std::fs::write(
        dir_a.join("transferred").join("BAD.toml"),
        "not [ valid\nline 2",
    )
    .unwrap();

    // 3. Forwarding record for A-1 (open transfer -> NOT reported as reused) and A-2 (no open transfer -> reported as reused).
    std::fs::write(
        dir_a.join("transferred").join("A-1.toml"),
        format!(
            "key = \"A-1\"\nuid = \"{uid}\"\nto_project = \"b\"\nto_key = \"B-1\"\ntransferred_at = \"2026-01-01T00:00:00Z\"\n"
        ),
    )
    .unwrap();
    std::fs::write(
        dir_a.join("transferred").join("A-2.toml"),
        format!(
            "key = \"A-2\"\nuid = \"{uid2}\"\nto_project = \"b\"\nto_key = \"B-2\"\ntransferred_at = \"2026-01-01T00:00:00Z\"\n"
        ),
    )
    .unwrap();

    let out = h.ok(Some("a"), &["doctor"]);
    assert!(
        out.contains("cadet --project a transfer A-1 --to b"),
        "doctor should show open transfer resume cmd: {out}"
    );
    assert!(
        out.contains("BAD.toml"),
        "doctor should report malformed transfer: {out}"
    );
    assert!(
        !out.contains("\\u{000A}") && !out.contains("\\u{000a}"),
        "doctor should show only first line of TOML error without escaped newline: {out}"
    );
    assert!(
        out.contains("transferred key reused: A-2"),
        "doctor should report genuinely reused key A-2: {out}"
    );
    assert!(
        !out.contains("transferred key reused: A-1"),
        "doctor must not report open transfer A-1 as reused key: {out}"
    );

    // Live A-1 takes precedence over transferred/A-1.toml for bare number `1` on show and mv.
    let show_live = h.show_json("a", "1");
    assert_eq!(show_live["task"]["key"], "A-1");
    assert!(show_live.get("moved_from").is_none());
}

#[test]
fn refuse_transfer_from_remote_project_and_source_backed_projects() {
    let h = Home::new();
    h.add_markdown("local", "LOC");
    h.ok(Some("local"), &["add", "Local task"]);
    std::fs::write(
        h.dir.path().join("config.toml"),
        format!(
            "{}\n[projects.\"standalone\"]\nbackend = \"remote\"\nurl = \"http://127.0.0.1:9\"\nremote_project = \"proj\"\n\n[projects.\"srv/proj\"]\nbackend = \"remote\"\nurl = \"http://127.0.0.1:9\"\nremote_project = \"proj\"\nsource = \"srv\"\n\n[sources.remote-srv]\ntype = \"cadet\"\nurl = \"http://127.0.0.1:9\"\n",
            std::fs::read_to_string(h.dir.path().join("config.toml")).unwrap()
        ),
    )
    .unwrap();
    // Standalone remote source -> local is refused naming where to run.
    h.fail(
        Some("standalone"),
        &["transfer", "PRJ-1", "--to", "local"],
        "machine that stores this project",
    );
    // Source-backed remote source -> local is refused naming the host of the source.
    h.fail(
        Some("remote-srv/other"),
        &["transfer", "PRJ-1", "--to", "local"],
        "machine that hosts source `remote-srv`",
    );
    // Between two projects of a source from another machine is refused naming the host of the source.
    h.fail(
        Some("remote-srv/other"),
        &["transfer", "PRJ-1", "--to", "remote-srv/dest"],
        "machine that hosts source `remote-srv`",
    );
}

#[test]
fn cli_cancel_key_validation_blockers_and_already_moved_idempotency() {
    let h = Home::new();
    let src_dir = h.add_markdown("src", "SRC");
    let dst_dir = h.add_markdown("dst", "DST");
    h.add_markdown("other", "OTH");

    let mut src_cfg = std::fs::read_to_string(src_dir.join("project.toml")).unwrap();
    src_cfg = src_cfg.replace("\"doing\"", "\"doing\", \"blocked\"");
    src_cfg.push_str("\n[[fields]]\nname = \"hold_reason\"\ntype = \"string\"\nrequired = false\n");
    std::fs::write(src_dir.join("project.toml"), src_cfg).unwrap();
    let mut dst_cfg = std::fs::read_to_string(dst_dir.join("project.toml")).unwrap();
    dst_cfg = dst_cfg.replace("\"doing\"", "\"doing\", \"blocked\"");
    dst_cfg.push_str(
        "\n[rules]\nrequire_hold_reason = true\n\
         \n[[fields]]\nname = \"hold_reason\"\ntype = \"string\"\nrequired = false\n\
         \n[[fields]]\nname = \"req_field\"\ntype = \"string\"\nrequired = true\n",
    );
    std::fs::write(dst_dir.join("project.toml"), dst_cfg).unwrap();

    h.ok(Some("src"), &["add", "Unique title", "--state", "blocked"]);
    h.ok(Some("src"), &["add", "Second task"]);

    // Key validation: titles, blank keys, mangled keys, duplicate keys all refused.
    h.fail(
        Some("src"),
        &["transfer", "Unique title", "--to", "dst"],
        "does not take titles",
    );
    h.fail(Some("src"), &["transfer", "   ", "--to", "dst"], "empty");
    h.fail(
        Some("src"),
        &["transfer", "SRC-abc", "--to", "dst"],
        "starts like a key",
    );
    // Duplicate keys (SRC-1 and 1) deduplicate cleanly to one planned task.
    let dedup_out = h.ok(
        Some("src"),
        &[
            "transfer",
            "SRC-1",
            "1",
            "--to",
            "other",
            "--state",
            "todo",
            "--dry-run",
            "--json",
        ],
    );
    let dedup: Value = serde_json::from_str(&dedup_out).unwrap();
    assert_eq!(dedup["schema_version"], 1);
    assert_eq!(dedup["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(dedup["tasks"][0]["from_key"], "SRC-1");

    // Blockers: missing_required_fields and blocked state without hold_reason.
    let (blk_out, blk_err) = h.fail_output(Some("src"), &["transfer", "SRC-1", "--to", "dst"]);
    assert!(blk_err.contains("cannot transfer"), "{blk_err}");
    assert!(blk_out.contains("req_field"), "{blk_out}");
    assert!(blk_out.contains("hold_reason"), "{blk_out}");

    // Move SRC-1 to other (mapping blocked -> todo since other has no blocked state).
    h.ok(
        Some("src"),
        &["transfer", "SRC-1", "--to", "other", "--state", "todo"],
    );
    // AlreadyMoved idempotency to same target succeeds and reports already moved.
    let idem = h.ok(Some("src"), &["transfer", "SRC-1", "--to", "other"]);
    assert!(idem.contains("already moved"), "{idem}");
    let idem_json: Value = serde_json::from_str(&h.ok(
        Some("src"),
        &["transfer", "SRC-1", "--to", "other", "--json"],
    ))
    .unwrap();
    assert_eq!(idem_json["schema_version"], 1);
    assert_eq!(idem_json["moved"][0]["already_moved"], true);
    // AlreadyMoved to a DIFFERENT target fails naming current location.
    h.fail(
        Some("src"),
        &["transfer", "SRC-1", "--to", "dst"],
        "other/OTH-1",
    );

    // Cancel CLI: finished transfer fails naming destination; nonexistent fails.
    h.fail(
        Some("src"),
        &["transfer", "--cancel", "SRC-1"],
        "already finished",
    );
    h.fail(
        Some("src"),
        &["transfer", "--cancel", "SRC-2"],
        "no unfinished transfer",
    );

    // Create an open Started transfer intent for SRC-2 and cancel it via CLI --json.
    let src2 = h.show_json("src", "SRC-2")["task"].clone();
    let uid2 = src2["uid"].as_str().unwrap().to_string();
    std::fs::create_dir_all(h.dir.path().join("transfers")).unwrap();
    let intent = serde_json::json!({
        "version": 1,
        "uid": uid2,
        "source_project": "src",
        "source_key": "SRC-2",
        "source_revision": "r",
        "target_project": "other",
        "target_is_remote": false,
        "target_key": null,
        "target_written_revision": null,
        "stage": "started",
        "state_override": null,
        "drop_fields": false,
        "dropped_fields": [],
        "state_mapped_from": null,
        "target_task": null,
        "created_at": "2026-01-01T00:00:00Z"
    });
    std::fs::write(
        h.dir.path().join("transfers").join(format!("{uid2}.json")),
        serde_json::to_string(&intent).unwrap(),
    )
    .unwrap();
    let cancel_json: Value =
        serde_json::from_str(&h.ok(Some("src"), &["transfer", "--cancel", "SRC-2", "--json"]))
            .unwrap();
    assert_eq!(cancel_json["schema_version"], 1);
    assert_eq!(cancel_json["cancelled"][0]["source_key"], "SRC-2");
    assert_eq!(cancel_json["cancelled"][0]["removed_target_copy"], false);
}

#[test]
fn after_source_delete_during_grace_window_show_and_rerun_work_immediately() {
    let h = Home::new();
    let src_dir = h.add_markdown("src", "SRC");
    let dst_dir = h.add_markdown("dst", "DST");

    h.ok(Some("src"), &["add", "Grace window task"]);
    let src1 = h.show_json("src", "SRC-1")["task"].clone();
    let uid = src1["uid"].as_str().unwrap().to_string();
    let created = src1["created"].as_str().unwrap().to_string();
    let updated = src1["updated"].as_str().unwrap().to_string();

    // Simulate a crash right at AfterSourceDelete:
    // - target copy DST-1 exists in dst
    // - transferred/SRC-1.toml exists in src
    // - open intent still says stage = "written"
    // - source .md file is deleted from disk, while index.db STILL holds SRC-1 (60s grace window).
    std::fs::write(
        dst_dir.join("DST-1-grace-window-task.md"),
        format!(
            "---\nuid: {uid}\nkey: DST-1\ntitle: Grace window task\nstate: todo\ncreated: {created}\nupdated: {updated}\n---\n"
        ),
    )
    .unwrap();
    std::fs::create_dir_all(src_dir.join("transferred")).unwrap();
    std::fs::write(
        src_dir.join("transferred").join("SRC-1.toml"),
        format!(
            "key = \"SRC-1\"\nuid = \"{uid}\"\nto_project = \"dst\"\nto_key = \"DST-1\"\ntransferred_at = \"{updated}\"\n"
        ),
    )
    .unwrap();
    std::fs::create_dir_all(h.dir.path().join("transfers")).unwrap();
    let intent = serde_json::json!({
        "version": 1,
        "uid": uid,
        "source_project": "src",
        "source_key": "SRC-1",
        "source_revision": "stale-rev",
        "target_project": "dst",
        "target_is_remote": false,
        "target_key": "DST-1",
        "target_written_revision": null,
        "stage": "written",
        "state_override": null,
        "drop_fields": false,
        "dropped_fields": [],
        "state_mapped_from": null,
        "target_task": {
            "uid": uid,
            "key": "DST-1",
            "title": "Grace window task",
            "state": "todo",
            "created": created,
            "updated": updated,
            "due": null,
            "priority": "normal",
            "tags": [],
            "depends_on": [],
            "fields": {},
            "body": ""
        },
        "created_at": updated
    });
    std::fs::write(
        h.dir.path().join("transfers").join(format!("{uid}.json")),
        serde_json::to_string(&intent).unwrap(),
    )
    .unwrap();
    for entry in std::fs::read_dir(&src_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "md") {
            std::fs::remove_file(p).unwrap();
        }
    }

    // Immediately (0s elapsed, well inside 60s deletion grace window):
    // 1. `show SRC-1` resolves through the forwarding record instead of failing with NoSuchKey.
    let shown = h.ok(Some("src"), &["show", "SRC-1"]);
    assert!(shown.contains("SRC-1 is now dst/DST-1"), "{shown}");

    // 2. Re-running `transfer SRC-1 --to dst` finishes cleanly instead of failing with NoSuchKey.
    let resumed = h.ok(Some("src"), &["transfer", "SRC-1", "--to", "dst"]);
    assert!(resumed.contains("SRC-1 -> dst/DST-1"), "{resumed}");
    assert!(
        !h.dir
            .path()
            .join("transfers")
            .join(format!("{uid}.json"))
            .exists()
    );
    assert_eq!(h.show_json("dst", "DST-1")["task"]["uid"], uid);
}

#[cfg(unix)]
#[test]
fn unreadable_forwarding_record_does_not_block_project_reserves_key_and_show_reports_damage() {
    use std::os::unix::fs::PermissionsExt;

    let h = Home::new();
    let dir_a = h.add_markdown("a", "A");
    h.add_markdown("b", "B");

    h.ok(Some("a"), &["add", "Will move"]);
    h.ok(Some("a"), &["add", "Stays in A"]);
    h.ok(Some("a"), &["transfer", "A-1", "--to", "b"]);

    let rec_path = dir_a.join("transferred").join("A-1.toml");
    assert!(rec_path.exists());
    std::fs::set_permissions(&rec_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    // `ls`, `doctor`, and `add` must all still work (never abort the project),
    // and A-1's key number stays reserved even after deleting index.db.
    let ls = h.ok(Some("a"), &["ls"]);
    assert!(ls.contains("A-2"), "{ls}");
    let doc = h.ok(Some("a"), &["doctor"]);
    assert!(doc.contains("A-1.toml"), "{doc}");

    // `show A-1` reports the damaged/unreadable forwarding record instead of "no task with key".
    let show_err = h.fail(Some("a"), &["show", "A-1"], "damaged or unreadable");
    assert!(show_err.contains("A-1.toml"), "{show_err}");

    h.ok(Some("a"), &["rm", "A-2"]);
    let idx = h.dir.path().join("index.db");
    if idx.exists() {
        std::fs::remove_file(&idx).unwrap();
    }
    let added = h.ok(Some("a"), &["add", "Fresh task"]);
    assert!(added.contains("A-3"), "must not reuse A-1 or A-2: {added}");

    h.ok(Some("a"), &["rm", "A-3"]);
    if idx.exists() {
        std::fs::remove_file(&idx).unwrap();
    }
    std::fs::remove_file(dir_a.join(cadet_backend_markdown::HIGH_WATER_FILE)).unwrap();
    let fallback = h.ok(Some("a"), &["add", "Fallback task"]);
    assert!(fallback.contains("A-2"), "must not reuse A-1: {fallback}");

    std::fs::set_permissions(&rec_path, std::fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn project_rm_refused_during_open_transfer_and_partial_failure_names_recovery() {
    let h = Home::new();
    let src_dir = h.add_markdown("src", "SRC");
    let dst_dir = h.add_markdown("dst", "DST");

    h.ok(Some("src"), &["add", "Open transfer task"]);
    let src1 = h.show_json("src", "SRC-1")["task"].clone();
    let uid = src1["uid"].as_str().unwrap().to_string();
    let created = src1["created"].as_str().unwrap().to_string();
    let updated = src1["updated"].as_str().unwrap().to_string();

    // Put an open Written transfer in place with target copy written in dst.
    std::fs::write(
        dst_dir.join("DST-1-open-transfer-task.md"),
        format!(
            "---\nuid: {uid}\nkey: DST-1\ntitle: Target edited\nstate: todo\ncreated: {created}\nupdated: {updated}\n---\n"
        ),
    )
    .unwrap();
    std::fs::create_dir_all(h.dir.path().join("transfers")).unwrap();
    let intent = serde_json::json!({
        "version": 1,
        "uid": uid,
        "source_project": "src",
        "source_key": "SRC-1",
        "source_revision": "different-source-rev",
        "target_project": "dst",
        "target_is_remote": false,
        "target_key": "DST-1",
        "target_written_revision": "different-target-rev",
        "stage": "written",
        "state_override": null,
        "drop_fields": false,
        "dropped_fields": [],
        "state_mapped_from": null,
        "target_task": {
            "uid": uid,
            "key": "DST-1",
            "title": "Open transfer task",
            "state": "todo",
            "created": created,
            "updated": updated,
            "due": null,
            "priority": "normal",
            "tags": [],
            "depends_on": [],
            "fields": {},
            "body": ""
        },
        "created_at": updated
    });
    std::fs::write(
        h.dir.path().join("transfers").join(format!("{uid}.json")),
        serde_json::to_string(&intent).unwrap(),
    )
    .unwrap();

    // 1. `project rm` refused for both target and source while transfer is open.
    h.fail(
        None,
        &["project", "rm", "dst"],
        "cadet --project src transfer SRC-1 --to dst",
    );
    h.fail(
        None,
        &["project", "rm", "src"],
        "cadet --project src transfer SRC-1 --to dst",
    );

    // 2. Partial failure when both source and target diverged names both finish and cancel commands.
    let fail_err = h.fail(
        Some("src"),
        &["transfer", "SRC-1", "--to", "dst"],
        "cadet --project src transfer SRC-1 --to dst",
    );
    assert!(
        fail_err.contains("cadet --project src transfer --cancel SRC-1"),
        "{fail_err}"
    );

    // 3. Remove open intent -> `project rm dst` succeeds.
    std::fs::remove_file(h.dir.path().join("transfers").join(format!("{uid}.json"))).unwrap();
    h.ok(None, &["project", "rm", "dst"]);
    let _ = src_dir;
}

#[test]
fn cli_overlapping_folders_and_symlinks_refused_before_writing() {
    let h = Home::new();
    let parent_dir = h.add_markdown("parent", "PAR");
    let sub_dir = parent_dir.join("child");
    std::fs::create_dir_all(&sub_dir).unwrap();
    h.ok(
        None,
        &[
            "project",
            "add",
            "child",
            "--backend",
            "markdown",
            "--path",
            sub_dir.to_str().unwrap(),
            "--prefix",
            "CHD",
        ],
    );
    h.ok(Some("parent"), &["add", "Parent task"]);
    h.ok(Some("child"), &["add", "Child task"]);

    h.fail(
        Some("parent"),
        &["transfer", "PAR-1", "--to", "child"],
        "overlap",
    );
    h.fail(
        Some("child"),
        &["transfer", "CHD-1", "--to", "parent"],
        "overlap",
    );

    #[cfg(unix)]
    {
        let link_path = h.dir.path().join("symlink-to-child");
        std::os::unix::fs::symlink(&sub_dir, &link_path).unwrap();
        h.ok(
            None,
            &[
                "project",
                "add",
                "linked",
                "--backend",
                "markdown",
                "--path",
                link_path.to_str().unwrap(),
                "--prefix",
                "LNK",
                "--force",
            ],
        );
        h.fail(
            Some("parent"),
            &["transfer", "PAR-1", "--to", "linked"],
            "overlap",
        );
    }

    assert!(
        !h.dir.path().join("transfers").exists(),
        "overlapping refusal must happen before writing any intent"
    );
}

#[test]
fn cli_empty_title_fails_dry_run_and_moves_nothing_in_batch() {
    let h = Home::new();
    let src_dir = h.add_markdown("src", "SRC");
    let dst_dir = h.add_markdown("dst", "DST");
    h.ok(Some("src"), &["add", "Valid first"]);
    h.ok(Some("src"), &["add", "Will become empty"]);

    let bad_file = src_dir.join("will-become-empty.md");
    let raw = std::fs::read_to_string(&bad_file).unwrap();
    let edited = raw.replace("title: \"Will become empty\"", "title: \"\"");
    assert_ne!(edited, raw, "test edit must change title line: {raw}");
    std::fs::write(&bad_file, edited).unwrap();

    let dry_out = h.run(
        Some("src"),
        &["transfer", "SRC-1", "SRC-2", "--to", "dst", "--dry-run"],
    );
    assert!(!dry_out.status.success());
    let dry_stdout = String::from_utf8(dry_out.stdout).unwrap();
    assert!(dry_stdout.contains("invalid:"), "{dry_stdout}");

    let dry_json = h.run(
        Some("src"),
        &[
            "transfer",
            "SRC-1",
            "SRC-2",
            "--to",
            "dst",
            "--dry-run",
            "--json",
        ],
    );
    assert!(!dry_json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&dry_json.stdout).unwrap();
    assert_eq!(parsed["ready"], false);
    assert!(parsed["tasks"][1]["validation_error"].is_string());

    // Actual move also refuses before moving SRC-1 or leaving any open intent.
    h.fail(
        Some("src"),
        &["transfer", "SRC-1", "SRC-2", "--to", "dst"],
        "do not fit",
    );
    assert!(src_dir.join("valid-first.md").exists());
    let dst_ls: serde_json::Value =
        serde_json::from_str(&h.ok(Some("dst"), &["ls", "--json"])).unwrap();
    assert_eq!(dst_ls["tasks"].as_array().unwrap().len(), 0);
    assert!(!h.dir.path().join("transfers").exists());
    let _ = dst_dir;
}

#[test]
fn cli_markdown_extras_leave_copy_quoted_state_and_roundtrip_already_moved() {
    let h = Home::new();
    let a_dir = h.add_markdown("a", "AAA");
    let b_dir = h.add_markdown("b", "BBB");
    h.add_local_db("db", "DDB");

    // 1. Markdown -> Markdown preserves comments, unmanaged keys, nested maps, priority: urgent.
    h.ok(Some("a"), &["add", "Preserved note"]);
    let a_file = a_dir.join("preserved-note.md");
    let raw = std::fs::read_to_string(&a_file).unwrap();
    let rich = raw
        .replace(
            "title: \"Preserved note\"",
            "# top comment\ntitle: \"Preserved note\"\nmy_extra: hello\nnested:\n  x: 1",
        )
        .replace("priority: normal", "priority: urgent");
    assert_ne!(rich, raw, "test edit must inject rich frontmatter: {raw}");
    std::fs::write(&a_file, rich).unwrap();
    h.ok(Some("a"), &["transfer", "AAA-1", "--to", "b"]);
    let b_file = b_dir.join("preserved-note.md");
    let moved_raw = std::fs::read_to_string(&b_file).unwrap();
    assert!(moved_raw.contains("# top comment"), "{moved_raw}");
    assert!(moved_raw.contains("priority: urgent"), "{moved_raw}");
    assert!(moved_raw.contains("my_extra: hello"), "{moved_raw}");
    assert!(moved_raw.contains("nested:\n  x: 1"), "{moved_raw}");

    // 2. Markdown -> local-db refuses naming unmanaged items without --drop-fields, succeeds with it.
    let db_refuse = h.run(Some("b"), &["transfer", "BBB-1", "--to", "db"]);
    assert!(!db_refuse.status.success());
    let db_stdout = String::from_utf8(db_refuse.stdout).unwrap();
    assert!(db_stdout.contains("my_extra"), "{db_stdout}");
    assert!(db_stdout.contains("nested"), "{db_stdout}");
    assert!(db_stdout.contains("priority"), "{db_stdout}");
    assert!(db_stdout.contains("frontmatter comments"), "{db_stdout}");

    // 3. Roundtrip A-1 -> B-1 -> A-2, then `transfer AAA-1 --to b` MUST name a/AAA-2 (not already moved to b)!
    h.ok(Some("b"), &["transfer", "BBB-1", "--to", "a"]);
    let roundtrip_err = h.fail(Some("a"), &["transfer", "AAA-1", "--to", "b"], "a/AAA-2");
    assert!(!roundtrip_err.contains("already moved"), "{roundtrip_err}");

    // Move AAA-2 to db with --drop-fields succeeds and lists dropped items in JSON.
    let db_ok = h.ok(
        Some("a"),
        &["transfer", "AAA-2", "--to", "db", "--drop-fields", "--json"],
    );
    let db_json: serde_json::Value = serde_json::from_str(&db_ok).unwrap();
    let dropped = db_json["moved"][0]["dropped_fields"].as_array().unwrap();
    assert!(dropped.len() >= 4, "{db_json}");

    // 4. Target folder deleted during open transfer: finish, cancel, project rm name --cancel --leave-copy,
    //    and --cancel --leave-copy closes intent keeping source (also check quoted state with spaces).
    let gone_dir = h.add_markdown("gone", "GON");
    h.ok(Some("a"), &["add", "Stuck task"]);
    let stuck_show = h.ok(Some("a"), &["show", "AAA-3", "--json"]);
    let stuck_json: serde_json::Value = serde_json::from_str(&stuck_show).unwrap();
    let uid = stuck_json["task"]["uid"].as_str().unwrap();
    let created = stuck_json["task"]["created"].as_str().unwrap();
    let updated = stuck_json["task"]["updated"].as_str().unwrap();
    std::fs::create_dir_all(h.dir.path().join("transfers")).unwrap();
    let intent = serde_json::json!({
        "version": 1,
        "uid": uid,
        "source_project": "a",
        "source_key": "AAA-3",
        "source_revision": "rev",
        "target_project": "gone",
        "target_is_remote": false,
        "target_key": "GON-1",
        "target_written_revision": "trev",
        "stage": "written",
        "state_override": "in progress",
        "drop_fields": false,
        "dropped_fields": [],
        "state_mapped_from": "todo",
        "target_task": {
            "uid": uid,
            "key": "GON-1",
            "title": "Stuck task",
            "state": "in progress",
            "created": created,
            "updated": updated,
            "due": null,
            "priority": "normal",
            "tags": [],
            "depends_on": [],
            "fields": {},
            "body": ""
        },
        "created_at": updated
    });
    std::fs::write(
        h.dir.path().join("transfers").join(format!("{uid}.json")),
        serde_json::to_string(&intent).unwrap(),
    )
    .unwrap();

    // Quoted state in blocked edit error message!
    h.fail(
        Some("a"),
        &["mv", "AAA-3", "doing"],
        "--state 'in progress'",
    );

    // Delete target folder completely.
    std::fs::remove_dir_all(&gone_dir).unwrap();
    h.fail(
        Some("a"),
        &["transfer", "AAA-3", "--to", "gone"],
        "--cancel --leave-copy",
    );
    h.fail(
        Some("a"),
        &["transfer", "--cancel", "AAA-3"],
        "--cancel --leave-copy",
    );
    h.fail(None, &["project", "rm", "gone"], "--cancel --leave-copy");

    // Escape hatch succeeds!
    let cancel_out = h.ok(
        Some("a"),
        &["transfer", "--cancel", "--leave-copy", "AAA-3", "--json"],
    );
    let cancel_json: serde_json::Value = serde_json::from_str(&cancel_out).unwrap();
    assert_eq!(cancel_json["cancelled"][0]["left_target_copy"], true);
    assert_eq!(cancel_json["cancelled"][0]["removed_target_copy"], false);
    h.ok(Some("a"), &["mv", "AAA-3", "doing"]);
    h.ok(None, &["project", "rm", "gone"]);

    // 5. Unreadable intent in transfers/ does not block ls/add/edits on other tasks, blocks that UID, reported by doctor.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        h.ok(Some("a"), &["add", "Other task"]);
        let bad_path = h.dir.path().join("transfers").join(format!("{uid}.json"));
        std::fs::write(&bad_path, "{}").unwrap();
        std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o000)).unwrap();

        h.ok(Some("a"), &["ls"]);
        h.ok(Some("b"), &["ls"]);
        h.ok(Some("a"), &["add", "Can still add"]);
        h.ok(Some("a"), &["mv", "AAA-4", "doing"]);
        h.fail(Some("a"), &["mv", "AAA-3", "done"], "transfer intent");
        let doc = h.ok(Some("a"), &["doctor"]);
        assert!(doc.contains("malformed transfer intent"), "{doc}");
        assert!(doc.contains(uid), "{doc}");

        std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn markdown_to_local_db_frontmatter_shape_table_and_duplicate_builtin_keys() {
    let h = Home::new();
    let extra_fields = "\n[[fields]]\nname = \"notes\"\ntype = \"str\"\n\n[[fields]]\nname = \"links\"\ntype = \"list<string>\"\n";
    let md_dir = h.add_markdown("src", "SRC");
    let dst_md_dir = h.add_markdown("dst-md", "DMD");
    let db_path = h.add_local_db("db", "DB");

    // Add `notes` and `links` to all three project configs.
    for cfg_path in [
        md_dir.join("project.toml"),
        dst_md_dir.join("project.toml"),
        db_path.with_extension("toml"),
    ] {
        let cur = std::fs::read_to_string(&cfg_path).unwrap();
        std::fs::write(&cfg_path, format!("{cur}{extra_fields}")).unwrap();
    }
    // Add an extra state `review` only in `src` so we can test duplicate `state:` with `--state`.
    let src_cfg_path = md_dir.join("project.toml");
    let src_cfg = std::fs::read_to_string(&src_cfg_path).unwrap();
    std::fs::write(
        &src_cfg_path,
        src_cfg.replace(
            "states = [\"todo\", \"doing\", \"done\"]",
            "states = [\"todo\", \"doing\", \"review\", \"done\"]",
        ),
    )
    .unwrap();

    // Table of lossy Markdown shapes -> local-db: EVERY one must be refused, name the key,
    // and leave the source file untouched.
    struct BadCase {
        label: &'static str,
        key_name: &'static str,
        droppable: bool,
        patch: fn(&str) -> String,
    }
    let bad_cases = [
        BadCase {
            label: "block_literal_notes",
            key_name: "notes",
            droppable: true,
            patch: |s| {
                s.replace(
                    "priority: normal\n",
                    "priority: normal\nnotes: |\n  line one\n  line two\n",
                )
            },
        },
        BadCase {
            label: "multiline_quoted_notes",
            key_name: "notes",
            droppable: true,
            patch: |s| {
                s.replace(
                    "priority: normal\n",
                    "priority: normal\nnotes: \"first\n  second\"\n",
                )
            },
        },
        BadCase {
            label: "multiline_plain_notes",
            key_name: "notes",
            droppable: true,
            patch: |s| {
                s.replace(
                    "priority: normal\n",
                    "priority: normal\nnotes: first\n  second\n",
                )
            },
        },
        BadCase {
            label: "links_map_items",
            key_name: "links",
            droppable: true,
            patch: |s| {
                s.replace(
                    "priority: normal\n",
                    "priority: normal\nlinks:\n  - name: doc\n    url: https://example.com\n",
                )
            },
        },
        BadCase {
            label: "links_multiline_item",
            key_name: "links",
            droppable: true,
            patch: |s| {
                s.replace(
                    "priority: normal\n",
                    "priority: normal\nlinks:\n  - first line\n    second line\n",
                )
            },
        },
        BadCase {
            label: "duplicate_notes",
            key_name: "notes",
            droppable: true,
            patch: |s| {
                s.replace(
                    "priority: normal\n",
                    "priority: normal\nnotes: one\nnotes: two\n",
                )
            },
        },
        BadCase {
            label: "folded_title",
            key_name: "title",
            droppable: false,
            patch: |s| {
                s.replace(
                    "title: \"Bad folded_title\"\n",
                    "title: >\n  wrapped\n  title\n",
                )
            },
        },
        BadCase {
            label: "multiline_quoted_title",
            key_name: "title",
            droppable: false,
            patch: |s| {
                s.replace(
                    "title: \"Bad multiline_quoted_title\"\n",
                    "title: \"long title\n  goes on\"\n",
                )
            },
        },
        BadCase {
            label: "multiline_inline_tags",
            key_name: "tags",
            droppable: false,
            patch: |s| s.replace("priority: normal\n", "priority: normal\ntags: [a,\n  b]\n"),
        },
        BadCase {
            label: "date_only_created",
            key_name: "created",
            droppable: false,
            patch: |s| {
                s.lines()
                    .map(|l| {
                        if l.starts_with("created: ") {
                            "created: 2025-03-01"
                        } else {
                            l
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n"
            },
        },
        BadCase {
            label: "malformed_depends_on",
            key_name: "depends_on",
            droppable: false,
            patch: |s| {
                s.replace(
                    "priority: normal\n",
                    "priority: normal\ndepends_on: nonsense\n",
                )
            },
        },
    ];

    for (idx, case) in bad_cases.iter().enumerate() {
        let title = format!("Bad {}", case.label);
        h.ok(Some("src"), &["add", &title]);
        let key = format!("SRC-{}", idx + 1);
        let slug = title.to_lowercase().replace([' ', '_'], "-");
        let file = md_dir.join(format!("{slug}.md"));
        let before = std::fs::read_to_string(&file).unwrap();
        let patched = (case.patch)(&before);
        assert_ne!(patched, before, "patch failed for {}", case.label);
        std::fs::write(&file, &patched).unwrap();

        // Without --drop-fields: MUST fail, name the key, leave source untouched!
        let out = h.run(Some("src"), &["transfer", &key, "--to", "db"]);
        assert!(
            !out.status.success(),
            "case {} unexpectedly succeeded",
            case.label
        );
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains(case.key_name),
            "case {} must name `{}`: {combined}",
            case.label,
            case.key_name
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            patched,
            "case {} must leave source untouched",
            case.label
        );

        if !case.droppable {
            // Non-droppable built-in keys MUST refuse even with --drop-fields!
            let out_drop = h.run(
                Some("src"),
                &["transfer", &key, "--to", "db", "--drop-fields"],
            );
            assert!(
                !out_drop.status.success(),
                "non-droppable case {} succeeded with --drop-fields!",
                case.label
            );
            let combined_drop = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out_drop.stdout),
                String::from_utf8_lossy(&out_drop.stderr)
            );
            assert!(
                combined_drop.contains(case.key_name),
                "non-droppable case {} must name `{}`: {combined_drop}",
                case.label,
                case.key_name
            );
            if case.key_name == "created" {
                assert!(combined_drop.contains("date with time"), "{combined_drop}");
            } else {
                assert!(combined_drop.contains("one line"), "{combined_drop}");
            }
            assert!(
                file.exists(),
                "source must remain after refused --drop-fields"
            );
        } else if case.label == "block_literal_notes" {
            // Markdown -> Markdown keeps multi-line notes verbatim, and --drop-fields to db drops it cleanly (not storing "|").
            let dry_md = h.ok(
                Some("src"),
                &["transfer", &key, "--to", "dst-md", "--dry-run"],
            );
            assert!(dry_md.contains(&key), "{dry_md}");

            let drop_ok = h.ok(
                Some("src"),
                &["transfer", &key, "--to", "db", "--drop-fields", "--json"],
            );
            let parsed: serde_json::Value = serde_json::from_str(&drop_ok).unwrap();
            let to_key = parsed["moved"][0]["to_key"].as_str().unwrap();
            let shown: serde_json::Value =
                serde_json::from_str(&h.ok(Some("db"), &["show", to_key, "--json"])).unwrap();
            assert!(
                shown["task"]["fields"].get("notes").is_none(),
                "dropped notes must not be stored as `|`: {shown}"
            );
        }
    }

    // Good shapes next to them: every one arrives complete in local-db without --drop-fields!
    h.ok(Some("src"), &["add", "Prereq good"]);
    let prereq_key = format!("SRC-{}", bad_cases.len() + 1);
    let prereq_json: serde_json::Value =
        serde_json::from_str(&h.ok(Some("src"), &["show", &prereq_key, "--json"])).unwrap();
    let prereq_uid = prereq_json["task"]["uid"].as_str().unwrap().to_string();

    h.ok(Some("src"), &["add", "Good inline"]);
    let good_inline_key = format!("SRC-{}", bad_cases.len() + 2);
    let good_inline_file = md_dir.join("good-inline.md");
    let raw_inline = std::fs::read_to_string(&good_inline_file).unwrap();
    std::fs::write(
        &good_inline_file,
        raw_inline.replace(
            "priority: normal\n",
            &format!(
                "priority: normal\nnotes: \"one line: ok\"\ntags: [alpha, beta]\nlinks: [\"https://example.com\", \"https://rust-lang.org\"]\ndepends_on: [\"{prereq_uid}\"]\n"
            ),
        ),
    )
    .unwrap();

    h.ok(Some("src"), &["add", "Good block"]);
    let good_block_key = format!("SRC-{}", bad_cases.len() + 3);
    let good_block_file = md_dir.join("good-block.md");
    let raw_block = std::fs::read_to_string(&good_block_file).unwrap();
    std::fs::write(
        &good_block_file,
        raw_block.replace(
            "priority: normal\n",
            &format!(
                "priority: normal\nnotes: plain one line\ntags:\n  - gamma\n  - delta\nlinks:\n  - https://example.com/a\n  - \"https://example.com/b c\"\ndepends_on:\n  - {prereq_uid}\n"
            ),
        ),
    )
    .unwrap();

    let moved_good: serde_json::Value = serde_json::from_str(&h.ok(
        Some("src"),
        &[
            "transfer",
            &prereq_key,
            &good_inline_key,
            &good_block_key,
            "--to",
            "db",
            "--json",
        ],
    ))
    .unwrap();
    let moved_arr = moved_good["moved"].as_array().unwrap();
    assert_eq!(moved_arr.len(), 3);

    let inline_to = moved_arr
        .iter()
        .find(|m| m["from_key"] == good_inline_key)
        .unwrap()["to_key"]
        .as_str()
        .unwrap();
    let shown_inline: serde_json::Value =
        serde_json::from_str(&h.ok(Some("db"), &["show", inline_to, "--json"])).unwrap();
    assert_eq!(shown_inline["task"]["fields"]["notes"], "one line: ok");
    assert_eq!(
        shown_inline["task"]["tags"],
        serde_json::json!(["alpha", "beta"])
    );
    assert_eq!(
        shown_inline["task"]["fields"]["links"],
        serde_json::json!(["https://example.com", "https://rust-lang.org"])
    );
    assert_eq!(shown_inline["task"]["depends_on"][0]["uid"], prereq_uid);

    let block_to = moved_arr
        .iter()
        .find(|m| m["from_key"] == good_block_key)
        .unwrap()["to_key"]
        .as_str()
        .unwrap();
    let shown_block: serde_json::Value =
        serde_json::from_str(&h.ok(Some("db"), &["show", block_to, "--json"])).unwrap();
    assert_eq!(shown_block["task"]["fields"]["notes"], "plain one line");
    assert_eq!(
        shown_block["task"]["tags"],
        serde_json::json!(["gamma", "delta"])
    );
    assert_eq!(
        shown_block["task"]["fields"]["links"],
        serde_json::json!(["https://example.com/a", "https://example.com/b c"])
    );
    assert_eq!(shown_block["task"]["depends_on"][0]["uid"], prereq_uid);

    // Item 2: Duplicate built-in keys (`key:` and `state:` with `--state`) refused in BOTH directions
    // (md -> md and md -> local-db) before writing any intent or target copy!
    h.ok(Some("src"), &["add", "Dup key task"]);
    let dup_key_id = format!("SRC-{}", bad_cases.len() + 4);
    let dup_key_file = md_dir.join("dup-key-task.md");
    let rk = std::fs::read_to_string(&dup_key_file).unwrap();
    std::fs::write(
        &dup_key_file,
        rk.replace(
            &format!("key: {dup_key_id}\n"),
            &format!("key: {dup_key_id}\nkey: {dup_key_id}\n"),
        ),
    )
    .unwrap();
    for target in ["dst-md", "db"] {
        let out = h.run(Some("src"), &["transfer", &dup_key_id, "--to", target]);
        assert!(!out.status.success(), "duplicate key must fail to {target}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("frontmatter `key`"), "{stdout}");
    }

    h.ok(Some("src"), &["add", "Dup state task"]);
    let dup_state_id = format!("SRC-{}", bad_cases.len() + 5);
    let dup_state_file = md_dir.join("dup-state-task.md");
    let rs = std::fs::read_to_string(&dup_state_file).unwrap();
    std::fs::write(
        &dup_state_file,
        rs.replace("state: todo\n", "state: review\nstate: review\n"),
    )
    .unwrap();
    for target in ["dst-md", "db"] {
        let out = h.run(
            Some("src"),
            &["transfer", &dup_state_id, "--to", target, "--state", "todo"],
        );
        assert!(
            !out.status.success(),
            "duplicate state must fail to {target}"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("frontmatter `state`"), "{stdout}");
    }
    assert!(
        !h.dir.path().join("transfers").exists()
            || std::fs::read_dir(h.dir.path().join("transfers"))
                .unwrap()
                .next()
                .is_none(),
        "no open transfer intent may remain after duplicate built-in key refusal"
    );
}

#[test]
#[ignore = "requires CADET_COMPAT_BIN pointing to an older cadet binary"]
fn older_cadet_continues_working_in_source_markdown_and_local_db_projects() {
    let bin_env = std::env::var("CADET_COMPAT_BIN")
        .expect("set CADET_COMPAT_BIN to the older cadet binary path to run this test");
    let old_bin = Path::new(&bin_env);
    assert!(
        old_bin.exists(),
        "CADET_COMPAT_BIN does not exist: {}",
        old_bin.display()
    );

    let h = Home::new();
    let md_dir = h.add_markdown("src-md", "SMD");
    let db_path = h.add_local_db("src-db", "SDB");
    h.add_markdown("dst", "DST");

    h.ok(Some("src-md"), &["add", "MD move me"]);
    h.ok(Some("src-md"), &["add", "MD stay here"]);
    h.ok(Some("src-db"), &["add", "DB move me"]);
    h.ok(Some("src-db"), &["add", "DB stay here"]);

    h.ok(Some("src-md"), &["transfer", "SMD-1", "--to", "dst"]);
    h.ok(Some("src-db"), &["transfer", "SDB-1", "--to", "dst"]);
    assert!(md_dir.join("transferred").join("SMD-1.toml").exists());
    assert!(db_path.exists());

    // Run older Cadet against both source projects in a fresh disposable CADET_HOME
    // pointing at the exact same markdown folder and local-db file (so index schemas don't clash).
    let old_home = Home::new();
    let run_old_ok = |proj: Option<&str>, args: &[&str]| -> String {
        let out = old_home.run_bin(old_bin, proj, args);
        assert!(
            out.status.success(),
            "older cadet {args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    run_old_ok(
        None,
        &[
            "project",
            "add",
            "src-md",
            "--backend",
            "markdown",
            "--path",
            md_dir.to_str().unwrap(),
            "--prefix",
            "SMD",
            "--force",
        ],
    );
    run_old_ok(
        None,
        &[
            "project",
            "add",
            "src-db",
            "--backend",
            "local-db",
            "--path",
            db_path.to_str().unwrap(),
            "--prefix",
            "SDB",
            "--force",
        ],
    );

    let md_ls = run_old_ok(Some("src-md"), &["ls"]);
    assert!(md_ls.contains("SMD-2"), "{md_ls}");
    assert!(!md_ls.contains("SMD-1"), "{md_ls}");
    let md_add = run_old_ok(Some("src-md"), &["add", "Added by older cadet"]);
    assert!(md_add.contains("SMD-3"), "{md_add}");
    run_old_ok(Some("src-md"), &["mv", "SMD-2", "doing"]);
    run_old_ok(Some("src-md"), &["doctor"]);

    let db_ls = run_old_ok(Some("src-db"), &["ls"]);
    assert!(db_ls.contains("SDB-2"), "{db_ls}");
    assert!(!db_ls.contains("SDB-1"), "{db_ls}");
    let db_add = run_old_ok(Some("src-db"), &["add", "Added by older cadet in db"]);
    assert!(db_add.contains("SDB-3"), "{db_add}");
    run_old_ok(Some("src-db"), &["mv", "SDB-2", "doing"]);
    run_old_ok(Some("src-db"), &["doctor"]);
}

#[test]
fn cli_resume_refuses_mismatched_state_and_adopts_drop_fields() {
    let h = Home::new();
    let src_dir = h.add_markdown("src", "SRC");
    let dst_dir = h.add_markdown("dst", "DST");
    std::fs::write(
        src_dir.join("project.toml"),
        "[project]\nid = \"src\"\nname = \"src\"\nprefix = \"SRC\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\
         [[fields]]\nname = \"estimate\"\ntype = \"int\"\n",
    )
    .unwrap();
    h.ok(Some("src"), &["add", "Open task"]);
    let show_json: serde_json::Value =
        serde_json::from_str(&h.ok(Some("src"), &["show", "SRC-1", "--json"])).unwrap();
    let uid = show_json["task"]["uid"].as_str().unwrap().to_string();

    // Create a valid open intent at Written (matching a stopped transfer started without `--state` or `--drop-fields`).
    let src_file = src_dir.join("open-task.md");
    let raw = std::fs::read_to_string(&src_file).unwrap();
    let dst_raw = raw.replace("key: SRC-1", "key: DST-1");
    std::fs::write(dst_dir.join("open-task.md"), &dst_raw).unwrap();
    let dst_show: serde_json::Value =
        serde_json::from_str(&h.ok(Some("dst"), &["show", "DST-1", "--json"])).unwrap();
    let target_task = cadet_core::Task {
        uid: cadet_core::TaskUid::parse(&uid).unwrap(),
        key: cadet_core::TaskKey::new("DST", 1),
        title: "Open task".into(),
        state: "todo".into(),
        created: dst_show["task"]["created"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        updated: dst_show["task"]["updated"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        due: None,
        priority: cadet_core::Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: std::collections::BTreeMap::new(),
        body: String::new(),
    };
    let src_rev = cadet_core::revision(&target_task);
    let intent = cadet_app::OpenTransfer {
        version: 1,
        uid: uid.clone(),
        source_project: "src".into(),
        source_key: "SRC-1".into(),
        source_revision: src_rev.as_str().into(),
        target_project: "dst".into(),
        target_is_remote: false,
        reserved_key: Some("DST-1".into()),
        target_key: Some("DST-1".into()),
        target_written_revision: Some(src_rev.as_str().into()),
        target_written_text_hash: None,
        target_committed: true,
        with_sub_tasks: false,
        source_path: Some(src_file.display().to_string()),
        source_text_hash: None,
        source_text: None,
        dropped_frontmatter_keys: Vec::new(),
        stage: cadet_app::TransferStage::Written,
        state_override: None,
        priority_override: None,
        drop_fields: false,
        dropped_fields: Vec::new(),
        state_mapped_from: None,
        priority_mapped_from: None,
        batch_uids: Vec::new(),
        target_task: Some(cadet_app::SerializedTask::from_task(&target_task)),
        created_at: "2026-01-01T00:00:00Z".into(),
    };
    let transfers_dir = h.dir.path().join("transfers");
    std::fs::create_dir_all(&transfers_dir).unwrap();
    std::fs::write(
        transfers_dir.join(format!("{uid}.json")),
        serde_json::to_string_pretty(&intent).unwrap(),
    )
    .unwrap();

    // 1) Resuming with `--state doing` refuses exit 1 naming both exact commands!
    let err = h.fail(
        Some("src"),
        &["transfer", "SRC-1", "--to", "dst", "--state", "doing"],
        "cadet --project src transfer SRC-1 --to dst",
    );
    assert!(
        err.contains("cadet --project src transfer --cancel SRC-1"),
        "{err}"
    );

    // 2) Add `estimate: 5` by hand to source while open: without `--drop-fields` refused; WITH `--drop-fields` succeeds!
    let with_est = raw.replace("state: todo", "state: todo\nestimate: 5");
    assert_ne!(with_est, raw);
    std::fs::write(&src_file, with_est).unwrap();

    let no_drop = h.run(Some("src"), &["transfer", "SRC-1", "--to", "dst"]);
    assert!(!no_drop.status.success());
    let no_drop_out = String::from_utf8(no_drop.stdout).unwrap();
    assert!(no_drop_out.contains("--drop-fields"), "{no_drop_out}");

    let dropped_json: serde_json::Value = serde_json::from_str(&h.ok(
        Some("src"),
        &[
            "transfer",
            "SRC-1",
            "--to",
            "dst",
            "--drop-fields",
            "--json",
        ],
    ))
    .unwrap();
    assert_eq!(dropped_json["moved"].as_array().unwrap().len(), 1);
    assert_eq!(dropped_json["moved"][0]["dropped_fields"][0], "estimate");
}
