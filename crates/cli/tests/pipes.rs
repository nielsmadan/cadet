#![cfg(unix)]

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn cadet(home: &Path) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cadet"));
    cmd.env("CADET_HOME", home)
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env_remove("CADET_PROJECT")
        .stdin(Stdio::null());
    cmd
}

fn setup_project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let tasks = dir.path().join("tasks");
    let out = cadet(dir.path())
        .args([
            "project",
            "add",
            "demo",
            "--path",
            tasks.to_str().unwrap(),
            "--prefix",
            "DEMO",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut toml = std::fs::read_to_string(tasks.join("project.toml")).unwrap();
    toml.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n");
    std::fs::write(tasks.join("project.toml"), toml).unwrap();
    let out = cadet(dir.path())
        .args(["add", "First task"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    dir
}

fn run_with_closed_stdout(home: &Path, args: &[&str]) -> Output {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    cadet(home)
        .args(args)
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

#[test]
fn ls_show_add_mv_and_claim_into_closed_pipe_exit_zero_and_store_changes() {
    let dir = setup_project();

    let ls = run_with_closed_stdout(dir.path(), &["ls"]);
    assert_eq!(
        ls.status.code(),
        Some(0),
        "ls stderr: {}",
        String::from_utf8_lossy(&ls.stderr)
    );

    let show = run_with_closed_stdout(dir.path(), &["show", "DEMO-1"]);
    assert_eq!(
        show.status.code(),
        Some(0),
        "show stderr: {}",
        String::from_utf8_lossy(&show.stderr)
    );

    let add = run_with_closed_stdout(dir.path(), &["add", "Second task"]);
    assert_eq!(
        add.status.code(),
        Some(0),
        "add stderr: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    let mv = run_with_closed_stdout(dir.path(), &["mv", "DEMO-2", "doing"]);
    assert_eq!(
        mv.status.code(),
        Some(0),
        "mv stderr: {}",
        String::from_utf8_lossy(&mv.stderr)
    );

    let show_json = cadet(dir.path())
        .args(["show", "DEMO-1", "--json"])
        .output()
        .unwrap();
    assert!(show_json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&show_json.stdout).unwrap();
    let uid = parsed["task"]["uid"].as_str().unwrap();

    let claim = run_with_closed_stdout(
        dir.path(),
        &[
            "claim", "DEMO-1", "--uid", uid, "--owner", "alice", "--from", "todo", "--to", "doing",
        ],
    );
    assert_eq!(
        claim.status.code(),
        Some(0),
        "claim stderr: {}",
        String::from_utf8_lossy(&claim.stderr)
    );

    let verify_ls = cadet(dir.path()).args(["ls"]).output().unwrap();
    let text = String::from_utf8_lossy(&verify_ls.stdout);
    assert!(text.contains("DEMO-2") && text.contains("Second task"));
    assert!(text.contains("doing"));

    let verify_claim = cadet(dir.path()).args(["show", "DEMO-1"]).output().unwrap();
    let claim_text = String::from_utf8_lossy(&verify_claim.stdout);
    assert!(claim_text.contains("state: doing"));
    assert!(claim_text.contains("owner: alice"));
}

#[test]
fn failing_command_into_closed_pipe_keeps_its_exit_code() {
    let dir = setup_project();
    let out = run_with_closed_stdout(dir.path(), &["show", "DEMO-999"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error:"));
}

#[test]
fn closed_stderr_does_not_panic() {
    let dir = setup_project();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = cadet(dir.path())
        .args(["show", "DEMO-999"])
        .stdout(Stdio::piped())
        .stderr(writer)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn partial_batch_failure_prints_succeeded_lines_before_error() {
    let dir = tempfile::tempdir().unwrap();
    let tasks = dir.path().join("tasks");
    assert!(
        cadet(dir.path())
            .args([
                "project",
                "add",
                "demo",
                "--path",
                tasks.to_str().unwrap(),
                "--prefix",
                "DEMO",
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
    for title in ["First", "Second", "Stuck"] {
        assert!(
            cadet(dir.path())
                .args(["add", title])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    struct RestorePerms<'a>(&'a Path);
    impl Drop for RestorePerms<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let locked = tasks.join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::rename(tasks.join("stuck.md"), locked.join("stuck.md")).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let _restore = RestorePerms(&locked);

    let out = cadet(dir.path())
        .args(["done", "DEMO-1", "DEMO-2", "DEMO-3"])
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "DEMO-1 done\nDEMO-2 done\n"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("error:"));
}

#[test]
fn slow_reader_of_long_ls_does_not_block_other_commands() {
    let dir = setup_project();
    let tasks_dir = dir.path().join("tasks");
    let padding = "x".repeat(500);
    for i in 2..=600 {
        std::fs::write(
            tasks_dir.join(format!("task-{i}.md")),
            format!("---\nkey: DEMO-{i}\ntitle: Task {i} {padding}\nstate: todo\n---\n"),
        )
        .unwrap();
    }

    let adopt = cadet(dir.path()).args(["adopt"]).output().unwrap();
    assert!(
        adopt.status.success(),
        "adopt failed: {}",
        String::from_utf8_lossy(&adopt.stderr)
    );

    let mut child = cadet(dir.path())
        .args(["ls"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();

    // Reading 1 byte proves `ls` has already released the project lock and entered `write_stdout`,
    // while the unread tail keeps the process alive and blocked on the pipe.
    let mut first = [0u8; 1];
    stdout.read_exact(&mut first).unwrap();
    assert!(
        child.try_wait().unwrap().is_none(),
        "ls exited before pipe was drained; increase payload size"
    );

    let add = cadet(dir.path())
        .args(["add", "Concurrent task"])
        .output()
        .unwrap();
    assert!(
        add.status.success(),
        "concurrent add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    let mut rest = Vec::new();
    stdout.read_to_end(&mut rest).unwrap();
    let status = child.wait().unwrap();
    assert!(status.success());
    assert!(
        rest.len() + 1 > 200_000,
        "expected >200KB ls output, got {} bytes; sample: {:?}",
        rest.len() + 1,
        String::from_utf8_lossy(&rest[..rest.len().min(300)])
    );
}

#[test]
fn edit_keeps_draft_when_project_folder_disappears_during_editor() {
    let dir = setup_project();
    let tasks = dir.path().join("tasks");
    let gone = dir.path().join("tasks-gone");
    let editor = dir.path().join("editor.sh");
    std::fs::write(
        &editor,
        format!(
            "#!/bin/sh\nprintf '\\nappended line\\n' >> \"$1\"\nmv {} {}\n",
            tasks.display(),
            gone.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = cadet(dir.path())
        .env("EDITOR", &editor)
        .args(["edit", "DEMO-1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("your edit is saved in"),
        "expected draft path in stderr, got: {stderr}"
    );
}

#[test]
fn project_ls_prints_local_projects_before_corrupt_index_error() {
    let dir = setup_project();
    let config_path = dir.path().join("config.toml");
    let mut cfg = std::fs::read_to_string(&config_path).unwrap();
    cfg.push_str("\n[sources.s]\nurl = \"http://127.0.0.1:1\"\n");
    std::fs::write(&config_path, cfg).unwrap();
    std::fs::write(dir.path().join("index.db"), "not a sqlite database").unwrap();

    let out = cadet(dir.path()).args(["project", "ls"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("demo"),
        "expected local project in stdout, got: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error:"),
        "expected error on stderr, got: {stderr}"
    );
}

#[test]
fn doctor_repair_state_prints_moved_line_before_warnings() {
    let dir = setup_project();
    let tasks = dir.path().join("tasks");
    // Make the undo git objects dir read-only so `move_tasks` queues an unrecorded-change warning.
    let objects_dir = dir.path().join("repos/demo.git/objects");
    struct RestoreDir<'a>(&'a Path);
    impl Drop for RestoreDir<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    std::fs::set_permissions(&objects_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let _restore = RestoreDir(&objects_dir);
    std::fs::write(
        tasks.join("stranded.md"),
        "---\nuid: 01J00000000000000000000099\nkey: DEMO-99\nstate: legacy\n---\n# Stranded\n",
    )
    .unwrap();

    let (reader, writer) = std::io::pipe().unwrap();
    let writer_err = writer.try_clone().unwrap();
    let out = cadet(dir.path())
        .args(["doctor", "repair-state", "legacy", "todo"])
        .stdout(writer)
        .stderr(writer_err)
        .output()
        .unwrap();
    assert!(out.status.success(), "exit failed: {:?}", out.status);
    drop(out);
    let mut combined = String::new();
    let mut reader = reader;
    reader.read_to_string(&mut combined).unwrap();
    let moved_pos = combined
        .find("moved 1 task(s)")
        .unwrap_or_else(|| panic!("expected moved line in output:\n{combined}"));
    let warn_pos = combined
        .find("⚠ ")
        .unwrap_or_else(|| panic!("expected warning in output:\n{combined}"));
    assert!(
        moved_pos < warn_pos,
        "expected moved line before warning, got:\n{combined}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn full_stdout_reports_error_and_saved_change() {
    let dir = setup_project();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let out = cadet(dir.path())
        .args(["ls"])
        .stdout(full)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("writing output failed:"));

    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let out = cadet(dir.path())
        .args(["add", "Saved despite full stdout"])
        .stdout(full)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("the change was saved"));

    let verify = cadet(dir.path()).args(["ls"]).output().unwrap();
    assert!(verify.status.success());
    assert!(String::from_utf8_lossy(&verify.stdout).contains("Saved despite full stdout"));
}
