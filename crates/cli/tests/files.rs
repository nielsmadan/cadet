#![cfg(unix)]

mod shared;

use shared::last_change;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};

const REFUSAL: &str = "DEMO-1 is in more than one file: `original.md` and its copy `0-copy.md` — \
    nothing was changed. Try again in about a minute, when Cadet has given the copy a key of its \
    own, or remove one of them";

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let m = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        let tasks = m.path("tasks").display().to_string();
        m.ok(&[
            "project", "add", "demo", "--path", &tasks, "--prefix", "DEMO",
        ]);
        let config = m.path("tasks/project.toml");
        let owner = "\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n";
        let with_owner = std::fs::read_to_string(&config).unwrap() + owner;
        std::fs::write(&config, with_owner).unwrap();
        m.ok(&["add", "Original"]);
        m.ok(&["ls"]);
        m
    }

    // The copy sorts first, and its title tells the two apart.
    fn with_a_copy() -> Self {
        let m = Self::new();
        let copy = m.read("original.md").replace("Original", "Copy");
        std::fs::write(m.path("tasks/0-copy.md"), copy).unwrap();
        m
    }

    fn with_a_second_claim_on_the_key() -> Self {
        let m = Self::new();
        let original = m.read("original.md");
        let uid = original.lines().find(|l| l.starts_with("uid: ")).unwrap();
        let second = original
            .replace(uid, "uid: 01ARZ3NDEKTSV4RRFFQ69G5FAV")
            .replace("Original", "Second")
            .replace("created: 2", "created: 3");
        std::fs::write(m.path("tasks/second.md"), second).unwrap();
        m
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path("tasks").join(name)).unwrap()
    }

    fn cadet(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin("cadet"));
        cmd.env("CADET_HOME", self.path("home"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CADET_PROJECT")
            .args(args);
        cmd
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.cadet(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        serde_json::from_str(&self.ok(args)).unwrap()
    }

    fn uid(&self) -> String {
        let task = self.json(&["show", "DEMO-1", "--json"]);
        task["task"]["uid"].as_str().unwrap().to_owned()
    }

    fn list(&self) -> Vec<String> {
        let tasks = self.json(&["ls", "--all", "--json"]);
        let tasks = tasks["tasks"].as_array().unwrap().iter();
        let line = |t: &serde_json::Value| {
            format!(
                "{} {}",
                t["key"].as_str().unwrap(),
                t["title"].as_str().unwrap()
            )
        };
        tasks.map(line).collect()
    }

    fn a_minute_passes(&self) {
        let index = rusqlite::Connection::open(self.path("home/index.db")).unwrap();
        for table in ["pending", "pending_renumbers"] {
            let earlier = format!("UPDATE {table} SET since_ms = since_ms - 61000");
            index.execute(&earlier, []).unwrap();
        }
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_task_that_was_copied_is_changed_by_no_command_until_the_copy_has_its_own_key() {
    let m = Machine::with_a_copy();
    let uid = m.uid();
    m.ok(&["add", "Other"]);
    let before = [m.read("original.md"), m.read("0-copy.md")];
    let claim = [
        "claim", "DEMO-1", "--uid", &uid, "--owner", "me", "--from", "todo", "--to", "doing",
    ];
    let commands: [&[&str]; 9] = [
        &["set", "DEMO-1", "title=New"],
        &["done", "DEMO-1"],
        &["done", "DEMO-2", "DEMO-1"],
        &["mv", "DEMO-1", "doing"],
        &["rm", "DEMO-1"],
        &["edit", "DEMO-1"],
        &["depends", "add", "DEMO-1", "DEMO-2"],
        &["project", "state", "rename", "todo", "later"],
        &claim,
    ];
    for args in commands {
        let out = m.cadet(args).env("EDITOR", "true").output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(stderr(&out).contains(REFUSAL), "{args:?}: {}", stderr(&out));
        assert_eq!([m.read("original.md"), m.read("0-copy.md")], before);
    }
    assert!(!m.read("project.toml").contains("later"));
    assert_eq!(m.list(), ["DEMO-1 Original", "DEMO-2 Other"]);

    m.a_minute_passes();
    m.ok(&["set", "DEMO-1", "title=New"]);
    assert_eq!(m.list(), ["DEMO-1 New", "DEMO-2 Other", "DEMO-3 Copy"]);
    assert!(m.read("original.md").contains("New"));
}

#[test]
fn show_and_ls_read_the_same_file_and_name_the_copy() {
    let m = Machine::with_a_copy();
    for args in [["show", "DEMO-1"].as_slice(), &["ls"]] {
        let out = m.cadet(args).output().unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("Original"));
        let named = "`0-copy.md` is a copy of `original.md`";
        assert!(stderr(&out).contains(named), "{}", stderr(&out));
    }
}

#[test]
fn removing_either_file_ends_the_refusal_at_once() {
    for (gone, title) in [("0-copy.md", "Original"), ("original.md", "Copy")] {
        let m = Machine::with_a_copy();
        m.ok(&["ls"]);
        std::fs::remove_file(m.path("tasks").join(gone)).unwrap();
        assert_eq!(m.list(), [format!("DEMO-1 {title}")]);
        m.ok(&["done", "DEMO-1"]);
    }
}

#[test]
fn a_copy_made_while_the_editor_is_open_does_not_lose_the_edit() {
    let m = Machine::new();
    let editor = m.path("editor.sh");
    let script = format!(
        "#!/bin/sh\ncp '{0}/original.md' '{0}/0-copy.md'\necho edited >> \"$1\"\n",
        m.path("tasks").display()
    );
    std::fs::write(&editor, script).unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = m.cadet(&["edit", "DEMO-1"]).env("EDITOR", editor).output();
    assert!(out.unwrap().status.success());
    assert!(m.read("original.md").contains("edited"));
}

#[test]
fn undo_takes_back_a_change_to_a_task_that_was_copied_since() {
    let m = Machine::new();
    m.ok(&["set", "DEMO-1", "title=Changed"]);
    std::fs::write(m.path("tasks/0-copy.md"), m.read("original.md")).unwrap();
    let op = last_change(&m.cadet(&["undo"]).output().unwrap());
    m.ok(&["undo", "--op", &op]);
    assert!(m.read("original.md").contains("Original"));
    assert!(m.read("0-copy.md").contains("Changed"));
}

#[test]
fn a_key_that_the_list_shows_is_not_given_to_another_task() {
    let m = Machine::with_a_second_claim_on_the_key();
    assert_eq!(m.list(), ["DEMO-1 Original", "DEMO-2 Second"]);
    assert_eq!(m.ok(&["add", "Third"]), "DEMO-3  Third\n");
    let expected = ["DEMO-1 Original", "DEMO-2 Second", "DEMO-3 Third"];
    assert_eq!(m.list(), expected);
    m.a_minute_passes();
    assert_eq!(m.list(), expected);
    assert!(m.read("second.md").contains("key: DEMO-2"));
    assert_eq!(m.ok(&["add", "Fourth"]), "DEMO-4  Fourth\n");
}

#[test]
fn an_adopted_note_does_not_take_a_key_that_the_list_shows() {
    let m = Machine::with_a_second_claim_on_the_key();
    assert_eq!(m.list(), ["DEMO-1 Original", "DEMO-2 Second"]);
    std::fs::write(m.path("tasks/note.md"), "---\nstate: todo\n---\n# Note\n").unwrap();
    m.ok(&["adopt"]);
    assert!(m.read("note.md").contains("key: DEMO-3"));
    assert_eq!(m.list()[1], "DEMO-2 Second");
}

#[test]
fn a_command_reports_the_key_it_was_given_while_the_file_has_the_old_one() {
    let m = Machine::with_a_second_claim_on_the_key();
    assert_eq!(m.list()[1], "DEMO-2 Second");
    let shown = m.json(&["show", "DEMO-2", "--json"]);
    assert_eq!(shown["task"]["key"], "DEMO-2");
    let set = m.ok(&["set", "DEMO-2", "title=Set"]);
    assert_eq!(set, "DEMO-2  Set\n");
    assert_eq!(m.ok(&["done", "DEMO-2"]), "DEMO-2 done\n");
    assert_eq!(m.ok(&["rm", "DEMO-2"]), "DEMO-2 removed\n");
    assert_eq!(m.list(), ["DEMO-1 Original"]);
}

#[test]
fn a_waiting_renumber_is_not_written_while_the_task_is_in_two_files() {
    for title in ["Second", "Edited copy"] {
        let m = Machine::with_a_second_claim_on_the_key();
        let expected = ["DEMO-1 Original", "DEMO-2 Second"];
        assert_eq!(m.list(), expected);
        m.a_minute_passes();
        let waiting = m.read("second.md");
        let copy = waiting.replace("Second", title);
        std::fs::write(m.path("tasks/0-copy.md"), &copy).unwrap();

        for _ in 0..2 {
            assert_eq!(m.list(), expected, "{title}");
            assert_eq!(m.read("second.md"), waiting, "{title}");
            assert_eq!(m.read("0-copy.md"), copy, "{title}");
        }
        let refused = m.cadet(&["done", "DEMO-2"]).output().unwrap();
        let text = "DEMO-2 is in more than one file: `second.md` and its copy `0-copy.md`";
        assert_eq!(refused.status.code(), Some(1));
        assert!(stderr(&refused).contains(text), "{}", stderr(&refused));

        m.a_minute_passes();
        let settled = [
            "DEMO-1 Original",
            "DEMO-2 Second",
            &format!("DEMO-3 {title}"),
        ];
        assert_eq!(m.list(), settled);
        assert_eq!(m.list(), settled);
        assert!(m.read("second.md").contains("key: DEMO-2"), "{title}");
        assert_eq!(m.ok(&["done", "DEMO-2"]), "DEMO-2 done\n");
    }
}

#[test]
fn a_waiting_renumber_goes_on_when_the_copy_is_removed() {
    let m = Machine::with_a_second_claim_on_the_key();
    m.list();
    m.a_minute_passes();
    let copy = m.path("tasks/0-copy.md");
    std::fs::write(&copy, m.read("second.md")).unwrap();
    m.list();
    std::fs::remove_file(copy).unwrap();
    assert_eq!(m.list(), ["DEMO-1 Original", "DEMO-2 Second"]);
    assert!(m.read("second.md").contains("key: DEMO-2"));
}

#[test]
fn undo_names_a_change_by_the_key_that_was_typed() {
    let changes: [(&[&str], &str); 4] = [
        (&["done", "DEMO-2"], "DEMO-2 -> done (task DEMO-2)"),
        (&["mv", "DEMO-2", "doing"], "DEMO-2 -> doing (task DEMO-2)"),
        (
            &["set", "DEMO-2", "title=New"],
            "update DEMO-2 (task DEMO-2)",
        ),
        (&["rm", "DEMO-2"], "remove DEMO-2"),
    ];
    for (args, name) in changes {
        let m = Machine::with_a_second_claim_on_the_key();
        m.list();
        m.ok(args);
        let question = m.cadet(&["undo"]).output().unwrap();
        assert!(stderr(&question).contains(name), "{}", stderr(&question));
        m.ok(&["undo", "--op", &last_change(&question)]);
        assert_eq!(m.list(), ["DEMO-1 Original", "DEMO-2 Second"], "{args:?}");
    }
}

#[test]
fn a_refused_removal_names_the_key_that_was_typed() {
    let m = Machine::with_a_second_claim_on_the_key();
    let dependent = "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5FAW\nkey: DEMO-9\ntitle: Dependent\nstate: todo\n\
        created: 2026-12-01T00:00:00Z\ndepends_on: [01ARZ3NDEKTSV4RRFFQ69G5FAV]\n---\n";
    std::fs::write(m.path("tasks/dependent.md"), dependent).unwrap();
    assert_eq!(m.list()[1], "DEMO-9 Dependent");
    assert_eq!(m.list()[2], "DEMO-10 Second");
    let out = m.cadet(&["rm", "DEMO-10"]).output().unwrap();
    let text = "cannot delete DEMO-10: DEMO-9 depends on it";
    assert!(stderr(&out).contains(text), "{}", stderr(&out));
}

#[test]
fn a_number_that_an_older_build_gave_away_is_replaced_and_the_change_is_named() {
    let m = Machine::with_a_second_claim_on_the_key();
    assert_eq!(m.list(), ["DEMO-1 Original", "DEMO-2 Second"]);
    let taken = m
        .read("original.md")
        .lines()
        .map(|line| match line.split_once(": ") {
            Some(("uid", _)) => "uid: 01ARZ3NDEKTSV4RRFFQ69G5FAW\n".to_owned(),
            Some(("key", _)) => "key: DEMO-2\n".to_owned(),
            Some(("title", _)) => "title: Taken\n".to_owned(),
            _ => format!("{line}\n"),
        })
        .collect::<String>();
    std::fs::write(m.path("tasks/taken.md"), taken).unwrap();
    let out = m.cadet(&["ls"]).output().unwrap();
    let notice = "DEMO-2 was given to another task — `second.md` is now DEMO-3";
    assert!(stderr(&out).contains(notice), "{}", stderr(&out));
    assert_eq!(
        m.list(),
        ["DEMO-1 Original", "DEMO-2 Taken", "DEMO-3 Second"]
    );
}

#[test]
fn a_link_inside_the_project_folder_does_not_make_a_second_task() {
    type Link = fn(&Machine);
    let links: [(&str, Link); 4] = [
        ("file", |m| {
            symlink(m.path("tasks/original.md"), m.path("tasks/0-link.md")).unwrap();
        }),
        ("folder", |m| {
            std::fs::create_dir(m.path("tasks/sub")).unwrap();
            std::fs::rename(m.path("tasks/original.md"), m.path("tasks/sub/original.md")).unwrap();
            symlink("sub", m.path("tasks/0-link")).unwrap();
        }),
        ("loop", |m| symlink(".", m.path("tasks/loop")).unwrap()),
        ("parent", |m| {
            std::fs::create_dir(m.path("tasks/sub")).unwrap();
            symlink("../..", m.path("tasks/sub/up")).unwrap();
        }),
    ];
    for (name, link) in links {
        let m = Machine::new();
        link(&m);
        let out = m.cadet(&["set", "DEMO-1", "title=New"]).output().unwrap();
        assert!(out.status.success(), "{name}: {}", stderr(&out));
        assert_eq!(stderr(&out), "", "{name}");
        m.a_minute_passes();
        assert_eq!(m.list(), ["DEMO-1 New"], "{name}");
        let op = last_change(&m.cadet(&["undo"]).output().unwrap());
        m.ok(&["undo", "--op", &op]);
        assert_eq!(m.list(), ["DEMO-1 Original"], "{name}");
    }
}
