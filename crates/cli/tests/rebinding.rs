#![cfg(unix)]

mod shared;

use assert_cmd::Command;
use predicates::prelude::*;
use shared::last_change;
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

    fn undo(&self) {
        self.ok(&["undo", "--op", &self.last_change()]);
    }

    fn last_change(&self) -> String {
        last_change(&self.cadet().arg("undo").output().unwrap())
    }

    fn undo_by_force(&self) {
        self.refused(&["undo"], "--force");
        self.ok(&["undo", "--force", "--op", &self.last_change()]);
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

// The text `cadet edit` kept, from the file its error names.
fn draft_named_in(log: &str) -> String {
    let (_, path) = log.split_once("your edit is saved in ").unwrap();
    std::fs::read_to_string(path.lines().next().unwrap()).unwrap()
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

#[cfg(target_os = "macos")]
fn files_under(folder: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(folder)
        .unwrap()
        .flat_map(|entry| {
            let path = entry.unwrap().path();
            match path.is_dir() {
                true => files_under(&path),
                false => vec![path],
            }
        })
        .collect();
    found.sort();
    found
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
    m.undo();
    assert_eq!(m.note("new"), added);
    assert_eq!(m.history(&old_repo), old_history);

    m.move_back_to("old");
    m.undo();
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
    m.undo();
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

            match args[0] {
                "project" => m.undo_by_force(),
                _ => m.undo(),
            }
            let restored = by_hand(before);
            assert_eq!(notes(), restored, "{args:?}, edited first: {edited_first}");
            assert_eq!(m.uids(), uids, "{args:?}, edited first: {edited_first}");

            if edited_first {
                m.undo_by_force();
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
    m.undo();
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
    let old = m.note("old");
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
    assert!(draft_named_in(&log).ends_with("typed\n"), "{log}");
    assert_eq!((m.note("old"), m.note("new")), (old, new.clone()));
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
        m.undo();
        assert_eq!(m.note("old"), first);
        assert_eq!(m.history(&repo), history);

        std::fs::rename(m.path("old"), m.path("second")).unwrap();
        std::fs::rename(m.path("retired"), m.path("old")).unwrap();
        m.undo();
        assert!(!m.note("old").contains("first folder"));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_folder_without_a_creation_time_is_written_to_but_never_recorded() {
    use std::os::macos::fs::FileTimesExt;
    let m = Machine::new();
    m.ok(&["add", "note"]);
    m.ok(&["set", "1", "body=recorded"]);
    let created = std::fs::metadata(m.path("old")).unwrap().created().unwrap();
    let set_created = |name: &str, time| {
        let times = std::fs::FileTimes::new().set_created(time);
        let folder = std::fs::File::open(m.path(name)).unwrap();
        folder.set_times(times).unwrap();
    };
    let repos = || {
        let mut files = files_under(&m.path("home/repos"));
        files.retain(|path| !path.ends_with("cadet-pending"));
        files
    };
    let unrecorded = |args: &[&str]| {
        let reason = predicate::str::contains("reports no creation time");
        let saved = predicate::str::contains("change saved, but");
        m.cadet()
            .args(args)
            .assert()
            .success()
            .stderr(reason.and(saved));
    };

    set_created("old", std::time::UNIX_EPOCH);
    let before = repos();
    unrecorded(&["set", "1", "body=unrecorded"]);
    let note = m.note("old");
    assert!(note.contains("unrecorded"));
    m.refused(&["undo"], "reports no creation time");
    assert_eq!(m.note("old"), note);
    assert_eq!(repos(), before);

    set_created("old", created);
    m.refused(&["undo"], "was not recorded");
    m.undo_by_force();
    assert!(!m.note("old").contains("recorded"));

    m.ok(&["project", "add", "fresh", "--path", &m.folder("fresh")]);
    set_created("fresh", std::time::UNIX_EPOCH);
    unrecorded(&["add", "note", "--project", "fresh"]);
    m.refused(&["undo", "--project", "fresh"], "reports no creation time");
    assert!(m.path("fresh/note.md").exists());
    assert!(!m.path("home/repos/fresh.git").exists());
}

#[test]
fn a_link_moved_while_git_runs_stops_the_undo_and_the_recording() {
    let m = Machine::new();
    m.move_to("new");
    m.ok(&["add", "note"]);
    let link = m.path("link");
    std::os::unix::fs::symlink(m.path("old"), &link).unwrap();
    m.ok(&["project", "rm", "work"]);
    m.move_back_to("link");
    m.ok(&["add", "note"]);
    m.ok(&["set", "note", "body=changed"]);
    let notes = || (m.note("old"), m.note("new"));
    let histories = || {
        let mut repos: Vec<_> = std::fs::read_dir(m.path("home/repos/by-source"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .chain([m.path("home/repos/work.git")])
            .collect();
        repos.sort();
        let read: Vec<_> = repos.iter().map(|repo| m.history(repo)).collect();
        read
    };
    let (before, recorded) = (notes(), histories());
    let point_at = |name: &str| format!("ln -sfn '{}' '{}'", m.folder(name), m.folder("link"));

    let undo = with_git(
        &m,
        &["undo", "--op", &m.last_change()],
        "*cat-file*--batch*",
        &point_at("new"),
    );
    let log = String::from_utf8(undo.stderr).unwrap();
    assert!(!undo.status.success());
    assert!(log.contains("cannot confirm that"), "{log}");
    assert_eq!((notes(), histories()), (before.clone(), recorded.clone()));

    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(m.path("old"), &link).unwrap();
    let args = ["set", "note", "body=again"];
    let set = with_git(&m, &args, "*hash-object*commit*", &point_at("new"));
    let log = String::from_utf8(set.stderr).unwrap();
    assert!(set.status.success(), "{log}");
    assert!(log.contains("cannot confirm that"), "{log}");
    assert_eq!(notes().1, before.1);
    assert!(notes().0.contains("again"));
    assert_eq!(histories(), recorded);
}

const THEIRS: [&str; 4] = ["theirs 1", "theirs 2", "theirs 3", "theirs 4"];

// A project reached through a link, and another folder the link may point at. That folder has
// more notes, so some of its keys are free here and its notes would show up in a mixed list.
fn linked() -> Machine {
    let m = Machine::new();
    m.move_to("new");
    for title in THEIRS {
        m.ok(&["add", title]);
    }
    point_at(&m, "old");
    m.ok(&["project", "rm", "work"]);
    m.move_back_to("link");
    m.ok(&["add", "first"]);
    m.ok(&["add", "second"]);
    m
}

fn point_at(m: &Machine, name: &str) {
    let _ = std::fs::remove_file(m.path("link"));
    std::os::unix::fs::symlink(m.path(name), m.path("link")).unwrap();
}

fn listed(m: &Machine) -> Vec<(String, String)> {
    let listed: serde_json::Value =
        serde_json::from_str(&m.ok(&["ls", "--all", "--json"])).unwrap();
    let text = |task: &serde_json::Value, name: &str| task[name].as_str().unwrap().to_owned();
    let mut tasks: Vec<_> = listed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| (text(task, "title"), text(task, "uid")))
        .collect();
    tasks.sort();
    tasks
}

fn histories(m: &Machine) -> Vec<String> {
    let mut repos: Vec<_> = std::fs::read_dir(m.path("home/repos/by-source"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .chain([m.path("home/repos/work.git")])
        .collect();
    repos.sort();
    repos.iter().map(|repo| m.history(repo)).collect()
}

#[test]
fn an_undo_whose_link_moves_late_still_lists_the_folder_it_changed() {
    for args in [
        &["set", "first", "title=changed"][..],
        &["add", "third"],
        &["rm", "first"],
    ] {
        for returns_at_once in [true, false] {
            let m = linked();
            let (notes, tasks) = (files(&m.path("old")), listed(&m));
            let recorded = histories(&m);
            let theirs = files(&m.path("new"));
            m.ok(args);
            assert_ne!(listed(&m), tasks, "{args:?}");

            let link = format!("ln -sfn '{}' '{}'", m.folder("new"), m.folder("link"));
            let undo = with_git(
                &m,
                &["undo", "--op", &m.last_change()],
                "*update-ref*undo*",
                &link,
            );
            let log = String::from_utf8(undo.stderr).unwrap();
            assert!(undo.status.success(), "{args:?}: {log}");
            assert_eq!(undo.stdout, b"reverted\n");
            assert_eq!(files(&m.path("old")), notes, "{args:?}");
            assert_eq!(files(&m.path("new")), theirs, "{args:?}");
            assert_eq!(histories(&m), recorded, "{args:?}");

            if !returns_at_once {
                let titles: Vec<_> = listed(&m).into_iter().map(|(title, _)| title).collect();
                assert_eq!(titles, THEIRS, "{args:?}");
            }
            point_at(&m, "old");
            assert_eq!(listed(&m), tasks, "{args:?}");
            assert_eq!(files(&m.path("old")), notes, "{args:?}");
        }
    }
}

#[test]
fn an_undo_whose_folder_is_replaced_late_caches_neither_folder() {
    let m = linked();
    let (notes, tasks) = (files(&m.path("old")), listed(&m));
    let theirs = files(&m.path("new"));
    m.ok(&["add", "third"]);
    let swap = |from: &str, to: &str| format!("mv '{}' '{}'", m.folder(from), m.folder(to));
    let undo = with_git(
        &m,
        &["undo", "--op", &m.last_change()],
        "*update-ref*undo*",
        &format!("{}; {}", swap("old", "aside"), swap("new", "old")),
    );
    let log = String::from_utf8(undo.stderr).unwrap();
    assert!(undo.status.success(), "{log}");
    assert!(log.contains("so its cached tasks were cleared"), "{log}");
    assert_eq!(files(&m.path("aside")), notes);
    assert_eq!(files(&m.path("old")), theirs);

    std::fs::rename(m.path("old"), m.path("new")).unwrap();
    std::fs::rename(m.path("aside"), m.path("old")).unwrap();
    assert_eq!(listed(&m), tasks);
}

#[test]
fn a_failed_undo_puts_files_back_only_in_its_own_folder() {
    let m = linked();
    m.ok(&["rm", "first"]);
    let (notes, recorded) = (files(&m.path("old")), histories(&m));
    let theirs = files(&m.path("new"));
    let swap = |from: &str, to: &str| format!("mv '{}' '{}'", m.folder(from), m.folder(to));
    let log = undo_with_broken_git(
        &m,
        &format!(
            "{}; {}; echo broken >&2; exit 1",
            swap("old", "aside"),
            swap("new", "old")
        ),
    );
    assert!(log.contains("broken"), "{log}");
    assert!(!log.contains("could not be put back"), "{log}");
    assert_eq!(files(&m.path("aside")), notes);
    assert_eq!(files(&m.path("old")), theirs);
    assert_eq!(histories(&m), recorded);
}

#[test]
fn an_undo_that_cannot_refresh_the_list_still_succeeds() {
    for replaced in [false, true] {
        let m = linked();
        let (notes, tasks, recorded) = (files(&m.path("old")), listed(&m), histories(&m));
        m.ok(&["add", "third"]);
        let index = rusqlite::Connection::open(m.path("home/index.db")).unwrap();
        let [ready, go] = ["ready", "go"].map(|name| m.path(name));
        let swap = format!(
            "mv '{0}' '{1}'; mkdir '{0}'",
            m.folder("old"),
            m.folder("aside")
        );
        let then = format!(
            "{}; : > '{}'; while [ ! -e '{}' ]; do sleep 0.02; done",
            if replaced { swap.as_str() } else { ":" },
            ready.display(),
            go.display()
        );
        let undo = std::thread::scope(|scope| {
            let undo = scope.spawn(|| {
                with_git(
                    &m,
                    &["undo", "--op", &m.last_change()],
                    "*update-ref*undo*",
                    &then,
                )
            });
            while !ready.exists() && !undo.is_finished() {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let stuck = index.execute_batch(
                "CREATE TRIGGER stuck BEFORE DELETE ON entries
                 BEGIN SELECT RAISE(ABORT, 'the index is stuck'); END",
            );
            std::fs::write(&go, "").unwrap();
            stuck.unwrap();
            undo.join().unwrap()
        });
        let log = String::from_utf8(undo.stderr).unwrap();
        assert!(undo.status.success(), "{log}");
        assert_eq!(undo.stdout, b"reverted\n");
        assert!(log.contains("the undo is done, but"), "{log}");
        assert!(log.contains("the index is stuck"), "{log}");
        assert!(!log.contains("were cleared"), "{log}");
        if replaced {
            std::fs::remove_dir(m.path("old")).unwrap();
            std::fs::rename(m.path("aside"), m.path("old")).unwrap();
        }
        assert_eq!(files(&m.path("old")), notes);
        assert_eq!(histories(&m), recorded);

        index.execute_batch("DROP TRIGGER stuck").unwrap();
        let left: Vec<_> = listed(&m)
            .into_iter()
            .filter(|task| tasks.contains(task))
            .collect();
        assert_eq!(left, tasks);
    }
}

#[test]
fn an_edit_stops_when_the_link_moved_and_another_command_ran_meanwhile() {
    let m = linked();
    let tasks = listed(&m);
    let recorded = histories(&m);
    let editor = m.editor(&format!(
        "ln -sfn '{}' '{}'; exec '{}' ls",
        m.folder("new"),
        m.folder("link"),
        env!("CARGO_BIN_EXE_cadet"),
    ));
    let before = files(&m.path("old"));
    let out = m
        .cadet()
        .args(["edit", "first"])
        .env("EDITOR", &editor)
        .env("VISUAL", &editor)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "moved or removed by another command",
        ));
    let log = String::from_utf8_lossy(&out.get_output().stderr);
    assert!(draft_named_in(&log).ends_with("typed\n"));
    assert_eq!(files(&m.path("old")), before);
    assert_eq!(histories(&m), recorded);
    let titles: Vec<_> = listed(&m).into_iter().map(|(title, _)| title).collect();
    assert_eq!(titles, THEIRS);
    point_at(&m, "old");
    assert_eq!(listed(&m), tasks);
}

#[test]
fn a_write_whose_link_moves_while_git_runs_lists_the_folder_it_changed() {
    let m = linked();
    let tasks = listed(&m);
    let theirs = files(&m.path("new"));
    let link = format!("ln -sfn '{}' '{}'", m.folder("new"), m.folder("link"));
    let set = with_git(&m, &["rm", "first"], "*hash-object*commit*", &link);
    assert!(set.status.success());
    assert_eq!(files(&m.path("new")), theirs);
    point_at(&m, "old");
    assert_eq!(listed(&m), tasks[1..]);
}

// Runs undo with a `git` that fails once the files are restored, at the step that ends the undo.
fn undo_with_broken_git(m: &Machine, on_write: &str) -> String {
    let out = with_git(
        m,
        &["undo", "--op", &m.last_change()],
        "*update-ref*undo*",
        on_write,
    );
    assert!(!out.status.success());
    String::from_utf8(out.stderr).unwrap()
}

// Runs a command with a `git` that first does `then` when its arguments match `when`.
fn with_git(m: &Machine, args: &[&str], when: &str, then: &str) -> std::process::Output {
    use std::os::unix::fs::PermissionsExt;
    let bin = m.path("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|folder| folder.join("git"))
        .find(|git| git.is_file())
        .unwrap();
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in {when}) {then} ;; esac\n\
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
    m.cadet().args(args).env("PATH", path).output().unwrap()
}

#[test]
fn a_failed_undo_puts_the_files_back_or_says_that_it_could_not() {
    let m = Machine::new();
    for title in ["alpha", "beta"] {
        m.ok(&["add", title]);
    }
    m.ok(&["rm", "1", "2"]);
    m.undo();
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

    let read_only = format!("chmod 555 '{}'; echo broken >&2; exit 1", m.folder("old"));
    let log = undo_with_broken_git(&m, &read_only);
    let writable = std::fs::write(m.path("old/probe"), "").is_ok();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(m.path("old"), mode).unwrap();
    if writable {
        return;
    }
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
        let op = m.last_change();
        m.cadet()
            .args(["undo", "--op", &op])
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
    m.undo();
    assert_eq!(files(&m.path("new")), once);
    m.undo();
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
fn a_queued_command_stops_when_a_link_above_its_database_moves() {
    let m = Machine::new();
    m.ok(&["project", "rm", "work"]);
    let path = m.folder("link/work.db");
    for (folder, prefix) in [("other", "TWO"), ("mine", "ONE")] {
        std::fs::create_dir(m.path(folder)).unwrap();
        point_at(&m, folder);
        let backend = ["--backend", "local-db", "--path", &path];
        m.ok(&[
            &["project", "add", "work", "--prefix", prefix][..],
            &backend,
        ]
        .concat());
        m.ok(&["add", "note"]);
        m.ok(&["project", "rm", "work"]);
    }
    let config = format!("[projects.work]\nbackend = \"local-db\"\npath = '{path}'\n");
    std::fs::write(m.path("home/config.toml"), config).unwrap();
    let read = |folder: &str| std::fs::read(m.path(folder).join("work.db")).unwrap();
    let before = [read("mine"), read("other")];

    let args = ["add", "late", "--project", "work"];
    let (succeeded, log) = m.queued(&args, || point_at(&m, "other"));
    assert!(!succeeded, "{args:?}: {log}");
    assert!(log.contains("moved or removed by another command"), "{log}");
    assert_eq!([read("mine"), read("other")], before);

    for (folder, key) in [("other", "TWO-1"), ("mine", "ONE-1")] {
        point_at(&m, folder);
        assert!(m.ok(&["ls", "--project", "work"]).contains(key), "{folder}");
    }
}

#[test]
fn a_queued_command_stops_when_another_directory_takes_the_place_of_its_config() {
    for args in [&["add", "late"][..], &["project", "state", "add", "late"]] {
        let m = Machine::new();
        m.ok(&["project", "rm", "work"]);
        for folder in ["mine", "other"] {
            std::fs::create_dir(m.path(folder)).unwrap();
            std::os::unix::fs::symlink(m.path("data.db"), m.path(folder).join("work.db")).unwrap();
        }
        let path = m.folder("mine/work.db");
        let backend = ["--backend", "local-db", "--path", &path];
        m.ok(&[&["project", "add", "work", "--prefix", "ONE"][..], &backend].concat());
        m.ok(&["add", "note"]);
        let ours = std::fs::read_to_string(m.path("mine/work.toml")).unwrap();
        let theirs = ours.replace("ONE", "TWO");
        std::fs::write(m.path("other/work.toml"), &theirs).unwrap();
        let before = std::fs::read(m.path("data.db")).unwrap();
        let swap = |from: &str, to: &str| std::fs::rename(m.path(from), m.path(to)).unwrap();

        let (succeeded, log) = m.queued(args, || {
            swap("mine", "aside");
            swap("other", "mine");
        });
        assert!(!succeeded, "{args:?}: {log}");
        assert!(log.contains("moved or removed by another command"), "{log}");
        assert_eq!(std::fs::read(m.path("data.db")).unwrap(), before);
        let config = |folder: &str| std::fs::read_to_string(m.path(folder)).unwrap();
        assert_eq!(
            [config("aside/work.toml"), config("mine/work.toml")],
            [ours, theirs]
        );

        swap("mine", "other");
        swap("aside", "mine");
        assert!(m.ok(&["ls"]).contains("ONE-1"));
        m.ok(args);
    }
}

#[test]
fn a_queued_registration_stops_when_its_path_leads_elsewhere() {
    for (backend, name) in [("markdown", "link/tasks"), ("local-db", "link/work.db")] {
        let m = Machine::new();
        m.ok(&["project", "rm", "work"]);
        for folder in ["mine", "other"] {
            std::fs::create_dir(m.path(folder)).unwrap();
        }
        point_at(&m, "mine");
        let path = m.folder(name);
        let args = [
            "project",
            "add",
            "work",
            "--backend",
            backend,
            "--path",
            &path,
        ];
        let (succeeded, log) = m.queued(&args, || point_at(&m, "other"));
        assert!(!succeeded, "{backend}: {log}");
        assert!(log.contains("was pointed elsewhere"), "{backend}: {log}");
        assert!(files(&m.path("mine")).is_empty() && files(&m.path("other")).is_empty());
        assert!(!m.registry().contains("projects.work"), "{backend}");
        m.ok(&args);
        m.ok(&["add", "note"]);
        assert!(files(&m.path("mine")).is_empty());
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

    let before = m.note("old");
    let out = m
        .cadet()
        .args(["edit", "1"])
        .env("EDITOR", &editor)
        .env("VISUAL", &editor)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "moved or removed by another command",
        ));
    let log = String::from_utf8_lossy(&out.get_output().stderr);
    assert!(draft_named_in(&log).ends_with("typed\n"));
    assert_eq!(m.note("old"), before);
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
