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

#[cfg(unix)]
#[test]
fn an_edit_is_not_recorded_against_a_project_that_moved_meanwhile() {
    use std::os::unix::fs::PermissionsExt;
    let m = Machine::new();
    m.ok(&["add", "note"]);
    let history = m.history(&m.path("home/repos/work.git"));
    let editor = m.path("editor.sh");
    std::fs::write(
        &editor,
        format!(
            "#!/bin/sh\nprintf 'typed\\n' >> \"$1\"\nexec '{}' project add work --path '{}'\n",
            env!("CARGO_BIN_EXE_cadet"),
            m.folder("new")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();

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
