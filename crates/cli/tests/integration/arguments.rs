use crate::shared;

use assert_cmd::Command;
use std::path::PathBuf;

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn each(check: impl Fn(&Machine)) {
        for backend in ["markdown", "local-db"] {
            let m = Machine {
                dir: tempfile::tempdir().unwrap(),
            };
            let folder = m.dir.path().join("demo");
            let folder = folder.to_str().unwrap();
            m.ok(&[
                "project",
                "add",
                "demo",
                "--path",
                folder,
                "--backend",
                backend,
                "--prefix",
                "DEMO",
            ]);
            check(&m);
        }
    }

    fn cadet(&self, args: &[&str]) -> Command {
        let mut c = Command::from_std(shared::cadet(&self.dir.path().join("home")));
        c.env("EDITOR", self.touched_by_editor()).args(args);
        c
    }

    fn touched_by_editor(&self) -> PathBuf {
        let script = self.dir.path().join("editor.sh");
        if !script.exists() {
            std::fs::write(&script, "#!/bin/sh\necho edited >> \"$1\"\n").unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        }
        script
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.cadet(args).assert().success();
        String::from_utf8(out.get_output().stdout.clone()).unwrap()
    }

    fn refused(&self, args: &[&str], message: &str) {
        let before = self.tasks();
        let out = self.cadet(args).assert().code(1);
        let shown = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
        assert!(shown.contains(message), "{args:?}: {shown}");
        assert_eq!(self.tasks(), before, "{args:?}");
    }

    fn tasks(&self) -> String {
        let keys = self.ok(&["ls", "--all", "--json"]);
        let shown = ["DEMO-1", "DEMO-2", "DEMO-3"].map(|key| {
            self.cadet(&["show", key, "--json"])
                .output()
                .unwrap()
                .stdout
        });
        format!("{keys}{}", String::from_utf8_lossy(&shown.concat()))
    }
}

fn every_command(named: &str) -> [Vec<&str>; 9] {
    [
        vec!["rm", named],
        vec!["rm", "DEMO-1", named],
        vec!["show", named],
        vec!["edit", named],
        vec!["set", named, "body=changed"],
        vec!["done", named],
        vec!["mv", named, "doing"],
        vec!["depends", "add", named, "DEMO-1"],
        vec!["depends", "add", "DEMO-1", named],
    ]
}

#[test]
fn an_empty_argument_never_picks_the_only_task() {
    Machine::each(|m| {
        m.ok(&["add", "the only one"]);
        for named in ["", " ", "\n"] {
            for args in every_command(named) {
                m.refused(&args, "a task argument is empty");
            }
            m.refused(
                &["depends", "remove", "DEMO-1", named],
                "a task argument is empty",
            );
        }
    });
}

#[test]
fn a_number_never_picks_a_title() {
    Machine::each(|m| {
        m.ok(&["add", "first"]);
        m.ok(&["add", "3 password imports"]);
        m.ok(&["add", "99999999999 bottles"]);
        m.ok(&["rm", "DEMO-3"]);
        for args in every_command("3") {
            m.refused(&args, "no task with key DEMO-3");
        }
        m.ok(&["add", "99999999999 bottles"]);
        for args in every_command("99999999999") {
            m.refused(&args, "no task with key DEMO-99999999999");
        }
        assert_eq!(m.ok(&["done", "2"]), "DEMO-2 done\n");
        assert_eq!(m.ok(&["rm", "2"]), "DEMO-2 removed\n");
    });
}

#[test]
fn a_mangled_key_never_picks_a_title() {
    Machine::each(|m| {
        m.ok(&["add", "first"]);
        m.ok(&["add", "DEMO-1: write the tests"]);
        for named in ["DEMO-", "DEMO-1:", "demo-1: write"] {
            for args in every_command(named) {
                m.refused(&args, "starts like a key but is not one");
            }
        }
    });
}

#[test]
fn rm_takes_no_title_and_names_the_task_that_was_meant() {
    Machine::each(|m| {
        m.ok(&["add", "Fix login"]);
        m.ok(&["add", "Write notes"]);
        m.refused(&["rm", "fix"], "it is the start of the title of DEMO-1");
        m.refused(&["rm", "DEMO-2", "fix"], "does not take titles");
        assert_eq!(m.ok(&["done", "fix"]), "DEMO-1 done\n");
        assert_eq!(
            m.ok(&["rm", "DEMO-1", "2"]),
            "DEMO-1 removed\nDEMO-2 removed\n"
        );
    });
}

#[test]
fn a_key_in_the_wrong_case_is_refused_with_the_right_one() {
    Machine::each(|m| {
        m.ok(&["add", "first"]);
        for args in every_command("demo-1") {
            m.refused(&args, "no task with key demo-1; did you mean DEMO-1?");
        }
        m.refused(&["show", "demo-9"], "no task with key demo-9");
    });
}

#[test]
fn project_state_commands_escape_terminal_control_sequences() {
    Machine::each(|m| {
        let esc = "do\x1b[31ming";
        let renamed = "re\x1b[32mnamed";

        let added = m.ok(&["project", "state", "add", esc]);
        assert!(added.contains("do\\u{001B}[31ming"), "{added:?}");
        assert!(!added.contains('\x1b'), "{added:?}");

        let listed = m.ok(&["project", "state", "ls"]);
        assert!(listed.contains("do\\u{001B}[31ming"), "{listed:?}");
        assert!(!listed.contains('\x1b'), "{listed:?}");

        let renamed_out = m.ok(&["project", "state", "rename", esc, renamed]);
        assert!(
            renamed_out.contains("do\\u{001B}[31ming"),
            "{renamed_out:?}"
        );
        assert!(
            renamed_out.contains("re\\u{001B}[32mnamed"),
            "{renamed_out:?}"
        );
        assert!(!renamed_out.contains('\x1b'), "{renamed_out:?}");

        let removed = m.ok(&["project", "state", "rm", renamed]);
        assert!(removed.contains("re\\u{001B}[32mnamed"), "{removed:?}");
        assert!(!removed.contains('\x1b'), "{removed:?}");
    });
}

#[test]
fn body_assignment_preserves_first_line_indentation() {
    Machine::each(|m| {
        m.ok(&[
            "add",
            "Indented on add",
            "--set",
            "body=\n  - nested\n    code\n",
        ]);
        let shown = m.ok(&["show", "DEMO-1"]);
        assert!(shown.contains("\n\n  - nested\n    code\n"), "{shown:?}");
        let json: serde_json::Value =
            serde_json::from_str(&m.ok(&["show", "DEMO-1", "--json"])).expect("valid show json");
        assert_eq!(json["task"]["body"], "\n  - nested\n    code\n");

        m.ok(&["set", "DEMO-1", "body=  - updated\n    block"]);
        let shown = m.ok(&["show", "DEMO-1"]);
        assert!(shown.contains("\n\n  - updated\n    block\n"), "{shown:?}");

        m.ok(&["set", "DEMO-1", "body=   \n\t\n"]);
        let json: serde_json::Value =
            serde_json::from_str(&m.ok(&["show", "DEMO-1", "--json"])).expect("valid show json");
        assert_eq!(json["task"]["body"], "");
    });
}

#[test]
fn repeated_tags_are_deduplicated_and_conflicting_project_selectors_are_rejected() {
    Machine::each(|m| {
        m.ok(&["add", "[bug] Dup tag | note [ui] [bug]", "--tag", "bug"]);
        let json: serde_json::Value =
            serde_json::from_str(&m.ok(&["show", "DEMO-1", "--json"])).expect("valid show json");
        assert_eq!(json["task"]["tags"], serde_json::json!(["bug", "ui"]));

        m.ok(&["set", "DEMO-1", "tags=ops,bug,ops,ui"]);
        let json: serde_json::Value =
            serde_json::from_str(&m.ok(&["show", "DEMO-1", "--json"])).expect("valid show json");
        assert_eq!(
            json["task"]["tags"],
            serde_json::json!(["ops", "bug", "ui"])
        );

        for args in [
            &["--project", "demo", "ls", "--all-projects"][..],
            &["ls", "--project", "demo", "--all-projects"][..],
            &["--project", "demo", "tree", "--all-projects"][..],
            &["tree", "--project", "demo", "--all-projects"][..],
        ] {
            let out = m.cadet(args).assert().code(2);
            let stderr = String::from_utf8_lossy(&out.get_output().stderr);
            assert!(
                stderr.contains("--all-projects") && stderr.contains("--project"),
                "{args:?}: {stderr}"
            );
        }
    });
}
