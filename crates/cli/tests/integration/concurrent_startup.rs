use crate::shared;

use rusqlite::Connection;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Barrier, Mutex};
use std::time::{Duration, Instant};

static TEST_SERIAL: Mutex<()> = Mutex::new(());

fn setup_template_home(root: &Path, projects: usize) -> std::path::PathBuf {
    let home = root.join("template-home");
    fs::create_dir_all(&home).unwrap();
    for idx in 0..projects {
        let project_dir = root.join(format!("proj-{idx}"));
        fs::create_dir_all(&project_dir).unwrap();
        let output = shared::cadet(&home)
            .args([
                "project",
                "add",
                &format!("p{idx}"),
                "--path",
                project_dir.to_str().unwrap(),
                "--prefix",
                &format!("P{idx}"),
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "project add failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    home
}

fn clone_home(template: &Path, dest: &Path) {
    fs::create_dir_all(dest).unwrap();
    fs::copy(template.join("config.toml"), dest.join("config.toml")).unwrap();
}

fn run_concurrent_ls(home: &Path, projects: usize, per_project: usize) {
    let total = projects * per_project;
    let start = Barrier::new(total);
    std::thread::scope(|scope| {
        for idx in 0..total {
            let project = format!("p{}", idx % projects);
            let start = &start;
            scope.spawn(move || {
                start.wait();
                let output = shared::cadet(home)
                    .args(["ls", "--project", &project])
                    .stdin(Stdio::null())
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "cadet ls --project {project} failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            });
        }
    });
}

#[test]
fn simultaneous_starts_on_missing_index_succeed() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let template = setup_template_home(dir.path(), 4);

    for round in 0..20 {
        let home = dir.path().join(format!("fresh-{round}"));
        clone_home(&template, &home);
        assert!(!home.join("index.db").exists());
        run_concurrent_ls(&home, 4, 2);

        let conn = Connection::open(home.join("index.db")).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }
}

#[test]
fn simultaneous_starts_on_existing_index_succeed() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let template = setup_template_home(dir.path(), 4);
    let home = dir.path().join("warm");
    clone_home(&template, &home);

    let seed = shared::cadet(&home)
        .args(["ls", "--project", "p0"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        seed.status.success(),
        "seed failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );
    assert!(home.join("index.db").exists());

    for _ in 0..5 {
        run_concurrent_ls(&home, 4, 2);
    }
}

#[test]
fn startup_on_held_lock_fails_within_busy_timeout() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let template = setup_template_home(dir.path(), 1);
    let home = dir.path().join("locked");
    clone_home(&template, &home);

    let holder = Connection::open(home.join("index.db")).unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE;").unwrap();

    let started = Instant::now();
    let output = shared::cadet(&home)
        .args(["ls", "--project", "p0"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let elapsed = started.elapsed();

    holder.execute_batch("COMMIT;").unwrap();

    assert!(
        !output.status.success(),
        "expected locked startup to fail, stdout={}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("database is locked"),
        "expected database is locked error, got: {stderr}"
    );
    assert!(
        elapsed >= Duration::from_millis(4_500) && elapsed < Duration::from_millis(9_000),
        "expected locked startup to wait near 5s busy_timeout, waited {elapsed:?}"
    );
}
