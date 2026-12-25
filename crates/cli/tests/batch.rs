#![cfg(unix)]

mod shared;

use shared::last_change;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

// Four tasks, of which `Stuck` lies in a folder that cannot be written to.
struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let m = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        let tasks = m.path("tasks").display().to_string();
        m.ok(&["project", "add", "work", "--path", &tasks, "--prefix", "T"]);
        for title in ["First", "Stuck", "Third", "Last"] {
            m.ok(&["add", title]);
        }
        std::fs::create_dir(m.path("tasks/locked")).unwrap();
        std::fs::rename(m.path("tasks/stuck.md"), m.path("tasks/locked/stuck.md")).unwrap();
        for key in ["T-1", "T-2", "T-3"] {
            m.ok(&["mv", key, "doing"]);
        }
        m.ok(&["set", "T-4", "body=unrelated"]);
        m.lock(0o555);
        m
    }

    fn lock(&self, mode: u32) {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(self.path("tasks/locked"), mode).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cadet"))
            .env("CADET_HOME", self.path("home"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CADET_PROJECT")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {log}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn undo(&self) -> String {
        self.ok(&["undo", "--op", &last_change(&self.run(&["undo"]))])
    }

    fn files(&self) -> BTreeMap<PathBuf, String> {
        [self.path("tasks"), self.path("tasks/locked")]
            .iter()
            .flat_map(|folder| std::fs::read_dir(folder).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "md"))
            .map(|path| (path.clone(), std::fs::read_to_string(path).unwrap()))
            .collect()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.lock(0o755);
    }
}

#[test]
fn undo_after_a_batch_that_stopped_halfway_reverts_what_it_did() {
    for (args, printed, did) in [
        (&["rm", "T-1", "T-2", "T-3"][..], "T-1 removed\n", "removed"),
        (&["done", "T-1", "T-2", "T-3"], "T-1 done\n", "done"),
        (
            &["project", "state", "rm", "doing", "--move-to", "todo"],
            "",
            "moved",
        ),
        (
            &["project", "state", "rename", "doing", "started"],
            "",
            "moved",
        ),
    ] {
        let m = Machine::new();
        let before = m.files();

        let out = m.run(args);
        let log = String::from_utf8(out.stderr).unwrap();
        assert!(!out.status.success(), "{args:?}: {log}");
        assert_eq!(String::from_utf8(out.stdout).unwrap(), printed, "{args:?}");
        let told = format!("— {did}: T-1; not {did}: T-2, T-3");
        assert!(log.contains(&told), "{args:?}: {log}");
        assert_ne!(m.files(), before, "{args:?}");

        assert_eq!(m.undo(), "reverted\n");
        assert_eq!(m.files(), before, "{args:?}");
    }
}

#[test]
fn a_batch_that_fails_at_once_leaves_undo_where_it_was() {
    let m = Machine::new();
    let before = m.files();
    let out = m.run(&["rm", "T-2", "T-1"]);
    assert!(!out.status.success());
    assert_eq!(m.files(), before);

    m.undo();
    let last = std::fs::read_to_string(m.path("tasks/last.md")).unwrap();
    assert!(!last.contains("unrelated"), "{last}");
    assert!(m.path("tasks/first.md").exists());
}
