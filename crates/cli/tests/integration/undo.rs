#![cfg(unix)]

use crate::shared;

use crate::shared::last_change;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Machine {
    dir: tempfile::TempDir,
}

fn log(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

impl Machine {
    fn new() -> Self {
        let m = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        let tasks = m.path("tasks").display().to_string();
        m.ok(&["project", "add", "work", "--path", &tasks, "--prefix", "T"]);
        for title in ["mine", "theirs"] {
            m.ok(&["add", title]);
        }
        m
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn cadet(&self, args: &[&str]) -> Command {
        let mut cmd = shared::cadet(&self.path("home"));
        cmd.current_dir(self.dir.path()).args(args);
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cadet(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", log(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    fn refused(&self, args: &[&str], message: &str) {
        let before = self.notes();
        let out = self.run(args);
        assert_eq!(self.notes(), before, "{args:?}: {}", log(&out));
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", log(&out));
        assert!(log(&out).contains(message), "{args:?}: {}", log(&out));
    }

    // Undoes the last change the way a script does. Returns what cadet said it was.
    fn undo(&self, force: &[&str]) -> String {
        let before = self.notes();
        let shown = self.run(&[&["undo"], force].concat());
        assert_eq!(self.notes(), before, "{}", log(&shown));
        let op = last_change(&shown);
        assert_eq!(
            self.ok(&[&["undo", "--op", &op], force].concat()),
            "reverted\n"
        );
        log(&shown)
    }

    fn notes(&self) -> BTreeMap<PathBuf, String> {
        notes_in(&self.path("tasks"))
    }

    fn note(&self, name: &str) -> String {
        std::fs::read_to_string(self.path("tasks").join(name)).unwrap()
    }

    fn history(&self) -> Vec<String> {
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(self.path("home/repos/work.git"))
            .args(["log", "--format=%s"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn script(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    // With a `git` that counts its calls and does something else at call number `at`.
    // Returns the output and whether the command got that far.
    fn with_git_call(&self, args: &[&str], at: usize, instead: &str) -> (Output, bool) {
        let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|folder| folder.join("git"))
            .find(|git| git.is_file())
            .unwrap();
        let (count, reached) = (self.path("calls"), self.path("reached"));
        let _ = std::fs::remove_file(&count);
        let _ = std::fs::remove_file(&reached);
        let git = self.script(
            "bin/git",
            &format!(
                "echo >> '{count}'\n\
                 real='{real}'\n\
                 if [ $(wc -l < '{count}') -eq {at} ]; then : > '{reached}'; {instead}; fi\n\
                 exec \"$real\" \"$@\"",
                count = count.display(),
                reached = reached.display(),
                real = real.display(),
            ),
        );
        let editor = self.path("editor");
        if !editor.exists() {
            self.script("editor", "printf 'edited\\n' >> \"$1\"");
        }
        let path = std::env::join_paths(
            std::iter::once(git.parent().unwrap().to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let out = self
            .cadet(args)
            .env("PATH", path)
            .env("EDITOR", &editor)
            .env("VISUAL", &editor)
            .output()
            .unwrap();
        (out, reached.exists())
    }
}

fn notes_in(folder: &Path) -> BTreeMap<PathBuf, String> {
    std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .map(|path| (path.clone(), std::fs::read_to_string(&path).unwrap()))
        .collect()
}

// Before every try another task is added, which only a wrong undo would take back.
fn interrupted_everywhere(args: &[&str], instead: &str) {
    let m = Machine::new();
    let mut at = 1;
    loop {
        let context = |out: &Output| format!("{args:?}, call {at}, {instead}: {}", log(out));
        m.ok(&["add", &format!("unrelated {at}")]);
        let before = m.notes();
        let (out, reached) = m.with_git_call(args, at, instead);
        let after = m.notes();

        let undo = m.run(&["undo"]);
        assert_eq!(m.notes(), after, "{}", context(&undo));
        let shown = log(&undo);
        if after != before {
            if shown.contains("was not recorded") {
                assert!(
                    !out.status.success() || log(&out).contains("could not record it"),
                    "{}",
                    context(&out)
                );
            } else {
                m.ok(&["undo", "--op", &last_change(&undo)]);
                assert_eq!(m.notes(), before, "{}: {shown}", context(&out));
            }
        } else if args[0] != "add" {
            assert!(shown.contains("add T-"), "{}: {shown}", context(&out));
        }
        if !reached {
            assert!(at > 5, "the command calls git more often than that");
            return;
        }
        // The next round starts from the text this one started from.
        for path in after.keys().filter(|path| !before.contains_key(*path)) {
            let _ = std::fs::remove_file(path);
        }
        for (path, text) in &before {
            std::fs::write(path, text).unwrap();
        }
        m.ok(&["ls"]);
        at += 1;
    }
}

const COMMANDS: [&[&str]; 5] = [
    &["set", "T-1", "body=changed"],
    &["add", "new"],
    &["rm", "T-1"],
    &["done", "T-1", "T-2"],
    &["edit", "T-1"],
];

fn all_commands_interrupted(instead: &str) {
    std::thread::scope(|scope| {
        for args in COMMANDS {
            scope.spawn(move || interrupted_everywhere(args, instead));
        }
    });
}

#[test]
fn a_command_killed_before_any_git_call_never_makes_undo_take_back_another_change() {
    all_commands_interrupted("kill -9 $PPID; exit 1");
}

#[test]
fn a_command_killed_after_any_git_call_never_makes_undo_take_back_another_change() {
    all_commands_interrupted("\"$real\" \"$@\"; kill -9 $PPID; exit 1");
}

#[test]
fn a_git_call_that_fails_never_makes_undo_take_back_another_change() {
    all_commands_interrupted("echo broken >&2; exit 1");
}

#[test]
fn a_claim_stands_when_another_agent_undoes() {
    let m = Machine::new();
    m.ok(&["set", "T-1", "body=mine"]);
    let mine = last_change(&m.run(&["undo"]));
    m.ok(&["mv", "T-2", "doing"]);
    let claim = "T-2 -> doing (task T-2)";
    m.refused(&["undo"], claim);
    m.refused(&["undo", "--op", &mine], "is not the last change");
    m.refused(&["undo", "--force"], claim);
    assert!(m.note("theirs.md").contains("state: doing"));

    let told = m.undo(&[]);
    assert!(told.contains(claim), "{told}");
    assert!(m.note("theirs.md").contains("state: todo"));
    let out = m.run(&["undo", "--op", &mine]);
    assert!(
        log(&out).contains("took back") && log(&out).contains("(task T-1)"),
        "{}",
        log(&out)
    );
}

#[test]
fn undo_leaves_a_file_that_changed_since() {
    let m = Machine::new();
    m.ok(&["done", "T-1", "T-2"]);
    let recorded = m.note("mine.md");
    let path = m.path("tasks/mine.md");
    let by_hand = recorded.clone() + "by hand\n";
    std::fs::write(&path, &by_hand).unwrap();
    m.refused(&["undo"], "mine.md was changed, moved or removed since");

    std::fs::write(&path, &recorded).unwrap();
    std::fs::rename(&path, m.path("tasks/renamed.md")).unwrap();
    m.refused(&["undo"], "mine.md was changed, moved or removed since");

    std::fs::rename(m.path("tasks/renamed.md"), &path).unwrap();
    std::fs::write(&path, &by_hand).unwrap();
    m.undo(&["--force"]);
    assert!(m.note("mine.md").contains("state: todo"));
    assert!(m.note("theirs.md").contains("state: todo"));
}

#[test]
fn a_task_that_cadet_cannot_follow_stops_undo_only_where_it_was_changed() {
    let m = Machine::new();
    std::fs::rename(m.path("tasks/mine.md"), m.path("elsewhere.md")).unwrap();
    std::os::unix::fs::symlink(m.path("elsewhere.md"), m.path("tasks/mine.md")).unwrap();
    m.ok(&["set", "T-2", "body=before"]);
    let before = m.note("theirs.md");

    let editor = m.script("editor", "printf 'edited\\n' >> \"$1\"");
    let edit = || {
        let mut cmd = m.cadet(&["edit", "T-1"]);
        cmd.env("EDITOR", &editor).env("VISUAL", &editor);
        cmd.output().unwrap()
    };
    let out = edit();
    assert!(out.status.success(), "{}", log(&out));
    assert!(log(&out).contains("could not record it"), "{}", log(&out));
    assert!(m.note("mine.md").contains("edited"));
    m.refused(&["undo"], "edit T-1");

    m.ok(&["set", "T-2", "body=after"]);
    m.undo(&[]);
    assert_eq!(m.note("theirs.md"), before);
    m.refused(&["undo"], "was not recorded");
    m.undo(&["--force"]);
    assert!(!m.note("theirs.md").contains("before"));
    assert!(m.note("mine.md").contains("edited"));
    let told = m.undo(&[]);
    assert!(told.contains("add T-2"), "{told}");
}

fn git(at: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(at)
        .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", log(&out));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn a_task_in_a_nested_repository_is_recorded() {
    let m = Machine::new();
    let nested = m.path("tasks/nested");
    std::fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    std::fs::rename(m.path("tasks/mine.md"), nested.join("mine.md")).unwrap();
    git(&nested, &["add", "mine.md"]);
    git(&nested, &["commit", "-qm", "theirs"]);
    let before = m.note("nested/mine.md");

    m.ok(&["set", "T-1", "body=changed"]);
    assert!(m.note("nested/mine.md").contains("changed"));
    m.undo(&[]);
    assert_eq!(m.note("nested/mine.md"), before);
    assert_eq!(git(&nested, &["status", "--porcelain"]), "");
}

#[test]
fn an_ignored_task_is_recorded_and_the_projects_own_repository_stays_as_it_is() {
    let m = Machine::new();
    let tasks = m.path("tasks");
    std::fs::write(tasks.join(".gitignore"), "mine.md\n").unwrap();
    git(&tasks, &["init", "-q"]);
    git(&tasks, &["add", "."]);
    git(&tasks, &["commit", "-qm", "all but one"]);
    let own = |name: &str| std::fs::read(tasks.join(".git").join(name)).unwrap();
    let objects = || git(&tasks, &["count-objects", "-v"]);
    let state = || (own("index"), own("HEAD"), own("logs/HEAD"), objects());
    let (before, untouched) = (m.note("mine.md"), state());

    // What a hook of the project's own repository hands to the commands it runs.
    let from_a_hook = |args: &[&str]| {
        m.cadet(args)
            .env("GIT_DIR", tasks.join(".git"))
            .env("GIT_WORK_TREE", &tasks)
            .env("GIT_INDEX_FILE", tasks.join(".git/index"))
            .env("GIT_OBJECT_DIRECTORY", tasks.join(".git/objects"))
            .env("GIT_REFERENCE_BACKEND", "reftable")
            .output()
            .unwrap()
    };
    let out = from_a_hook(&["set", "T-1", "body=changed"]);
    assert!(out.status.success(), "{}", log(&out));
    assert_eq!(log(&out), "");
    assert_eq!(state(), untouched);
    assert_eq!(m.history()[0], "update T-1");
    let op = last_change(&from_a_hook(&["undo"]));
    let out = from_a_hook(&["undo", "--op", &op]);
    assert!(out.status.success(), "{}", log(&out));
    assert_eq!(m.note("mine.md"), before);
    assert_eq!(state(), untouched);
}

// Runs in a directory that is gone by the time cadet starts.
fn from_a_removed_directory(m: &Machine, args: &[&str]) -> Output {
    let gone = m.path("gone");
    std::fs::create_dir(&gone).unwrap();
    let mut sh = Command::new("/bin/sh");
    shared::isolate(&mut sh);
    sh.args(["-c", "rmdir \"$PWD\" && exec \"$@\"", "sh"])
        .arg(env!("CARGO_BIN_EXE_cadet"))
        .args(args)
        .env("CADET_HOME", m.path("home"))
        .current_dir(&gone)
        .output()
        .unwrap()
}

#[test]
fn a_write_from_a_removed_directory_is_recorded() {
    let m = Machine::new();
    let before = m.notes();
    let set = ["--project", "work", "set", "T-1", "body=changed"];
    let out = from_a_removed_directory(&m, &set);
    assert!(out.status.success(), "{}", log(&out));
    assert_eq!(log(&out), "");
    let told = m.undo(&[]);
    assert!(told.contains("update T-1"), "{told}");
    assert_eq!(m.notes(), before);
}

#[test]
fn a_removed_directory_never_means_the_default_project() {
    let m = Machine::new();
    let config = m.path("tasks/project.toml");
    let (notes, workflow) = (m.notes(), std::fs::read(&config).unwrap());
    for args in [
        &["add", "stray"][..],
        &["ls"],
        &["project", "state", "add", "stray"],
        &["project", "which"],
    ] {
        let out = from_a_removed_directory(&m, args);
        assert_eq!(m.notes(), notes, "{args:?}");
        assert_eq!(std::fs::read(&config).unwrap(), workflow, "{args:?}");
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let told = log(&out);
        assert!(
            told.contains("the current directory cannot be read"),
            "{told}"
        );
    }
}

#[test]
fn undo_after_a_state_was_renamed_leaves_no_task_in_a_state_that_is_gone() {
    let m = Machine::new();
    m.ok(&["project", "state", "rename", "todo", "later", "work"]);
    m.refused(
        &["undo"],
        "in the state `todo`, which this project does not have",
    );
    let told = log(&m.run(&["undo"]));
    assert!(told.contains("T-1, T-2"), "{told}");
    m.ok(&["project", "state", "add", "todo", "work"]);
    m.undo(&[]);
    assert!(m.note("mine.md").contains("state: todo"));
}

#[test]
fn an_edit_is_recorded_when_the_index_was_deleted_meanwhile() {
    let m = Machine::new();
    let index = m.path("home/index.db");
    let editor = m.script(
        "editor",
        &format!(
            "'{}' add meanwhile >/dev/null; rm -f '{}'*; printf 'edited\\n' >> \"$1\"",
            env!("CARGO_BIN_EXE_cadet"),
            index.display()
        ),
    );
    let before = m.note("mine.md");
    let mut edit = m.cadet(&["edit", "T-1"]);
    edit.env("EDITOR", &editor).env("VISUAL", &editor);
    let out = edit.output().unwrap();
    assert!(out.status.success(), "{}", log(&out));
    assert_eq!(m.note("mine.md"), before.clone() + "edited\n");
    let told = m.undo(&[]);
    assert!(told.contains("edit T-1"), "{told}");
    assert_eq!(m.note("mine.md"), before);
    assert!(m.path("tasks/meanwhile.md").exists());
}

// As a sync program does while the editor is open. The copy sorts before the task's own file.
fn edit_with_a_copy_appearing(m: &Machine) -> Command {
    let copy = m.path("tasks/mine (conflicted copy).md");
    let mine = m.path("tasks/mine.md");
    let editor = m.script(
        "editor",
        &format!(
            "cp '{}' '{}'; printf 'edited\\n' >> \"$1\"",
            mine.display(),
            copy.display()
        ),
    );
    let mut edit = m.cadet(&["edit", "T-1"]);
    edit.env("EDITOR", &editor).env("VISUAL", &editor);
    edit
}

#[test]
fn undo_of_an_edit_keeps_a_hand_edit_when_a_copy_of_the_task_appeared() {
    let m = Machine::new();
    let by_hand = m.note("mine.md") + "by hand\n";
    std::fs::write(m.path("tasks/mine.md"), &by_hand).unwrap();
    let out = edit_with_a_copy_appearing(&m).output().unwrap();
    assert!(out.status.success(), "{}", log(&out));
    assert_eq!(m.note("mine.md"), by_hand.clone() + "edited\n");

    let told = m.undo(&[]);
    assert!(told.contains("edit T-1"), "{told}");
    assert_eq!(m.note("mine.md"), by_hand);
}

#[test]
fn undo_of_an_edit_keeps_a_task_that_was_never_recorded_when_a_copy_appeared() {
    let m = Machine::new();
    let before = m.note("mine.md");
    std::fs::remove_dir_all(m.path("home/repos/work.git")).unwrap();
    let out = edit_with_a_copy_appearing(&m).output().unwrap();
    assert!(out.status.success(), "{}", log(&out));

    let told = m.undo(&[]);
    assert!(told.contains("edit T-1"), "{told}");
    assert_eq!(m.note("mine.md"), before);
}

#[test]
fn an_edit_killed_after_a_copy_appeared_is_never_skipped_by_undo() {
    for at in 1.. {
        let m = Machine::new();
        let before = m.note("mine.md");
        edit_with_a_copy_appearing(&m);
        let (_, reached) = m.with_git_call(&["edit", "T-1"], at, "kill -9 $PPID; exit 1");
        if !reached {
            assert!(at > 5);
            return;
        }
        if m.note("mine.md") != before {
            let shown = log(&m.run(&["undo"]));
            assert!(shown.contains("edit T-1"), "call {at}: {shown}");
        }
    }
}

#[test]
fn a_copy_that_appears_while_a_command_runs_never_makes_undo_take_back_another_change() {
    let commands: [&[&str]; 3] = [
        &["set", "T-1", "body=changed"],
        &["done", "T-1"],
        &["rm", "T-1"],
    ];
    let appears_at_every_call = |args: &[&str]| {
        for at in 1.. {
            let m = Machine::new();
            let [mine, copy] = ["mine.md", "mine (conflicted copy).md"]
                .map(|name| m.path("tasks").join(name).display().to_string());
            let (out, reached) = m.with_git_call(args, at, &format!("cp '{mine}' '{copy}'"));
            if !reached {
                assert!(at > 5);
                return;
            }
            assert!(out.status.success(), "{args:?}, call {at}: {}", log(&out));
            let shown = log(&m.run(&["undo"]));
            assert!(shown.contains("T-1"), "{args:?}, call {at}: {shown}");
        }
    };
    std::thread::scope(|scope| {
        for args in commands {
            scope.spawn(move || appears_at_every_call(args));
        }
    });
}

#[test]
fn a_history_starts_and_is_used_while_git_traces() {
    let m = Machine::new();
    std::fs::remove_dir_all(m.path("home/repos/work.git")).unwrap();
    let before = m.note("mine.md");
    let traced = |args: &[&str]| m.cadet(args).env("GIT_TRACE", "1").output().unwrap();
    let out = traced(&["set", "T-1", "body=changed"]);
    assert!(out.status.success(), "{}", log(&out));
    let op = last_change(&traced(&["undo"]));
    let out = traced(&["undo", "--op", &op]);
    assert!(out.status.success(), "{}", log(&out));
    assert_eq!(m.note("mine.md"), before);
}

#[test]
fn undo_steps_over_an_adoption() {
    let m = Machine::new();
    let loose = "---\ntitle: Loose\nstate: todo\n---\nby hand\n";
    std::fs::write(m.path("tasks/loose.md"), loose).unwrap();
    m.ok(&["adopt"]);
    let adopted = m.note("loose.md");
    assert!(adopted.contains("uid: "), "{adopted}");
    let history = m.history();
    assert_eq!(history[0], "snapshot after reconcile");
    assert_eq!(history[1], "snapshot before reconcile");

    let before_bytes = Command::new("git")
        .arg("--git-dir")
        .arg(m.path("home/repos/work.git"))
        .args(["show", "HEAD~1:loose.md"])
        .output()
        .unwrap();
    assert!(before_bytes.status.success());
    assert_eq!(before_bytes.stdout, loose.as_bytes());

    let told = m.undo(&[]);
    assert!(told.contains("add T-2"), "{told}");
    assert_eq!(m.note("loose.md"), adopted);
}

#[test]
fn nested_state_note_is_neither_listed_nor_offered_for_adoption() {
    let m = Machine::new();
    let contact = "---\ntitle: Contact\naddress:\n  city: Berlin\n  state: BE\n---\nJust a note.\n";
    std::fs::write(m.path("tasks/contact.md"), contact).unwrap();

    let ls = m.run(&["ls"]);
    assert!(ls.status.success(), "{}", log(&ls));
    let stderr = log(&ls);
    let stdout = String::from_utf8(ls.stdout).unwrap();
    assert!(stdout.contains("T-1") && stdout.contains("T-2"), "{stdout}");
    assert!(!stdout.contains("Contact"), "{stdout}");
    assert!(!stderr.contains("ready to adopt"), "{stderr}");

    let adopt = m.ok(&["adopt"]);
    assert_eq!(adopt, "adopted 0 note(s)\n");
    assert_eq!(m.note("contact.md"), contact);
}

#[test]
fn undo_asks_at_a_terminal() {
    let m = Machine::new();
    let format_out = |out: &Output| {
        format!(
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        )
    };
    let answer = |answer: &str| {
        let script = m.path("ask.exp");
        std::fs::write(
            &script,
            format!(
                "set timeout 20\n\
                 spawn $env(CADET_BIN) undo\n\
                 expect {{\n\
                     \"take it back?\" {{}}\n\
                     timeout {{puts stderr \"timed out waiting for undo prompt\"; exit 97}}\n\
                     eof {{puts stderr \"undo exited before asking for confirmation\"; exit 96}}\n\
                 }}\n\
                 send \"{answer}\\r\"\n\
                 expect {{\n\
                     eof {{}}\n\
                     timeout {{puts stderr \"undo did not exit after confirmation\"; exit 94}}\n\
                 }}\n\
                 set result [wait]\n\
                 if {{[llength $result] != 4 || [lindex $result 2] != 0}} {{\n\
                     puts stderr \"unexpected undo wait result: $result\"\n\
                     exit 93\n\
                 }}\n\
                 exit [lindex $result 3]\n"
            ),
        )
        .unwrap();
        let mut expect = Command::new("/usr/bin/expect");
        shared::isolate(&mut expect);
        expect
            .arg(&script)
            .env("CADET_BIN", env!("CARGO_BIN_EXE_cadet"))
            .env("CADET_HOME", m.path("home"))
            .output()
            .unwrap()
    };
    if !Path::new("/usr/bin/expect").exists() {
        return;
    }
    let before = m.notes();
    let no = answer("n");
    let shown = String::from_utf8_lossy(&no.stdout).into_owned();
    let diag = format_out(&no);
    assert!(shown.contains("add T-2: theirs (task T-2)"), "{diag}");
    assert_eq!(no.status.code(), Some(1), "{diag}");
    assert_eq!(m.notes(), before);

    let yes = answer("y");
    let shown = String::from_utf8_lossy(&yes.stdout).into_owned();
    let diag = format_out(&yes);
    assert!(yes.status.success(), "{diag}");
    assert!(shown.contains("reverted"), "{diag}");
    assert!(!m.path("tasks/theirs.md").exists());

    let raced = Machine::new();
    let script = raced.path("race.exp");
    std::fs::write(
        &script,
        "set timeout 20\n\
         spawn $env(CADET_BIN) undo\n\
         expect {\n\
             \"take it back?\" {}\n\
             timeout {puts stderr \"timed out waiting for undo prompt\"; exit 97}\n\
             eof {puts stderr \"undo exited before asking for confirmation\"; exit 96}\n\
         }\n\
         # Keep stderr in the pipe so Tcl does not need a temporary file.\n\
         if {[catch {exec $env(CADET_BIN) add raced </dev/null 2>@1} add_out]} {\n\
             puts stderr \"intervening add failed: $add_out\"\n\
             exit 95\n\
         }\n\
         puts stdout $add_out\n\
         send \"y\\r\"\n\
         expect {\n\
             eof {}\n\
             timeout {puts stderr \"undo did not exit after confirmation\"; exit 94}\n\
         }\n\
         set result [wait]\n\
         if {[llength $result] != 4 || [lindex $result 2] != 0} {\n\
             puts stderr \"unexpected undo wait result: $result\"\n\
             exit 93\n\
         }\n\
         exit [lindex $result 3]\n",
    )
    .unwrap();
    let mut expect = Command::new("/usr/bin/expect");
    shared::isolate(&mut expect);
    let out = expect
        .arg(&script)
        .env("CADET_BIN", env!("CARGO_BIN_EXE_cadet"))
        .env("CADET_HOME", raced.path("home"))
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&out.stdout).into_owned();
    let diag = format_out(&out);
    assert_eq!(out.status.code(), Some(1), "{diag}");
    assert!(shown.contains("is not the last change"), "{diag}");
    assert!(raced.path("tasks/theirs.md").exists());
    assert!(raced.path("tasks/raced.md").exists());
}

#[test]
fn an_adoption_that_cannot_be_recorded_says_so() {
    let m = Machine::new();
    let loose = "---\ntitle: Loose\nstate: todo\n---\nby hand\n";
    std::fs::write(m.path("tasks/loose.md"), loose).unwrap();
    // Stops the branch from moving to the new commit.
    std::fs::write(m.path("home/repos/work.git/refs/heads/main.lock"), "").unwrap();
    let out = m.run(&["adopt"]);
    assert!(out.status.success(), "{}", log(&out));
    assert!(m.note("loose.md").contains("uid: "));
    let told = "could not record what was written to loose.md";
    assert!(log(&out).contains(told), "{}", log(&out));
}

#[test]
fn a_linked_task_write_warns_and_stops_undo_without_reverting_earlier_work() {
    let m = Machine::new();
    std::fs::rename(m.path("tasks/mine.md"), m.path("elsewhere.md")).unwrap();
    std::os::unix::fs::symlink(m.path("elsewhere.md"), m.path("tasks/mine.md")).unwrap();
    m.ok(&["set", "T-2", "body=before"]);
    let before = m.note("theirs.md");

    let out = m.run(&["mv", "T-1", "doing"]);
    assert!(out.status.success(), "{}", log(&out));
    assert!(log(&out).contains("could not record it"), "{}", log(&out));
    assert!(
        m.path("tasks/mine.md")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );
    assert!(
        std::fs::read_to_string(m.path("elsewhere.md"))
            .unwrap()
            .contains("\nstate: doing\n")
    );
    m.refused(&["undo"], "T-1 -> doing");
    assert_eq!(m.note("theirs.md"), before);

    m.ok(&["set", "T-2", "body=after"]);
    m.undo(&[]);
    assert_eq!(m.note("theirs.md"), before);
    m.refused(&["undo"], "was not recorded");
    m.undo(&["--force"]);
    assert!(!m.note("theirs.md").contains("before"));
    assert!(
        m.path("tasks/mine.md")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );
    assert!(
        std::fs::read_to_string(m.path("elsewhere.md"))
            .unwrap()
            .contains("\nstate: doing\n")
    );
}

#[test]
fn linked_adoption_warns_only_for_links_keeps_regular_snapshot_and_steps_over_undo() {
    let m = Machine::new();
    m.ok(&["set", "T-2", "body=before"]);
    let regular = "---\ntitle: Regular\nstate: todo\n---\nregular body\n";
    let linked_note = "---\ntitle: Linked note\nstate: todo\n---\nlinked body\n";
    let sub_note = "---\ntitle: Subdir note\nstate: todo\n---\nsubdir body\n";
    std::fs::write(m.path("tasks/regular.md"), regular).unwrap();
    let outside = m.path("outside-note.md");
    std::fs::write(&outside, linked_note).unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o640)).unwrap();
    std::os::unix::fs::symlink(&outside, m.path("tasks/linked.md")).unwrap();

    let outside_sub = m.path("outside-sub");
    std::fs::create_dir(&outside_sub).unwrap();
    let sub_target = outside_sub.join("in-sub.md");
    std::fs::write(&sub_target, sub_note).unwrap();
    std::os::unix::fs::symlink(&outside_sub, m.path("tasks/sub")).unwrap();

    let out = m.run(&["adopt"]);
    assert!(out.status.success(), "{}", log(&out));
    let warned = log(&out);
    for expected in [
        "the safety net could not record the text before rewriting: linked.md is a link or inside a linked folder",
        "the safety net could not record what was written: linked.md is a link or inside a linked folder",
        "the safety net could not record the text before rewriting: sub/in-sub.md is a link or inside a linked folder",
        "the safety net could not record what was written: sub/in-sub.md is a link or inside a linked folder",
    ] {
        assert_eq!(
            warned.matches(expected).count(),
            1,
            "expected exactly one `{expected}` warning:\n{warned}"
        );
    }
    assert!(
        !warned.contains("regular.md"),
        "regular file was recorded and must not be named in linked warning: {warned}"
    );

    assert!(
        m.path("tasks/linked.md")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );
    assert!(m.path("tasks/sub").symlink_metadata().unwrap().is_symlink());
    let target_text = std::fs::read_to_string(&outside).unwrap();
    assert!(target_text.contains("uid: "), "{target_text}");
    assert!(target_text.contains("linked body"), "{target_text}");
    assert_eq!(
        std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let sub_text = std::fs::read_to_string(&sub_target).unwrap();
    assert!(sub_text.contains("uid: "), "{sub_text}");
    assert!(sub_text.contains("subdir body"), "{sub_text}");

    let history = m.history();
    assert_eq!(history[0], "snapshot after reconcile");
    assert_eq!(history[1], "snapshot before reconcile");
    let before_snap = git(
        &m.path("home/repos/work.git"),
        &["show", "HEAD~1:regular.md"],
    );
    assert_eq!(before_snap, regular);
    let after_snap = git(&m.path("home/repos/work.git"), &["show", "HEAD:regular.md"]);
    assert!(after_snap.contains("uid: "), "{after_snap}");
    assert!(after_snap.contains("regular body"), "{after_snap}");

    let told = m.undo(&[]);
    assert!(told.contains("update T-2"), "{told}");
    assert!(!m.note("theirs.md").contains("before"));
    assert!(
        m.path("tasks/linked.md")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), target_text);
    assert_eq!(std::fs::read_to_string(&sub_target).unwrap(), sub_text);

    let linked_key = target_text
        .lines()
        .find_map(|line| line.strip_prefix("key: "))
        .unwrap()
        .trim()
        .to_string();
    let mv_out = m.run(&["mv", &linked_key, "doing"]);
    assert!(mv_out.status.success(), "{}", log(&mv_out));
    assert!(
        log(&mv_out).contains("could not record it"),
        "{}",
        log(&mv_out)
    );
    m.refused(&["undo"], &format!("{linked_key} -> doing"));
    assert!(m.path("tasks/theirs.md").exists());
}
