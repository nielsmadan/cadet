mod shared;

use assert_cmd::Command;
use serde_json::Value;
use shared::last_change;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};

struct Env {
    _root: tempfile::TempDir,
    home: PathBuf,
    cadet_home: PathBuf,
    git_config: PathBuf,
    vault: PathBuf,
    scratch: PathBuf,
}

impl Env {
    fn new(backend: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cadet_home = root.path().join("cadet_home");
        let git_config = root.path().join("gitconfig");
        let vault = root.path().join("vault");
        let scratch = root.path().join("scratch");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cadet_home).unwrap();
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(&git_config, "").unwrap();

        let env = Self {
            _root: root,
            home,
            cadet_home,
            git_config,
            vault,
            scratch,
        };

        let mut args = vec![
            "project",
            "add",
            "work",
            "--prefix",
            "WRK",
            "--backend",
            backend,
        ];
        if backend == "markdown" {
            args.push("--path");
            args.push(env.vault.to_str().unwrap());
        }
        env.cadet(&args).assert().success();
        env
    }

    fn cadet(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("cadet").unwrap();
        cmd.env("HOME", &self.home)
            .env("CADET_HOME", &self.cadet_home)
            .env("GIT_CONFIG_GLOBAL", &self.git_config)
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CADET_REMOTE_TOKEN")
            .env_remove("CADET_PROJECT")
            .current_dir(self._root.path())
            .args(args);
        cmd
    }

    fn std_cadet(&self, args: &[&str]) -> StdCommand {
        let bin = assert_cmd::cargo::cargo_bin("cadet");
        let mut cmd = StdCommand::new(bin);
        cmd.env("HOME", &self.home)
            .env("CADET_HOME", &self.cadet_home)
            .env("GIT_CONFIG_GLOBAL", &self.git_config)
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CADET_REMOTE_TOKEN")
            .env_remove("CADET_PROJECT")
            .current_dir(self._root.path())
            .args(args);
        cmd
    }

    fn show_json(&self, key: &str) -> Value {
        let out = self.cadet(&["show", key, "--json"]).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn write_file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.scratch.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn undo(&self) {
        let op = last_change(&self.cadet(&["undo"]).output().unwrap());
        self.cadet(&["undo", "--op", &op]).assert().success();
    }
}

fn find_markdown_file(vault: &Path, key: &str) -> (PathBuf, String) {
    for entry in std::fs::read_dir(vault).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) == Some("md") {
            let text = std::fs::read_to_string(&path).unwrap();
            if text.contains(&format!("key: {key}")) {
                return (path, text);
            }
        }
    }
    panic!("no markdown file for {key}");
}

#[test]
fn add_and_edit_body_file_verbatim_round_trip_markdown_and_local_db() {
    for backend in ["markdown", "local-db"] {
        let e = Env::new(backend);
        let rich = "# Heading\r\n\r\n---\r\ntitle: not the title\r\nkey: FAKE-99\r\n---\r\n\r\nHas [not-a-tag] and a | pipe and café 日本語 🚀\r\n";
        let file = e.write_file("rich.md", rich.as_bytes());

        e.cadet(&[
            "add",
            "[real] First task",
            "--body-file",
            file.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("WRK-1  First task"));

        let shown = e.show_json("WRK-1");
        assert_eq!(shown["task"]["title"], "First task");
        assert_eq!(shown["task"]["tags"], serde_json::json!(["real"]));
        assert_eq!(shown["task"]["body"], format!("\n{rich}"));

        let stdin_body = "From stdin\n\nSecond line [nope] | kept\n\n";
        let out = e
            .std_cadet(&["edit", "WRK-1", "--body-file", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map(|mut child| {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(stdin_body.as_bytes())
                    .unwrap();
                child.wait_with_output().unwrap()
            })
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());

        let shown2 = e.show_json("WRK-1");
        assert_eq!(shown2["task"]["body"], format!("\n{stdin_body}"));
        assert_eq!(shown2["task"]["tags"], serde_json::json!(["real"]));
    }
}

#[test]
fn add_body_file_from_stdin_and_literal_title_work_together() {
    for backend in ["markdown", "local-db"] {
        let e = Env::new(backend);
        let body = "Line 1 [not-tag]\nLine 2 | pipe";
        let out = e
            .std_cadet(&[
                "add",
                "[kept] Literal title",
                "--literal",
                "--body-file",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map(|mut child| {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(body.as_bytes())
                    .unwrap();
                child.wait_with_output().unwrap()
            })
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let shown = e.show_json("WRK-1");
        assert_eq!(shown["task"]["title"], "[kept] Literal title");
        assert_eq!(shown["task"]["tags"], serde_json::json!([]));
        assert_eq!(shown["task"]["body"], format!("\n{body}\n"));
    }
}

#[test]
fn missing_and_extra_trailing_newlines_are_consistent_across_backends() {
    let md = Env::new("markdown");
    let db = Env::new("local-db");

    let no_eol = md.write_file("no_eol.md", b"Line A\nLine B");
    let extra_eol = md.write_file("extra_eol.md", b"Line A\nLine B\n\n");

    md.cadet(&["add", "No EOL", "--body-file", no_eol.to_str().unwrap()])
        .assert()
        .success();
    db.cadet(&["add", "No EOL", "--body-file", no_eol.to_str().unwrap()])
        .assert()
        .success();
    assert_eq!(
        md.show_json("WRK-1")["task"]["body"],
        db.show_json("WRK-1")["task"]["body"]
    );
    assert_eq!(md.show_json("WRK-1")["task"]["body"], "\nLine A\nLine B\n");

    let (_, md_text) = find_markdown_file(&md.vault, "WRK-1");
    assert!(md_text.ends_with("---\n\nLine A\nLine B\n"));

    md.cadet(&[
        "add",
        "Extra EOL",
        "--body-file",
        extra_eol.to_str().unwrap(),
    ])
    .assert()
    .success();
    db.cadet(&[
        "add",
        "Extra EOL",
        "--body-file",
        extra_eol.to_str().unwrap(),
    ])
    .assert()
    .success();
    assert_eq!(
        md.show_json("WRK-2")["task"]["body"],
        db.show_json("WRK-2")["task"]["body"]
    );
    assert_eq!(
        md.show_json("WRK-2")["task"]["body"],
        "\nLine A\nLine B\n\n"
    );
}

#[test]
fn edit_body_file_preserves_unknown_frontmatter_and_comments_byte_for_byte() {
    let e = Env::new("markdown");
    e.cadet(&["add", "[ops] Check backups", "--due", "2026-09-01"])
        .assert()
        .success();
    let (path, before) = find_markdown_file(&e.vault, "WRK-1");
    let injected = before.replacen(
        "tags: [\"ops\"]\n",
        "tags: [\"ops\"]\n# keep this comment\ncustom_note: \"quoted: value\"\n",
        1,
    );
    std::fs::write(&path, injected).unwrap();

    let body_file = e.write_file(
        "next.md",
        b"New description line 1\nNew description line 2\n",
    );
    e.cadet(&["edit", "WRK-1", "--body-file", body_file.to_str().unwrap()])
        .env("EDITOR", "/usr/bin/false")
        .assert()
        .success();

    let (_, after) = find_markdown_file(&e.vault, "WRK-1");
    assert!(after.contains("tags: [\"ops\"]\n"));
    assert!(after.contains("# keep this comment\n"));
    assert!(after.contains("custom_note: \"quoted: value\"\n"));
    assert!(after.contains("due: 2026-09-01\n"));
    assert!(after.ends_with("---\n\nNew description line 1\nNew description line 2\n"));
}

#[test]
fn edit_body_file_with_same_text_is_a_noop() {
    for backend in ["markdown", "local-db"] {
        let e = Env::new(backend);
        e.cadet(&["add", "Seed task"]).assert().success();
        e.cadet(&["add", "Same body | Already here"])
            .assert()
            .success();
        let before = e.show_json("WRK-2");
        let before_op =
            (backend == "markdown").then(|| last_change(&e.cadet(&["undo"]).output().unwrap()));

        let same = e.write_file("same.md", b"Already here\n");
        e.cadet(&["edit", "WRK-2", "--body-file", same.to_str().unwrap()])
            .assert()
            .success()
            .stderr(predicates::str::contains("WRK-2 was not changed"));

        let after = e.show_json("WRK-2");
        assert_eq!(after["task"]["updated"], before["task"]["updated"]);
        assert_eq!(after["task"]["body"], before["task"]["body"]);

        if let Some(before_op) = before_op {
            let after_undo = e.cadet(&["undo"]).output().unwrap();
            assert_eq!(last_change(&after_undo), before_op);
        }

        let exported_body = after["task"]["body"].as_str().unwrap().to_string();
        for _ in 0..3 {
            let out = e
                .std_cadet(&["edit", "WRK-2", "--body-file", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map(|mut child| {
                    child
                        .stdin
                        .take()
                        .unwrap()
                        .write_all(exported_body.as_bytes())
                        .unwrap();
                    child.wait_with_output().unwrap()
                })
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains("WRK-2 was not changed"), "{err}");
            let round = e.show_json("WRK-2");
            assert_eq!(round["task"]["body"], exported_body);
            assert_eq!(round["task"]["updated"], before["task"]["updated"]);
        }
    }
}

#[test]
fn empty_body_file_adds_without_description_and_is_refused_on_edit() {
    for backend in ["markdown", "local-db"] {
        let e = Env::new(backend);
        let empty = e.write_file("empty.md", b"");
        let blank = e.write_file("blank.md", b"   \n\n");

        e.cadet(&["add", "No body", "--body-file", empty.to_str().unwrap()])
            .assert()
            .success();
        assert_eq!(e.show_json("WRK-1")["task"]["body"], "");

        let clear_hint = if backend == "markdown" {
            "cadet edit WRK-1"
        } else {
            "cadet set WRK-1 body="
        };
        e.cadet(&["edit", "WRK-1", "--body-file", empty.to_str().unwrap()])
            .assert()
            .failure()
            .stderr(predicates::str::contains(clear_hint));

        e.cadet(&["edit", "WRK-1", "--body-file", blank.to_str().unwrap()])
            .assert()
            .failure()
            .stderr(predicates::str::contains(clear_hint));
    }
}

#[test]
fn body_file_rejects_invalid_inputs_and_flag_collisions_without_changes() {
    let e = Env::new("markdown");
    e.cadet(&["add", "Existing | Old body"]).assert().success();
    let valid = e.write_file("valid.md", b"hello\n");
    let non_utf8 = e.write_file("bad.bin", &[0xff, 0xfe, 0x00]);
    let dir_path = e.scratch.join("subdir");
    std::fs::create_dir_all(&dir_path).unwrap();
    let missing = e.scratch.join("does-not-exist.md");

    e.cadet(&[
        "edit",
        "WRK-1",
        "--append-body-file",
        valid.to_str().unwrap(),
        "--if-revision",
        "stale",
    ])
    .assert()
    .code(2)
    .stderr(predicates::str::contains("cannot be used with"));

    e.cadet(&[
        "add",
        "Title | inline body",
        "--body-file",
        valid.to_str().unwrap(),
    ])
    .assert()
    .failure()
    .stderr(predicates::str::contains("body-file"));

    e.cadet(&[
        "add",
        "Title",
        "--interactive",
        "--body-file",
        valid.to_str().unwrap(),
    ])
    .assert()
    .failure();

    e.cadet(&[
        "add",
        "Title",
        "--set",
        "body=inline",
        "--body-file",
        valid.to_str().unwrap(),
    ])
    .assert()
    .failure();

    for bad_path in [&missing, &dir_path, &non_utf8] {
        let s = bad_path.to_str().unwrap();
        e.cadet(&["add", "Should not exist", "--body-file", s])
            .assert()
            .failure()
            .stderr(predicates::str::contains(s));
        e.cadet(&["edit", "WRK-1", "--body-file", s])
            .assert()
            .failure()
            .stderr(predicates::str::contains(s));
    }

    #[cfg(unix)]
    {
        let unreadable = e.write_file("unreadable.md", b"secret\n");
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        let s = unreadable.to_str().unwrap();
        e.cadet(&["add", "Should not exist", "--body-file", s])
            .assert()
            .failure()
            .stderr(predicates::str::contains(s));
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    assert_eq!(e.show_json("WRK-1")["task"]["body"], "\nOld body\n");
    let listed = e.cadet(&["ls", "--json"]).output().unwrap();
    let list_json: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(list_json["tasks"].as_array().unwrap().len(), 1);
}

#[test]
fn undo_reverts_add_and_edit_body_file_in_one_step() {
    let e = Env::new("markdown");
    e.cadet(&["add", "Seed task"]).assert().success();
    let body1 = e.write_file("b1.md", b"First\nBody\n");
    let body2 = e.write_file("b2.md", b"Second\nBody\n");

    e.cadet(&["add", "Task two", "--body-file", body1.to_str().unwrap()])
        .assert()
        .success();
    e.cadet(&["edit", "WRK-2", "--body-file", body2.to_str().unwrap()])
        .assert()
        .success();
    assert_eq!(e.show_json("WRK-2")["task"]["body"], "\nSecond\nBody\n");

    e.undo();
    assert_eq!(e.show_json("WRK-2")["task"]["body"], "\nFirst\nBody\n");

    e.undo();
    e.cadet(&["show", "WRK-2"]).assert().failure();
}

#[test]
fn one_megabyte_body_succeeds_and_over_one_mib_is_refused() {
    for backend in ["markdown", "local-db"] {
        let e = Env::new(backend);
        let big = "a".repeat(1024 * 1024);
        let path = e.write_file("1mb.md", big.as_bytes());
        e.cadet(&["add", "Big task", "--body-file", path.to_str().unwrap()])
            .assert()
            .success();
        let shown = e.show_json("WRK-1");
        assert_eq!(shown["task"]["body"], format!("\n{big}\n"));

        let too_big = "b".repeat(1024 * 1024 + 1);
        let too_big_path = e.write_file("too_big.md", too_big.as_bytes());
        e.cadet(&[
            "edit",
            "WRK-1",
            "--body-file",
            too_big_path.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("1 MiB"))
        .stderr(predicates::str::contains(too_big_path.to_str().unwrap()));

        let stdin_out = e
            .std_cadet(&["add", "Too big stdin", "--body-file", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map(|mut child| {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(too_big.as_bytes())
                    .unwrap();
                child.wait_with_output().unwrap()
            })
            .unwrap();
        assert!(!stdin_out.status.success());
        let err = String::from_utf8_lossy(&stdin_out.stderr);
        assert!(err.contains("1 MiB"), "{err}");
    }
}

#[test]
fn edit_body_file_reads_stdin_before_locking_so_concurrent_change_survives() {
    for backend in ["markdown", "local-db"] {
        let e = Env::new(backend);
        e.cadet(&["add", "Race task | Original body"])
            .assert()
            .success();

        let mut child = e
            .std_cadet(&["edit", "WRK-1", "--body-file", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"Updated line 1\n").unwrap();
        stdin.flush().unwrap();

        e.cadet(&["set", "WRK-1", "priority=high", "title=Renamed while piped"])
            .assert()
            .success();

        stdin.write_all(b"Updated line 2\n").unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let shown = e.show_json("WRK-1");
        assert_eq!(shown["task"]["title"], "Renamed while piped");
        assert_eq!(shown["task"]["priority"], "high");
        assert_eq!(shown["task"]["body"], "\nUpdated line 1\nUpdated line 2\n");
    }
}

#[test]
fn append_body_file_preserves_text_with_one_empty_line_at_the_join() {
    for backend in ["markdown", "local-db"] {
        let e = Env::new(backend);
        let original = e.write_file("original.md", b"Original  \r\n \r\n\r\n");
        e.cadet(&[
            "add",
            "With body",
            "--body-file",
            original.to_str().unwrap(),
        ])
        .assert()
        .success();
        let before = e.show_json("WRK-1");

        let expected = "\nOriginal  \r\n\r\n    Indented note [literal] | line\n";
        e.cadet(&["edit", "WRK-1", "--append-body-file", "-"])
            .write_stdin("\n \n    Indented note [literal] | line")
            .assert()
            .success();
        let after = e.show_json("WRK-1");
        assert_eq!(after["task"]["body"], expected);
        assert!(
            after["task"]["updated"]
                .as_str()
                .unwrap()
                .parse::<jiff::Timestamp>()
                .unwrap()
                > before["task"]["updated"]
                    .as_str()
                    .unwrap()
                    .parse::<jiff::Timestamp>()
                    .unwrap()
        );

        e.cadet(&["add", "Without body"]).assert().success();
        let note = e.write_file("note.md", b"First note");
        e.cadet(&[
            "edit",
            "WRK-2",
            "--append-body-file",
            note.to_str().unwrap(),
        ])
        .assert()
        .success();
        let with_note = e.show_json("WRK-2");
        assert_eq!(with_note["task"]["body"], "\nFirst note\n");
        e.cadet(&["edit", "WRK-2", "--append-body-file", "-"])
            .write_stdin(" \r\n\t")
            .assert()
            .failure()
            .stderr(predicates::str::contains("refusing empty note"));
        assert_eq!(e.show_json("WRK-2"), with_note);
    }
}

#[test]
fn simultaneous_body_appends_keep_both_notes() {
    for backend in ["markdown", "local-db"] {
        let e = Env::new(backend);
        e.cadet(&["add", "Race task | Original body"])
            .assert()
            .success();

        let children = ["First note", "Second note"].map(|note| {
            let mut child = e
                .std_cadet(&["edit", "WRK-1", "--append-body-file", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(note.as_bytes()).unwrap();
            (child, stdin)
        });
        let [(first, first_stdin), (second, second_stdin)] = children;
        drop(first_stdin);
        drop(second_stdin);
        for child in [first, second] {
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let shown = e.show_json("WRK-1");
        let parts: Vec<_> = shown["task"]["body"]
            .as_str()
            .unwrap()
            .trim_matches('\n')
            .split("\n\n")
            .collect();
        assert_eq!(parts[0], "Original body");
        let mut notes = parts[1..].to_vec();
        notes.sort_unstable();
        assert_eq!(notes, ["First note", "Second note"]);
    }
}

#[test]
fn body_file_condition_rejects_an_old_task_revision() {
    for backend in ["markdown", "local-db"] {
        let e = Env::new(backend);
        e.cadet(&["add", "Task | Original body"]).assert().success();
        let initial = e.show_json("WRK-1");
        let initial_revision = initial["revision"].as_str().unwrap();

        e.cadet(&["mv", "WRK-1", "doing"]).assert().success();
        let in_progress = e.show_json("WRK-1");
        e.cadet(&[
            "edit",
            "WRK-1",
            "--body-file",
            "-",
            "--if-revision",
            initial_revision,
        ])
        .write_stdin("Proposal")
        .assert()
        .failure()
        .stderr(predicates::str::contains("changed since it was read"))
        .stderr(predicates::str::contains("cadet show WRK-1 --json"));
        assert_eq!(e.show_json("WRK-1"), in_progress);

        let current_revision = in_progress["revision"].as_str().unwrap();
        e.cadet(&[
            "edit",
            "WRK-1",
            "--body-file",
            "-",
            "--if-revision",
            current_revision,
        ])
        .write_stdin("Proposal")
        .assert()
        .success();
        let changed = e.show_json("WRK-1");
        assert_eq!(changed["task"]["body"], "\nProposal\n");
        assert_eq!(changed["task"]["state"], "doing");
        e.cadet(&[
            "edit",
            "WRK-1",
            "--body-file",
            "-",
            "--if-revision",
            current_revision,
        ])
        .write_stdin("Proposal")
        .assert()
        .failure()
        .stderr(predicates::str::contains("changed since it was read"));
        assert_eq!(e.show_json("WRK-1"), changed);
    }
}
