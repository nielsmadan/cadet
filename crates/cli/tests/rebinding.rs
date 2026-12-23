#![cfg(unix)]

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::{Path, PathBuf};
use std::process::Stdio;

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        machine.ok(&["project", "add", "work", "--path", &machine.folder("old")]);
        machine
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn folder(&self, name: &str) -> String {
        self.path(name).display().to_string()
    }

    fn cadet(&self) -> Command {
        let mut cmd = Command::cargo_bin("cadet").unwrap();
        cmd.env("CADET_HOME", self.path("home"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CADET_PROJECT");
        cmd
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.cadet().args(args).assert().success();
        String::from_utf8(out.get_output().stdout.clone()).unwrap()
    }

    fn refused(&self, args: &[&str], message: &str) {
        self.cadet()
            .args(args)
            .assert()
            .failure()
            .stderr(predicate::str::contains(message));
    }

    fn move_to(&self, name: &str) {
        self.ok(&["project", "add", "work", "--path", &self.folder(name)]);
    }

    fn move_back_to(&self, name: &str) {
        let path = self.folder(name);
        self.ok(&["project", "add", "work", "--path", &path, "--force"]);
    }

    fn registry(&self) -> String {
        std::fs::read_to_string(self.path("home/config.toml")).unwrap()
    }

    fn uids(&self) -> Vec<String> {
        ["1", "2", "3"]
            .iter()
            .map(|key| {
                let shown: serde_json::Value =
                    serde_json::from_str(&self.ok(&["show", key, "--json"])).unwrap();
                shown["task"]["uid"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    fn note(&self, folder: &str) -> String {
        std::fs::read_to_string(self.path(folder).join("note.md")).unwrap()
    }

    fn history(&self, repo: &Path) -> String {
        let out = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(repo)
            .args(["log", "--format=%H %s"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    // Runs a command that is already waiting for the project lock when `meanwhile` happens.
    fn queued(&self, args: &[&str], meanwhile: impl FnOnce()) -> (bool, String) {
        let lock = cadet_registry::lock_project(&self.path("home"), "work", |_| {}).unwrap();
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_cadet"))
            .env("CADET_HOME", self.path("home"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CADET_PROJECT")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut log = String::new();
        std::io::BufRead::read_line(&mut stderr, &mut log).unwrap();
        assert!(log.contains("waiting up to"), "{log}");
        meanwhile();
        drop(lock);
        std::io::Read::read_to_string(&mut stderr, &mut log).unwrap();
        (child.wait().unwrap().success(), log)
    }

    fn editor(&self, then: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let editor = self.path("editor.sh");
        std::fs::write(
            &editor,
            format!("#!/bin/sh\nprintf 'typed\\n' >> \"$1\"\n{then}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
        editor
    }

    fn rewrite_path(&self, from: &str, to: &str) {
        let edited = self
            .registry()
            .replace(&self.folder(from), &self.folder(to));
        std::fs::write(self.path("home/config.toml"), edited).unwrap();
    }
}

fn files(folder: &Path) -> Vec<(String, String)> {
    let mut files: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read_to_string(&path).unwrap())
        })
        .collect();
    files.sort();
    files
}

#[test]
fn undo_in_a_new_folder_never_restores_the_old_folders_text() {
    let m = Machine::new();
    m.ok(&["add", "note"]);
    m.ok(&["set", "1", "body=old folder"]);
    let old_repo = m.path("home/repos/work.git");
    let old_history = m.history(&old_repo);
    m.move_to("new");
    m.refused(&["undo"], "earlier history is kept in");

    m.ok(&["add", "note"]);
    let added = m.note("new");
    m.refused(&["undo"], "earlier history is kept in");
    assert_eq!(m.note("new"), added);
    m.ok(&["set", "note", "body=new folder"]);
    m.ok(&["undo"]);
    assert_eq!(m.note("new"), added);
    assert_eq!(m.history(&old_repo), old_history);

    m.move_back_to("old");
    m.ok(&["undo"]);
    assert!(!m.note("old").contains("old folder"));
}

#[test]
fn undo_does_not_cross_folders_after_a_project_is_forgotten_and_added_again() {
    let m = Machine::new();
    m.ok(&["add", "note"]);
    m.ok(&["set", "1", "body=old folder"]);
    m.ok(&["project", "rm", "work"]);
    m.move_to("new");
    std::fs::write(m.path("new/note.md"), "unrelated\n").unwrap();
    m.refused(&["undo"], "earlier history is kept in");
    assert_eq!(m.note("new"), "unrelated\n");
}

#[test]
fn history_from_before_folders_were_recorded_is_kept_but_not_replayed() {
    let m = Machine::new();
    m.ok(&["add", "note"]);
    m.ok(&["set", "1", "body=before the upgrade"]);
    let repo = m.path("home/repos/work.git");
    std::fs::remove_file(repo.join("cadet-source")).unwrap();
    let history = m.history(&repo);

    m.refused(&["undo"], "earlier history is kept in");
    m.ok(&["set", "1", "body=first"]);
    let first = m.note("old");
    m.ok(&["set", "1", "body=second"]);
    m.ok(&["undo"]);
    assert_eq!(m.note("old"), first);
    assert_eq!(m.history(&repo), history);
}

#[test]
fn the_first_write_to_an_unrecorded_note_can_be_undone() {
    for args in [
        &["set", "2", "body=changed"][..],
        &["set", "2", "title=changed"],
        &["mv", "2", "doing"],
        &["done", "2", "3"],
        &["depends", "add", "2", "3"],
        &["edit", "2"],
        &["rm", "2"],
        &["rm", "2", "3"],
        &["project", "state", "rename", "todo", "later", "work"],
    ] {
        for edited_first in [true, false] {
            let m = Machine::new();
            for title in ["alpha", "beta", "gamma"] {
                m.ok(&["add", title]);
                let key = m.ok(&["ls"]).lines().count().to_string();
                m.ok(&["set", &key, "body=text\n\n  kept exactly  "]);
            }
            std::fs::write(m.path("old/mine.md"), "not a task\n").unwrap();
            std::fs::remove_file(m.path("home/repos/work.git/cadet-source")).unwrap();
            if edited_first {
                m.ok(&["set", "1", "body=alpha changed"]);
            }
            let notes = || {
                let mut notes = files(&m.path("old"));
                notes.retain(|(name, _)| name.ends_with(".md"));
                notes
            };
            let before = notes();
            let uids = m.uids();
            let editor = m.editor("");

            m.cadet()
                .args(args)
                .env("EDITOR", &editor)
                .env("VISUAL", &editor)
                .assert()
                .success();
            assert_ne!(notes(), before, "{args:?}");
            // Renaming a state rewrites every task, so no other task file is unrelated to it.
            let unrelated: &[&str] = match args[0] {
                "project" => &["mine.md"],
                _ => &["mine.md", "alpha.md"],
            };
            let by_hand = |notes: Vec<(String, String)>| -> Vec<(String, String)> {
                notes
                    .into_iter()
                    .map(|(name, text)| match unrelated.contains(&name.as_str()) {
                        true => (name, format!("{text}by hand  \r\n")),
                        false => (name, text),
                    })
                    .collect()
            };
            for name in unrelated {
                let path = m.path("old").join(name);
                let text = std::fs::read_to_string(&path).unwrap();
                std::fs::write(&path, format!("{text}by hand  \r\n")).unwrap();
            }

            m.ok(&["undo"]);
            let restored = by_hand(before);
            assert_eq!(notes(), restored, "{args:?}, edited first: {edited_first}");
            assert_eq!(m.uids(), uids, "{args:?}, edited first: {edited_first}");

            if edited_first {
                m.ok(&["undo"]);
                assert!(!m.ok(&["show", "1"]).contains("alpha changed"));
                let others = |mut notes: Vec<(String, String)>| {
                    notes.retain(|(name, _)| name != "alpha.md");
                    notes
                };
                assert_eq!(others(notes()), others(restored), "{args:?}");
            } else {
                m.refused(&["undo"], "earlier history is kept in");
                assert_eq!(notes(), restored, "{args:?}");
            }
        }
    }
}

#[test]
fn undo_follows_the_folder_a_linked_project_path_points_at() {
    let m = Machine::new();
    let link = m.path("link");
    let point_at = |name: &str| {
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(m.path(name), &link).unwrap();
    };
    m.move_to("new");
    m.ok(&["add", "note"]);
    m.move_back_to("old");
    m.ok(&["project", "rm", "work"]);
    point_at("old");
    m.move_back_to("link");
    m.ok(&["add", "note"]);
    let added = m.note("old");
    m.ok(&["set", "note", "body=old folder"]);
    let (old, new) = (m.note("old"), m.note("new"));

    point_at("new");
    m.refused(&["undo"], "nothing to undo");
    assert_eq!((m.note("old"), m.note("new")), (old, new.clone()));
    assert_eq!(m.ok(&["ls"]).lines().count(), 1);

    point_at("old");
    m.ok(&["undo"]);
    assert_eq!((m.note("old"), m.note("new")), (added, new));
}

#[test]
fn an_edit_is_not_recorded_when_the_folder_link_moved_meanwhile() {
    let m = Machine::new();
    m.move_to("new");
    m.ok(&["add", "note"]);
    let new = m.note("new");
    let link = m.path("link");
    std::os::unix::fs::symlink(m.path("old"), &link).unwrap();
    m.ok(&["project", "rm", "work"]);
    m.move_back_to("link");
    m.ok(&["add", "note"]);
    let editor = m.editor(&format!(
        "ln -sfn '{}' '{}'",
        m.folder("new"),
        m.folder("link")
    ));
    let out = m
        .cadet()
        .args(["edit", "note"])
        .env("EDITOR", &editor)
        .output()
        .unwrap();
    let log = String::from_utf8(out.stderr).unwrap();
    assert!(m.note("old").contains("typed"), "{log}");
    assert_eq!(m.note("new"), new);
    m.refused(&["undo"], "nothing to undo");
    assert_eq!(m.note("new"), new);
}

#[test]
fn a_new_folder_at_the_same_path_does_not_get_the_old_ones_history() {
    for registered_again in [true, false] {
        let m = Machine::new();
        m.ok(&["add", "note"]);
        m.ok(&["set", "note", "body=first folder"]);
        let first = m.note("old");
        let repo = m.path("home/repos/work.git");
        let history = m.history(&repo);

        std::fs::rename(m.path("old"), m.path("retired")).unwrap();
        if registered_again {
            m.ok(&["project", "rm", "work"]);
            m.move_to("old");
        } else {
            std::fs::create_dir(m.path("old")).unwrap();
            let config = m.path("retired/project.toml");
            std::fs::copy(config, m.path("old/project.toml")).unwrap();
        }
        std::fs::write(m.path("old/note.md"), &first).unwrap();
        m.refused(&["undo"], "earlier history is kept in");
        assert_eq!(m.note("old"), first);
        m.ok(&["set", "note", "body=second folder"]);
        m.ok(&["undo"]);
        assert_eq!(m.note("old"), first);
        assert_eq!(m.history(&repo), history);

        std::fs::rename(m.path("old"), m.path("second")).unwrap();
        std::fs::rename(m.path("retired"), m.path("old")).unwrap();
        m.ok(&["undo"]);
        assert!(!m.note("old").contains("first folder"));
    }
}

// Runs undo with a `git` that misbehaves when it is asked to write files to the project folder.
fn undo_with_broken_git(m: &Machine, on_write: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let bin = m.path("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|folder| folder.join("git"))
        .find(|git| git.is_file())
        .unwrap();
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *checkout-index*--force*) {on_write} ;; esac\n\
         exec '{}' \"$@\"\n",
        real.display()
    );
    std::fs::write(bin.join("git"), script).unwrap();
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(bin.join("git"), mode).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let out = m.cadet().arg("undo").env("PATH", path).output().unwrap();
    assert!(!out.status.success());
    String::from_utf8(out.stderr).unwrap()
}

#[test]
fn a_failed_undo_puts_the_files_back_or_says_that_it_could_not() {
    let m = Machine::new();
    for title in ["alpha", "beta"] {
        m.ok(&["add", title]);
    }
    m.ok(&["rm", "1", "2"]);
    m.ok(&["undo"]);
    m.ok(&["set", "2", "body=changed"]);
    let repo = m.path("home/repos/work.git");
    let (before, history) = (files(&m.path("old")), m.history(&repo));
    let beta = m.path("old/beta.md");

    let once = m.path("failed-once");
    let log = undo_with_broken_git(
        &m,
        &format!(
            "if [ ! -e '{0}' ]; then : > '{0}'; rm '{1}'; echo broken >&2; exit 1; fi",
            once.display(),
            beta.display()
        ),
    );
    assert!(log.contains("broken"), "{log}");
    assert!(!log.contains("could not be put back"), "{log}");
    assert_eq!(files(&m.path("old")), before);
    assert_eq!(m.history(&repo), history);

    let log = undo_with_broken_git(
        &m,
        &format!("rm -f '{}'; echo broken >&2; exit 1", beta.display()),
    );
    assert!(log.contains("could not be put back"), "{log}");
    assert_eq!(m.history(&repo), history);
    let kept = history.split_whitespace().next().unwrap();
    assert!(log.contains(kept), "{log}");
}

#[test]
fn undo_works_from_a_folder_inside_the_project() {
    for args in [&["set", "1", "body=changed"][..], &["rm", "1"]] {
        let m = Machine::new();
        m.ok(&["add", "note"]);
        let inside = m.path("old/attachments");
        std::fs::create_dir(&inside).unwrap();
        let before = m.note("old");
        m.cadet().args(args).current_dir(&inside).assert().success();
        m.cadet()
            .arg("undo")
            .current_dir(&inside)
            .assert()
            .success();
        assert_eq!(m.note("old"), before, "{args:?}");
    }
}

#[test]
fn notes_already_in_a_newly_chosen_folder_survive_undo() {
    let m = Machine::new();
    m.ok(&["add", "old"]);
    m.move_to("new");
    for name in ["one", "two"] {
        let note = format!(
            "---\nuid: {}\nkey: WORK-{}\ntitle: {name}\nstate: todo\n---\n\n{name}\n",
            cadet_core::TaskUid::generate().as_str(),
            name.len() + usize::from(name == "two") + 7
        );
        std::fs::write(m.path("new").join(format!("{name}.md")), note).unwrap();
    }
    let before = files(&m.path("new"));
    m.ok(&["set", "10", "body=changed"]);
    let once = files(&m.path("new"));
    m.ok(&["set", "11", "body=changed"]);
    m.ok(&["undo"]);
    assert_eq!(files(&m.path("new")), once);
    m.ok(&["undo"]);
    assert_eq!(files(&m.path("new")), before);
}

#[test]
fn a_queued_command_stops_when_its_project_moves() {
    let m = Machine::new();
    m.ok(&["add", "note"]);
    std::fs::create_dir(m.path("new")).unwrap();
    std::fs::copy(m.path("old/project.toml"), m.path("new/project.toml")).unwrap();
    let before = files(&m.path("old"));
    for args in [
        &["add", "late"][..],
        &["set", "1", "body=late"],
        &["rm", "1"],
        &["project", "state", "add", "late", "work"],
        &["project", "rm", "work"],
        &["project", "add", "work", "--path", "elsewhere"],
    ] {
        let (succeeded, log) = m.queued(args, || m.rewrite_path("old", "new"));
        assert!(!succeeded, "{args:?}: {log}");
        assert!(
            log.contains("moved or removed by another command"),
            "{args:?}: {log}"
        );
        assert_eq!(files(&m.path("old")), before, "{args:?}");
        assert_eq!(files(&m.path("new")).len(), 1, "{args:?}");
        assert!(m.registry().contains(&m.folder("new")), "{args:?}");
        m.rewrite_path("new", "old");
    }
}

#[test]
fn a_queued_command_runs_when_only_unrelated_settings_changed() {
    let m = Machine::new();
    let (succeeded, log) = m.queued(&["add", "note"], || {
        m.ok(&["project", "dirs", "work", "--add", &m.folder("code")]);
    });
    assert!(succeeded, "{log}");
    assert!(m.registry().contains(&m.folder("code")));
}

#[test]
fn an_edit_is_not_recorded_against_a_project_that_moved_meanwhile() {
    let m = Machine::new();
    m.ok(&["add", "note"]);
    let history = m.history(&m.path("home/repos/work.git"));
    let editor = m.editor(&format!(
        "exec '{}' project add work --path '{}'",
        env!("CARGO_BIN_EXE_cadet"),
        m.folder("new")
    ));

    m.cadet()
        .args(["edit", "1"])
        .env("EDITOR", &editor)
        .env("VISUAL", &editor)
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("moved or removed by another command")
                .and(predicate::str::contains("your edit is saved in")),
        );
    assert!(m.note("old").ends_with("typed\n"));
    assert_eq!(m.history(&m.path("home/repos/work.git")), history);
    assert_eq!(files(&m.path("new")).len(), 1);
}

#[test]
fn projects_registered_at_the_same_time_are_all_kept() {
    let m = Machine::new();
    std::thread::scope(|scope| {
        for n in 0..8 {
            let m = &m;
            scope.spawn(move || {
                let id = format!("p{n}");
                m.ok(&["project", "add", &id, "--path", &m.folder(&id)]);
            });
        }
    });
    let listed = m.ok(&["project", "ls"]);
    for n in 0..8 {
        assert!(listed.contains(&format!("p{n} ")), "{listed}");
    }
}
