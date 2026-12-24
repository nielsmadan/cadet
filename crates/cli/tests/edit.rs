#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Machine {
    dir: tempfile::TempDir,
    uid: String,
}

impl Machine {
    fn new() -> Self {
        let mut m = Self {
            dir: tempfile::tempdir().unwrap(),
            uid: String::new(),
        };
        let tasks = m.path("tasks").display().to_string();
        m.ok(&["project", "add", "work", "--path", &tasks, "--prefix", "T"]);
        let config = m.path("tasks/project.toml");
        let owner = "\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n";
        let with_owner = std::fs::read_to_string(&config).unwrap() + owner;
        std::fs::write(&config, with_owner).unwrap();
        m.ok(&["add", "Shared"]);
        m.ok(&["set", "T-1", "body=one\ntwo\nthree\n"]);
        m.uid = m
            .task()
            .lines()
            .find_map(|line| line.strip_prefix("uid: "))
            .unwrap()
            .to_string();
        m
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn cadet(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cadet"));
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

    // In the script, `$cadet` is the binary under test and `$task` the task's own file.
    fn edit(&self, script: &str) -> Output {
        let editor = self.path("editor.sh");
        let script = format!(
            "#!/bin/sh\nset -e\ncadet='{}'\ntask='{}'\n{script}\n",
            env!("CARGO_BIN_EXE_cadet"),
            self.path("tasks/shared.md").display()
        );
        std::fs::write(&editor, script).unwrap();
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
        self.cadet(&["edit", "T-1"])
            .env("EDITOR", &editor)
            .output()
            .unwrap()
    }

    fn claim(&self, owner: &str) -> String {
        format!(
            "\"$cadet\" claim T-1 --uid {} --owner {owner} --from todo --to doing > /dev/null",
            self.uid
        )
    }

    fn task(&self) -> String {
        std::fs::read_to_string(self.path("tasks/shared.md")).unwrap()
    }

    fn drafts(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut folders = vec![self.path("home/edits")];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                match entry.path() {
                    path if path.is_dir() => folders.push(path),
                    path => found.push(path),
                }
            }
        }
        found
    }

    fn assert_refused(&self, out: &Output, reason: &str, typed: &str) {
        let log = stderr(out);
        assert!(!out.status.success(), "{log}");
        assert!(log.contains(reason), "{log}");
        let drafts = self.drafts();
        assert_eq!(drafts.len(), 1, "{drafts:?}");
        assert!(log.contains(&drafts[0].display().to_string()), "{log}");
        let kept = std::fs::read_to_string(&drafts[0]).unwrap();
        assert!(kept.contains(typed), "{kept}");
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn a_claim_made_while_the_editor_is_open_is_kept() {
    let m = Machine::new();
    // The editor holds the old text in memory and saves over whatever is there.
    let out = m.edit(&format!(
        "text=$(cat \"$1\")\n{}\nprintf '%s\\nmore text\\n' \"$text\" > \"$1\"",
        m.claim("alice")
    ));
    assert!(out.status.success(), "{}", stderr(&out));

    let task = m.task();
    assert!(task.contains("\nstate: doing\n"), "{task}");
    assert!(task.contains("\nowner: \"alice\"\n"), "{task}");
    assert!(task.ends_with("one\ntwo\nthree\nmore text\n"), "{task}");
    let second = m
        .cadet(&["claim", "T-1", "--uid", &m.uid, "--owner", "bob"])
        .args(["--from", "todo", "--to", "doing"])
        .output()
        .unwrap();
    assert!(!second.status.success());

    m.ok(&["undo"]);
    let undone = m.task();
    assert!(undone.contains("\nowner: \"alice\"\n"), "{undone}");
    assert!(undone.ends_with("one\ntwo\nthree\n"), "{undone}");
}

#[test]
fn text_written_while_the_editor_is_open_is_kept() {
    for theirs in [
        "\"$cadet\" set T-1 \"body=ONE\ntwo\nthree\n\" > /dev/null",
        "sed 's/^one$/ONE/' \"$task\" > \"$task.new\"; mv \"$task.new\" \"$task\"",
    ] {
        let m = Machine::new();
        let out = m.edit(&format!(
            "text=$(cat \"$1\")\n{theirs}\nprintf '%s\\nmore text\\n' \"$text\" > \"$1\""
        ));
        assert!(out.status.success(), "{}", stderr(&out));
        let task = m.task();
        assert!(task.ends_with("ONE\ntwo\nthree\nmore text\n"), "{task}");
    }
}

#[test]
fn an_edit_that_contradicts_another_write_is_refused_and_kept() {
    let m = Machine::new();
    let out = m.edit(&format!(
        "{}\nsed 's/^state: todo/state: done/' \"$1\" > \"$1.new\"; mv \"$1.new\" \"$1\"",
        m.claim("alice")
    ));
    m.assert_refused(&out, "your edit also changed `state`", "\nstate: done\n");
    assert!(m.task().contains("\nstate: doing\n"), "{}", m.task());

    let m = Machine::new();
    let out = m.edit(
        "\"$cadet\" set T-1 \"body=one\n2\nthree\n\" > /dev/null\n\
         sed 's/^two$/zwei/' \"$1\" > \"$1.new\"; mv \"$1.new\" \"$1\"",
    );
    m.assert_refused(&out, "the same part of the text", "\nzwei\n");
    assert!(m.task().ends_with("one\n2\nthree\n"), "{}", m.task());
}

#[test]
fn an_edit_of_a_task_removed_meanwhile_does_not_bring_it_back() {
    let m = Machine::new();
    let out = m.edit("\"$cadet\" rm T-1 > /dev/null\necho typed >> \"$1\"");
    m.assert_refused(&out, "T-1 is no longer there", "typed\n");
    assert!(!m.path("tasks/shared.md").exists());
}

#[test]
fn an_edit_follows_a_task_whose_file_was_renamed_meanwhile() {
    let m = Machine::new();
    let out = m.edit("mv \"$task\" \"$(dirname \"$task\")/renamed.md\"\necho typed >> \"$1\"");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!m.path("tasks/shared.md").exists());
    let task = std::fs::read_to_string(m.path("tasks/renamed.md")).unwrap();
    assert!(task.ends_with("three\ntyped\n"), "{task}");
}

#[test]
fn a_draft_is_private_and_goes_away_once_it_is_saved() {
    let m = Machine::new();
    let out = m.edit("echo typed >> \"$1\"\nls -ld \"$1\" \"$(dirname \"$1\")\"");
    assert!(out.status.success(), "{}", stderr(&out));
    let listed = String::from_utf8(out.stdout).unwrap();
    let modes: Vec<&str> = listed.lines().map(|line| &line[..10]).collect();
    assert_eq!(modes, ["drwx------", "-rw-------"], "{listed}");
    assert_eq!(mode(&m.path("home/edits")), 0o700);
    assert_eq!(m.drafts(), Vec::<PathBuf>::new());
}

#[test]
fn an_edit_that_changes_nothing_says_so_and_records_nothing() {
    let m = Machine::new();
    let before = m.task();
    let out = m.edit("true");
    assert!(out.status.success());
    assert!(
        stderr(&out).contains("T-1 was not changed"),
        "{}",
        stderr(&out)
    );
    assert_eq!(m.task(), before);
    assert_eq!(m.drafts(), Vec::<PathBuf>::new());
    m.ok(&["undo"]);
    assert!(!m.task().contains("three"));
}

#[test]
fn text_left_from_an_earlier_edit_is_pointed_out() {
    let m = Machine::new();
    let out = m.edit("\"$cadet\" set T-1 title=Theirs > /dev/null\nsed 's/^title: .*/title: Mine/' \"$1\" > \"$1.new\"; mv \"$1.new\" \"$1\"");
    assert!(!out.status.success());
    let left = m.drafts().remove(0);

    let out = m.edit("echo typed >> \"$1\"");
    assert!(out.status.success());
    assert!(
        stderr(&out).contains(&left.display().to_string()),
        "{}",
        stderr(&out)
    );
    assert_eq!(m.drafts(), [left]);
}

#[test]
fn an_editor_that_cannot_start_leaves_no_draft() {
    let m = Machine::new();
    let out = m
        .cadet(&["edit", "T-1"])
        .env("EDITOR", "/nonexistent/editor")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("could not launch editor"));
    assert_eq!(m.drafts(), Vec::<PathBuf>::new());
}
