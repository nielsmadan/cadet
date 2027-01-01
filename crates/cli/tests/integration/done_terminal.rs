use crate::shared;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn add_project(&self, id: &str, prefix: &str, workflow_toml: &str) -> PathBuf {
        let folder = self.dir.path().join(id);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("project.toml"),
            format!(
                "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n[workflow]\n{workflow_toml}\n"
            ),
        )
        .unwrap();
        self.ok(&[
            "project",
            "add",
            id,
            "--backend",
            "markdown",
            "--path",
            folder.to_str().unwrap(),
            "--prefix",
            prefix,
            "--name",
            id,
            "--force",
        ]);
        folder
    }

    fn run(&self, args: &[&str]) -> Output {
        shared::cadet(&self.home())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {stderr}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn fail(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            !out.status.success(),
            "expected failure for {args:?}, got stdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8(out.stderr).unwrap()
    }

    fn state(&self, project: &str, key: &str) -> String {
        let raw = self.ok(&["--project", project, "show", key, "--json"]);
        let value: Value = serde_json::from_str(&raw).unwrap();
        value["task"]["state"].as_str().unwrap().to_string()
    }
}

#[test]
fn done_prefers_terminal_done_and_uses_sole_terminal_otherwise() {
    let f = Fixture::new();
    f.add_project(
        "pref",
        "PREF",
        "states = [\"open\", \"shipped\", \"done\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"done\"]",
    );
    f.add_project(
        "sole",
        "SOLE",
        "states = [\"open\", \"done\", \"closed\"]\ninitial = \"open\"\nterminal = [\"closed\"]",
    );

    f.ok(&["--project", "pref", "add", "Prefer done"]);
    f.ok(&["--project", "sole", "add", "Sole closed"]);

    let pref_out = f.ok(&["--project", "pref", "done", "PREF-1"]);
    assert_eq!(pref_out, "PREF-1 done\n");
    assert_eq!(f.state("pref", "PREF-1"), "done");

    let sole_out = f.ok(&["--project", "sole", "done", "SOLE-1"]);
    assert_eq!(sole_out, "SOLE-1 -> closed\n");
    assert_eq!(f.state("sole", "SOLE-1"), "closed");

    let list_json: Value =
        serde_json::from_str(&f.ok(&["--project", "sole", "ls", "--json"])).unwrap();
    assert!(list_json["tasks"].as_array().unwrap().is_empty());

    f.ok(&["--project", "sole", "add", "Second closed"]);
    let done_json: Value =
        serde_json::from_str(&f.ok(&["--project", "sole", "done", "SOLE-2", "--json"])).unwrap();
    assert_eq!(done_json["tasks"][0]["key"], "SOLE-2");
    assert_eq!(done_json["tasks"][0]["state"], "closed");
}

#[test]
fn done_explains_zero_terminals_and_multi_terminal_script_error() {
    let f = Fixture::new();
    f.add_project(
        "zero",
        "ZER",
        "states = [\"open\", \"active\"]\ninitial = \"open\"\nterminal = []",
    );
    f.add_project(
        "multi",
        "MUL",
        "states = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]",
    );
    f.ok(&["--project", "zero", "add", "Cannot finish"]);
    f.ok(&["--project", "multi", "add", "First multi"]);
    f.ok(&["--project", "multi", "add", "Second multi"]);

    let zero_err = f.fail(&["--project", "zero", "done", "ZER-1"]);
    assert!(
        zero_err.contains("no terminal states configured") && zero_err.contains("cannot complete"),
        "{zero_err}"
    );
    assert_eq!(f.state("zero", "ZER-1"), "open");

    let single_err = f.fail(&["--project", "multi", "done", "MUL-1"]);
    assert!(
        single_err.contains("shipped, wontfix")
            && single_err.contains("cadet mv multi/MUL-1 <state>"),
        "{single_err}"
    );
    assert_eq!(f.state("multi", "MUL-1"), "open");

    let dup_err = f.fail(&["--project", "multi", "done", "MUL-1", "MUL-1"]);
    assert!(
        dup_err.contains("cadet mv multi/MUL-1 <state>"),
        "{dup_err}"
    );

    let force_err = f.fail(&["--project", "multi", "done", "MUL-1", "--force"]);
    assert!(
        force_err.contains("cadet mv multi/MUL-1 <state> --force"),
        "{force_err}"
    );

    f.ok(&["project", "use", "multi"]);
    let implicit_err = f.fail(&["done", "MUL-1"]);
    assert!(
        implicit_err.contains("cadet mv MUL-1 <state>"),
        "{implicit_err}"
    );

    let batch_err = f.fail(&["--project", "multi", "done", "MUL-1", "MUL-2"]);
    assert!(
        batch_err.contains("shipped, wontfix") && batch_err.contains("cadet mv <key> <state>"),
        "{batch_err}"
    );
    assert_eq!(f.state("multi", "MUL-1"), "open");
    assert_eq!(f.state("multi", "MUL-2"), "open");
}

#[test]
fn done_preserves_transitions_batch_subtasks_and_force_with_custom_terminal() {
    let f = Fixture::new();
    f.add_project(
        "flow",
        "FLW",
        "states = [\"todo\", \"doing\", \"closed\"]\ninitial = \"todo\"\nterminal = [\"closed\"]\n\
         [workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"closed\"]\n",
    );
    f.ok(&["--project", "flow", "add", "Prereq"]);
    f.ok(&["--project", "flow", "add", "Dependent"]);
    f.ok(&["--project", "flow", "depends", "add", "FLW-2", "FLW-1"]);

    let trans_err = f.fail(&["--project", "flow", "done", "FLW-1"]);
    assert!(
        trans_err.contains("todo") && trans_err.contains("closed"),
        "{trans_err}"
    );
    assert_eq!(f.state("flow", "FLW-1"), "todo");

    f.ok(&["--project", "flow", "mv", "FLW-1", "doing"]);
    let unblock_out = f.ok(&["--project", "flow", "done", "FLW-1"]);
    assert!(
        unblock_out.contains("FLW-1 -> closed") && unblock_out.contains("unblocked FLW-2"),
        "{unblock_out}"
    );

    f.ok(&["--project", "flow", "add", "Parent"]);
    f.ok(&["--project", "flow", "add", "Child", "--parent", "FLW-3"]);
    f.ok(&["--project", "flow", "mv", "FLW-3", "doing"]);
    let sub_err = f.fail(&["--project", "flow", "done", "FLW-3"]);
    assert!(
        sub_err.contains("cannot close FLW-3")
            && sub_err.contains("FLW-4")
            && sub_err.contains("cadet mv FLW-3 closed --force"),
        "{sub_err}"
    );
    assert_eq!(f.state("flow", "FLW-3"), "doing");

    let forced_out = f.ok(&["--project", "flow", "done", "FLW-3", "--force"]);
    assert_eq!(forced_out, "FLW-3 -> closed\n");
    assert_eq!(f.state("flow", "FLW-3"), "closed");

    f.ok(&["--project", "flow", "add", "Batch A"]);
    f.ok(&["--project", "flow", "add", "Batch B"]);
    f.ok(&["--project", "flow", "mv", "FLW-5", "doing"]);
    f.ok(&["--project", "flow", "mv", "FLW-6", "doing"]);
    let batch_out = f.ok(&["--project", "flow", "done", "FLW-5", "FLW-6"]);
    assert_eq!(batch_out, "FLW-5 -> closed\nFLW-6 -> closed\n");
    assert_eq!(f.state("flow", "FLW-5"), "closed");
    assert_eq!(f.state("flow", "FLW-6"), "closed");

    let op = shared::last_change(&f.run(&["--project", "flow", "undo"]));
    assert_eq!(
        f.ok(&["--project", "flow", "undo", "--op", &op]),
        "reverted\n"
    );
    assert_eq!(f.state("flow", "FLW-5"), "doing");
    assert_eq!(f.state("flow", "FLW-6"), "doing");
}

#[cfg(unix)]
const TERMINAL_PROMPT_READY: &str = "  state › ";

#[cfg(unix)]
fn wait_for_prompt_ready(
    rx: &std::sync::mpsc::Receiver<Vec<u8>>,
    stderr_bytes: &mut Vec<u8>,
    deadline: std::time::Instant,
) -> Result<(), String> {
    while !String::from_utf8_lossy(stderr_bytes).contains(TERMINAL_PROMPT_READY) {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(chunk) => stderr_bytes.extend(chunk),
            Err(_) => {
                return Err(format!(
                    "prompt never appeared; stderr so far: {}",
                    String::from_utf8_lossy(stderr_bytes)
                ));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn run_in_pty_with_hook(
    home: &Path,
    args: &[&str],
    input: &[u8],
    while_prompting: Option<&dyn Fn()>,
) -> (i32, String, String) {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use std::io::{Read, Write};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let main = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&main).unwrap();
    unlockpt(&main).unwrap();
    let name = ptsname(&main, Vec::new()).unwrap();
    let slave = std::fs::File::options()
        .read(true)
        .write(true)
        .open(name.to_str().unwrap())
        .unwrap();

    let mut child = shared::cadet(home)
        .args(args)
        .stdin(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    drop(slave);

    let mut stdout_pipe = child.stdout.take().unwrap();
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });

    let mut main_writer = std::fs::File::from(main);
    let mut main_reader = main_writer.try_clone().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        while let Ok(n @ 1..) = main_reader.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stderr_bytes = Vec::new();
    if let Err(msg) = wait_for_prompt_ready(&rx, &mut stderr_bytes, deadline) {
        let _ = child.kill();
        let _ = child.wait();
        panic!("{msg}");
    }

    if let Some(hook) = while_prompting {
        hook();
    }

    main_writer.write_all(input).unwrap();
    main_writer.flush().unwrap();

    let status = loop {
        while let Ok(chunk) = rx.try_recv() {
            stderr_bytes.extend(chunk);
        }
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "command timed out; stderr so far: {}",
                String::from_utf8_lossy(&stderr_bytes)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(main_writer);
    while let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
        stderr_bytes.extend(chunk);
    }
    let stdout = String::from_utf8(stdout_handle.join().unwrap()).unwrap();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    (status.code().unwrap_or(-1), stdout, stderr)
}

#[cfg(unix)]
fn run_in_pty(home: &Path, args: &[&str], input: &[u8]) -> (i32, String, String) {
    run_in_pty_with_hook(home, args, input, None)
}

#[cfg(unix)]
#[test]
fn wait_for_prompt_ready_waits_past_partial_menu_and_split_marker() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let (tx, rx) = mpsc::channel();
    tx.send(b"Choose a terminal state:\n  1".to_vec()).unwrap();
    drop(tx);
    let mut partial = Vec::new();
    let err = wait_for_prompt_ready(&rx, &mut partial, Instant::now() + Duration::from_secs(2))
        .unwrap_err();
    assert!(err.contains("Choose a terminal state:\n  1"), "{err}");

    let (tx, rx) = mpsc::channel();
    tx.send(b"Choose a terminal state:\n  1".to_vec()).unwrap();
    tx.send(b") shipped\n  2) wontfix\n  state \xe2\x80".to_vec())
        .unwrap();
    tx.send(b"\xba ".to_vec()).unwrap();
    drop(tx);
    let mut full = Vec::new();
    wait_for_prompt_ready(&rx, &mut full, Instant::now() + Duration::from_secs(2)).unwrap();

    let rendered = String::from_utf8(full).unwrap();
    assert!(
        rendered.contains("1) shipped")
            && rendered.contains("2) wontfix")
            && rendered.ends_with(TERMINAL_PROMPT_READY),
        "{rendered:?}"
    );
}

#[cfg(unix)]
#[test]
fn done_tty_prompts_for_multiple_terminals_supports_retry_batch_json_cancel_and_checks() {
    let f = Fixture::new();
    f.add_project(
        "multi",
        "MUL",
        "states = [\"todo\", \"doing\", \"shipped\", \"wontfix\"]\ninitial = \"todo\"\nterminal = [\"shipped\", \"wontfix\"]\n\
         [workflow.transitions]\ntodo = [\"doing\", \"shipped\"]\ndoing = [\"shipped\", \"wontfix\"]\n",
    );
    f.ok(&["--project", "multi", "add", "Batch one"]);
    f.ok(&["--project", "multi", "add", "Batch two"]);
    f.ok(&["--project", "multi", "mv", "MUL-1", "doing"]);
    f.ok(&["--project", "multi", "mv", "MUL-2", "doing"]);

    let (code, stdout, stderr) = run_in_pty(
        &f.home(),
        &["--project", "multi", "done", "MUL-1", "MUL-2"],
        b"\nnope\n2\n",
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "MUL-1 -> wontfix\nMUL-2 -> wontfix\n");
    assert!(
        stderr.contains("1) shipped") && stderr.contains("2) wontfix"),
        "{stderr}"
    );
    assert!(stderr.contains("unknown terminal state `nope`"), "{stderr}");
    assert_eq!(f.state("multi", "MUL-1"), "wontfix");
    assert_eq!(f.state("multi", "MUL-2"), "wontfix");

    f.ok(&["--project", "multi", "add", "Json task"]);
    let (code, stdout, stderr) = run_in_pty(
        &f.home(),
        &["--project", "multi", "done", "MUL-3", "--json"],
        b"shipped\n",
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["tasks"][0]["key"], "MUL-3");
    assert_eq!(parsed["tasks"][0]["state"], "shipped");

    f.ok(&["--project", "multi", "add", "Cancel task"]);
    let (code, stdout, stderr) = run_in_pty_with_hook(
        &f.home(),
        &["--project", "multi", "done", "MUL-4"],
        b"\x04",
        Some(&|| {
            assert_eq!(f.state("multi", "MUL-4"), "todo");
        }),
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("nothing was changed"), "{stderr}");
    assert_eq!(f.state("multi", "MUL-4"), "todo");

    let (code, _stdout, stderr) = run_in_pty(
        &f.home(),
        &["--project", "multi", "done", "MUL-4"],
        b"wontfix\n",
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(
        stderr.contains("todo") && stderr.contains("wontfix"),
        "{stderr}"
    );
    assert_eq!(f.state("multi", "MUL-4"), "todo");

    f.ok(&[
        "--project",
        "multi",
        "add",
        "Open child",
        "--parent",
        "MUL-4",
    ]);
    let (code, _stdout, stderr) = run_in_pty(
        &f.home(),
        &["--project", "multi", "done", "MUL-4"],
        b"shipped\n",
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(
        stderr.contains("cannot close MUL-4") && stderr.contains("MUL-5"),
        "{stderr}"
    );
    assert_eq!(f.state("multi", "MUL-4"), "todo");

    let (code, stdout, stderr) = run_in_pty(
        &f.home(),
        &["--project", "multi", "done", "MUL-4", "--force"],
        b"shipped\n",
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "MUL-4 -> shipped\n");
    assert_eq!(f.state("multi", "MUL-4"), "shipped");
}

#[cfg(unix)]
fn swap_markdown_keys(folder: &Path, key_a: &str, key_b: &str) {
    let from_a = format!("key: {key_a}\n");
    let from_b = format!("key: {key_b}\n");
    let mut swapped = 0usize;
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let next = if raw.contains(&from_a) {
            swapped += 1;
            raw.replacen(&from_a, &from_b, 1)
        } else if raw.contains(&from_b) {
            swapped += 1;
            raw.replacen(&from_b, &from_a, 1)
        } else {
            continue;
        };
        std::fs::write(&path, next).unwrap();
    }
    assert_eq!(swapped, 2);
}

#[cfg(unix)]
fn task_state_by_title(f: &Fixture, project: &str, title: &str) -> (String, String) {
    let raw = f.ok(&["--project", project, "ls", "--all", "--json"]);
    let value: Value = serde_json::from_str(&raw).unwrap();
    let task = value["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["title"].as_str() == Some(title))
        .unwrap();
    (
        task["key"].as_str().unwrap().to_string(),
        task["state"].as_str().unwrap().to_string(),
    )
}

#[cfg(unix)]
#[test]
fn done_tty_refuses_key_reassignment_while_prompt_is_unlocked() {
    let f = Fixture::new();
    let folder = f.add_project(
        "swap",
        "SWP",
        "states = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]",
    );
    f.ok(&["--project", "swap", "add", "alpha"]);
    f.ok(&["--project", "swap", "add", "beta"]);
    f.ok(&["--project", "swap", "add", "charlie"]);

    let (code, stdout, stderr) = run_in_pty_with_hook(
        &f.home(),
        &["--project", "swap", "done", "SWP-1"],
        b"shipped\n",
        Some(&|| {
            swap_markdown_keys(&folder, "SWP-1", "SWP-3");
            f.ok(&["--project", "swap", "ls"]);
        }),
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("SWP-1")
            && stderr.contains("reassigned")
            && stderr.contains("nothing was changed")
            && stderr.contains("retry"),
        "{stderr}"
    );
    assert_eq!(
        task_state_by_title(&f, "swap", "alpha"),
        ("SWP-3".into(), "open".into())
    );
    assert_eq!(
        task_state_by_title(&f, "swap", "charlie"),
        ("SWP-1".into(), "open".into())
    );

    let (code, stdout, stderr) = run_in_pty_with_hook(
        &f.home(),
        &["--project", "swap", "done", "SWP-1", "--force"],
        b"shipped\n",
        Some(&|| {
            swap_markdown_keys(&folder, "SWP-1", "SWP-3");
            f.ok(&["--project", "swap", "ls"]);
        }),
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("SWP-1") && stderr.contains("reassigned") && stderr.contains("retry"),
        "{stderr}"
    );
    assert_eq!(
        task_state_by_title(&f, "swap", "alpha"),
        ("SWP-1".into(), "open".into())
    );
    assert_eq!(
        task_state_by_title(&f, "swap", "charlie"),
        ("SWP-3".into(), "open".into())
    );

    let (code, stdout, stderr) = run_in_pty_with_hook(
        &f.home(),
        &["--project", "swap", "done", "SWP-1", "SWP-2"],
        b"shipped\n",
        Some(&|| {
            swap_markdown_keys(&folder, "SWP-2", "SWP-3");
            f.ok(&["--project", "swap", "ls"]);
        }),
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("SWP-2")
            && stderr.contains("reassigned")
            && stderr.contains("nothing was changed")
            && stderr.contains("retry"),
        "{stderr}"
    );
    assert_eq!(
        task_state_by_title(&f, "swap", "alpha"),
        ("SWP-1".into(), "open".into())
    );
    assert_eq!(
        task_state_by_title(&f, "swap", "beta"),
        ("SWP-3".into(), "open".into())
    );
    assert_eq!(
        task_state_by_title(&f, "swap", "charlie"),
        ("SWP-2".into(), "open".into())
    );
}
