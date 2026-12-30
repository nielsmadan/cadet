use cadet_app::*;
use cadet_backend_local_db::LocalDbBackend;
use cadet_backend_markdown::MarkdownBackend;
use cadet_store_sqlite::SqliteIndex;

const CFG: &str = r#"
[project]
id = "p"
name = "P"
prefix = "P"
[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[[fields]]
name = "estimate"
type = "int"
"#;

struct Fixture {
    _vault: tempfile::TempDir,
    _repo: tempfile::TempDir,
    app: App,
    vault_path: std::path::PathBuf,
    repo_dir: std::path::PathBuf,
}

impl Fixture {
    /// A second `App` over the same vault and the same git repo, but with a
    /// brand-new index. This is what deleting `index.db` actually looks like
    /// — unlike `App::clear_index`, which deliberately preserves the
    /// high-water mark and so cannot exercise the "rebuild from the backend
    /// alone" path (spec §1).
    fn with_a_deleted_index(&self) -> App {
        App::new(
            Box::new(MarkdownBackend::new(self.vault_path.clone())),
            SqliteIndex::open_in_memory().unwrap(),
            Some(GitNet::new(self.repo_dir.clone(), self.vault_path.clone())),
            "p".into(),
        )
    }
}

fn rewrite_due_line(f: &Fixture, filename: &str, due_line: &str) {
    let path = f.vault_path.join(filename);
    let src = std::fs::read_to_string(&path).unwrap();
    let edited = src.replacen("state: todo\n", &format!("state: todo\n{due_line}"), 1);
    assert_ne!(src, edited, "the fixture must actually gain a `due` line");
    std::fs::write(&path, edited).unwrap();
}

fn task_file(uid: &str, key_number: u32, title: &str, created: &str) -> String {
    format!(
        "---\nuid: {uid}\nkey: P-{key_number}\ntitle: {title}\nstate: todo\ncreated: {created}\nupdated: {created}\n---\n"
    )
}

fn plant_task_file(
    f: &Fixture,
    filename: &str,
    uid: &str,
    key_number: u32,
    title: &str,
    created: &str,
) {
    std::fs::write(
        f.vault_path.join(filename),
        task_file(uid, key_number, title, created),
    )
    .unwrap();
}

fn markdown_file_count(f: &Fixture) -> usize {
    std::fs::read_dir(&f.vault_path)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .and_then(|e| e.to_str())
                == Some("md")
        })
        .count()
}

fn held_back_at_the_ceiling(title: &str) -> String {
    format!(
        "moving 1 duplicate(s) needs more task key numbers than the 0 left above 4294967295 — \
         `{title}` is held back from the list until that is resolved"
    )
}

fn held_back_one_below_the_ceiling(title: &str) -> String {
    format!(
        "moving 2 duplicate(s) needs more task key numbers than the 1 left above 4294967294 — \
         `{title}` is held back from the list until that is resolved"
    )
}

fn keeps_the_duplicate_key_at_the_ceiling(title: &str) -> String {
    format!(
        "moving 1 duplicate(s) off P-4294967295 needs more task key numbers than the 0 left \
         above 4294967295 — `{title}` keeps the duplicate key until that is resolved"
    )
}

fn assert_key_space_exhausted(err: &AppError, exhausted: u32) {
    match err {
        AppError::KeySpaceExhausted {
            project,
            exhausted: actual,
        } => {
            assert_eq!(project.as_str(), "p");
            assert_eq!(*actual, exhausted);
        }
        other => panic!("expected KeySpaceExhausted, got {other:?}"),
    }
}

fn fixture() -> Fixture {
    let vault = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(vault.path().join("project.toml"), CFG).unwrap();
    let backend = MarkdownBackend::new(vault.path().to_path_buf());
    let index = SqliteIndex::open_in_memory().unwrap();
    let repo_dir = repo.path().join("r.git");
    let git = GitNet::new(repo_dir.clone(), vault.path().to_path_buf());
    git.ensure_init().unwrap();
    let vault_path = vault.path().to_path_buf();
    Fixture {
        _vault: vault,
        _repo: repo,
        app: App::new(Box::new(backend), index, Some(git), "p".into()),
        vault_path,
        repo_dir,
    }
}

/// Identical to `fixture()` except the safety net is absent, as a backend
/// with no work tree (e.g. a SQLite-backed project) always is: there is
/// nothing for git to hold, so the `App` is built with `None` rather than a
/// `GitNet` over a repo that was never meant to exist.
fn fixture_without_git() -> Fixture {
    let vault = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(vault.path().join("project.toml"), CFG).unwrap();
    let backend = MarkdownBackend::new(vault.path().to_path_buf());
    let index = SqliteIndex::open_in_memory().unwrap();
    let repo_dir = repo.path().join("r.git");
    let vault_path = vault.path().to_path_buf();
    Fixture {
        _vault: vault,
        _repo: repo,
        app: App::new(Box::new(backend), index, None, "p".into()),
        vault_path,
        repo_dir,
    }
}

/// Commits directly against the fixture's repo, bypassing `App` entirely —
/// used to simulate a change that lands in its own git commit, independent
/// of any `App` write path, so a later `undo` (which only reverts the most
/// recent commit) cannot accidentally touch it.
fn commit_raw(repo_dir: &std::path::Path, work_tree: &std::path::Path, message: &str) {
    let add = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo_dir)
        .arg("--work-tree")
        .arg(work_tree)
        .args(["add", "--all"])
        .output()
        .unwrap();
    assert!(add.status.success());
    let commit = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo_dir)
        .arg("--work-tree")
        .arg(work_tree)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "commit",
            "--no-gpg-sign",
            "-m",
            message,
        ])
        .output()
        .unwrap();
    assert!(commit.status.success());
}

#[test]
fn add_allocates_sequential_keys() {
    let f = fixture();
    let a = f.app.add("first").unwrap();
    let b = f.app.add("second").unwrap();
    assert_eq!(a.key.to_string(), "P-1");
    assert_eq!(b.key.to_string(), "P-2");
}

#[test]
fn keys_are_not_reused_after_deletion() {
    let f = fixture();
    let a = f.app.add("first").unwrap();
    f.app.delete(&a.key).unwrap();
    let b = f.app.add("second").unwrap();
    assert_eq!(
        b.key.to_string(),
        "P-2",
        "keys must never be reused (spec §5)"
    );
}

/// Spec §5: high-water is the max over the keys live in the snapshot, the
/// stored high-water mark, and quarantined files' keys — not the stored mark
/// alone. Deleting the index takes the stored mark with it, so a mint after a
/// rebuild has nothing but the snapshot to go on.
#[test]
fn a_mint_after_the_index_is_deleted_does_not_reuse_a_key() {
    let f = fixture();
    f.app.add("one").unwrap();
    f.app.add("two").unwrap();

    let rebuilt = f.with_a_deleted_index();
    rebuilt.reconcile(0).unwrap();
    let third = rebuilt.add("three").unwrap();

    let keys: Vec<String> = rebuilt
        .list(true)
        .unwrap()
        .iter()
        .map(|t| t.key.to_string())
        .collect();
    let unique: std::collections::BTreeSet<&String> = keys.iter().collect();
    assert_eq!(
        unique.len(),
        keys.len(),
        "keys must never be reused (spec §5), got {keys:?}"
    );
    assert_eq!(third.key.to_string(), "P-3");
}

/// The other half of the same defect: the very first sync from another
/// device. The backend already carries P-1 and P-2; this device's index has
/// never allocated anything.
#[test]
fn a_mint_after_adopting_foreign_files_does_not_reuse_a_key() {
    let f = fixture();
    for (n, title) in [(1, "alpha"), (2, "beta")] {
        std::fs::write(
            f.vault_path.join(format!("{title}.md")),
            format!(
                "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5F0{n}\nkey: P-{n}\ntitle: {title}\nstate: todo\n---\n"
            ),
        )
        .unwrap();
    }
    f.app.reconcile(0).unwrap();
    let fresh = f.app.add("mine").unwrap();
    let keys: Vec<String> = f
        .app
        .list(true)
        .unwrap()
        .iter()
        .map(|t| t.key.to_string())
        .collect();
    let unique: std::collections::BTreeSet<&String> = keys.iter().collect();
    assert_eq!(
        unique.len(),
        keys.len(),
        "an adopted foreign key must raise the high-water mark, got {keys:?}"
    );
    assert_eq!(fresh.key.to_string(), "P-3");
}

#[test]
fn add_fails_when_task_key_numbers_are_exhausted() {
    let f = fixture();
    plant_task_file(
        &f,
        "max.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F50",
        u32::MAX,
        "max",
        "2026-01-01T00:00:00Z",
    );
    f.app.reconcile(0).unwrap();

    let err = f.app.add("mine").unwrap_err();
    assert_key_space_exhausted(&err, u32::MAX);
    assert_eq!(
        err.to_string(),
        "project `p` has no task key numbers left: the next key would have to be above \
         4294967295, the largest a key number can be"
    );
    assert_eq!(markdown_file_count(&f), 1);
    let tasks = f.app.list(true).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].key.to_string(), "P-4294967295");
}

#[test]
fn add_one_below_the_largest_task_key_number_succeeds() {
    let f = fixture();
    plant_task_file(
        &f,
        "almost.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F51",
        u32::MAX - 1,
        "almost",
        "2026-01-01T00:00:00Z",
    );
    f.app.reconcile(0).unwrap();

    let added = f.app.add("mine").unwrap();
    assert_eq!(added.key, cadet_core::TaskKey::new("P", u32::MAX));
}

/// Two devices that have not synced can both allocate P-1. Both tasks are
/// legitimate: the later one is renumbered and records `renumbered_from`
/// (spec §5), and until then neither is unreachable.
#[test]
fn two_tasks_claiming_one_key_are_renumbered() {
    let f = fixture();
    for (n, title, created) in [
        (1, "mine", "2026-01-01T00:00:00Z"),
        (2, "theirs", "2026-01-02T00:00:00Z"),
    ] {
        std::fs::write(
            f.vault_path.join(format!("{title}.md")),
            format!(
                "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5F0{n}\nkey: P-1\ntitle: {title}\nstate: todo\ncreated: {created}\nupdated: {created}\n---\n"
            ),
        )
        .unwrap();
    }

    // First observation: the collision is recorded, no file is written yet.
    let r = f.app.reconcile(0).unwrap();
    assert_eq!(
        r.pending_renumber, 1,
        "§5: never mutate on first observation"
    );
    assert_eq!(r.renumbered, 0);
    assert!(
        std::fs::read_to_string(f.vault_path.join("theirs.md"))
            .unwrap()
            .contains("key: P-1"),
        "no file may be rewritten on first observation"
    );
    // Both tasks are reachable regardless — that is the point of resolving.
    let keys: Vec<String> = f
        .app
        .list(true)
        .unwrap()
        .iter()
        .map(|t| t.key.to_string())
        .collect();
    assert_eq!(keys.len(), 2);
    let unique: std::collections::BTreeSet<&String> = keys.iter().collect();
    assert_eq!(
        unique.len(),
        2,
        "both tasks must be reachable, got {keys:?}"
    );

    // After the grace period the loser's file is rewritten.
    let r = f.app.reconcile(60_001).unwrap();
    assert_eq!(r.renumbered, 1);
    let loser = std::fs::read_to_string(f.vault_path.join("theirs.md")).unwrap();
    assert!(
        loser.contains("key: P-2"),
        "unexpected loser file:\n{loser}"
    );
    assert!(
        loser.contains("renumbered_from: P-1"),
        "the loser must record the key it gave up:\n{loser}"
    );
    let keeper = std::fs::read_to_string(f.vault_path.join("mine.md")).unwrap();
    assert!(
        keeper.contains("key: P-1"),
        "the earlier-created task keeps the key:\n{keeper}"
    );
    assert!(!keeper.contains("renumbered_from"));

    // Settled: no further churn, and a later mint does not collide.
    let r = f.app.reconcile(120_000).unwrap();
    assert_eq!(r.renumbered, 0);
    assert_eq!(r.pending_renumber, 0);
    assert_eq!(f.app.add("third").unwrap().key.to_string(), "P-3");
}

#[test]
fn duplicate_tasks_warn_and_keep_one_listed_when_key_numbers_are_exhausted() {
    let f = fixture();
    let planted = [
        (
            "mine.md",
            "01ARZ3NDEKTSV4RRFFQ69G5F52",
            "mine",
            "2026-01-01T00:00:00Z",
        ),
        (
            "theirs.md",
            "01ARZ3NDEKTSV4RRFFQ69G5F53",
            "theirs",
            "2026-01-02T00:00:00Z",
        ),
    ];
    for (filename, uid, title, created) in planted {
        plant_task_file(&f, filename, uid, u32::MAX, title, created);
    }

    f.app.reconcile(0).unwrap();

    let listed: Vec<String> = f
        .app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|s| s.title)
        .collect();
    assert_eq!(listed, vec!["mine".to_string()]);

    let warnings = f.app.drain_warnings();
    for title in ["mine", "theirs"] {
        assert!(
            warnings.contains(&keeps_the_duplicate_key_at_the_ceiling(title)),
            "the exhaustion must name every member of the duplicate group, got {warnings:?}"
        );
    }
    assert!(
        warnings.contains(
            &"2 tasks claim key P-4294967295 — `theirs` is hidden from the list until that \
              is resolved"
                .to_string()
        ),
        "the hidden row must also be reported as a duplicate, got {warnings:?}"
    );

    for (filename, uid, title, created) in planted {
        assert_eq!(
            std::fs::read_to_string(f.vault_path.join(filename)).unwrap(),
            task_file(uid, u32::MAX, title, created),
            "a warned duplicate must leave {filename} byte-for-byte as it was planted"
        );
    }
}

#[test]
fn a_duplicate_group_that_fits_is_resolved_while_a_larger_one_keeps_its_key() {
    let f = fixture();
    let planted = [
        (
            "anchor.md",
            "01ARZ3NDEKTSV4RRFFQ69G5FB0",
            u32::MAX - 2,
            "anchor",
            "2026-01-01T00:00:00Z",
        ),
        (
            "pair-one.md",
            "01ARZ3NDEKTSV4RRFFQ69G5FB1",
            4,
            "pair one",
            "2026-01-01T00:00:00Z",
        ),
        (
            "pair-two.md",
            "01ARZ3NDEKTSV4RRFFQ69G5FB2",
            4,
            "pair two",
            "2026-01-02T00:00:00Z",
        ),
        (
            "trio-one.md",
            "01ARZ3NDEKTSV4RRFFQ69G5FB3",
            5,
            "trio one",
            "2026-01-01T00:00:00Z",
        ),
        (
            "trio-two.md",
            "01ARZ3NDEKTSV4RRFFQ69G5FB4",
            5,
            "trio two",
            "2026-01-02T00:00:00Z",
        ),
        (
            "trio-three.md",
            "01ARZ3NDEKTSV4RRFFQ69G5FB5",
            5,
            "trio three",
            "2026-01-03T00:00:00Z",
        ),
    ];
    for (filename, uid, key, title, created) in planted {
        plant_task_file(&f, filename, uid, key, title, created);
    }

    // `anchor` leaves exactly two numbers free: the pair needs one, the trio needs two.
    f.app.reconcile(0).unwrap();
    f.app.drain_warnings();
    let report = f.app.reconcile(60_001).unwrap();
    assert_eq!(report.renumbered, 1);
    assert_eq!(report.held_from_list, 2);

    let moved = std::fs::read_to_string(f.vault_path.join("pair-two.md")).unwrap();
    assert!(
        moved.contains("key: P-4294967294"),
        "the group that fits must spend the first free number:\n{moved}"
    );
    assert!(
        moved.contains("renumbered_from: P-4"),
        "the renumbered file must record the key it gave up:\n{moved}"
    );

    for (filename, uid, key, title, created) in planted {
        if filename == "pair-two.md" {
            continue;
        }
        assert_eq!(
            std::fs::read_to_string(f.vault_path.join(filename)).unwrap(),
            task_file(uid, key, title, created),
            "{filename} must still carry the key it was planted with"
        );
    }

    let keeps = |title: &str| {
        format!(
            "moving 2 duplicate(s) off P-5 needs more task key numbers than the 1 left above \
             4294967294 — `{title}` keeps the duplicate key until that is resolved"
        )
    };
    let hidden = |title: &str| {
        format!("3 tasks claim key P-5 — `{title}` is hidden from the list until that is resolved")
    };
    let mut warnings = f.app.drain_warnings();
    warnings.sort();
    assert_eq!(
        warnings,
        vec![
            hidden("trio three"),
            hidden("trio two"),
            keeps("trio one"),
            keeps("trio three"),
            keeps("trio two"),
        ]
    );

    let mut listed: Vec<(String, String)> = f
        .app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|s| (s.title, s.key.to_string()))
        .collect();
    listed.sort();
    assert_eq!(
        listed,
        vec![
            ("anchor".to_string(), "P-4294967293".to_string()),
            ("pair one".to_string(), "P-4".to_string()),
            ("pair two".to_string(), "P-4294967294".to_string()),
            ("trio one".to_string(), "P-5".to_string()),
        ]
    );
}

#[test]
fn list_returns_non_terminal_tasks() {
    let f = fixture();
    let a = f.app.add("open one").unwrap();
    f.app.add("open two").unwrap();
    f.app.set_state(&a.key, "done").unwrap();
    let open = f.app.list(false).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].title, "open two");
    assert_eq!(f.app.list(true).unwrap().len(), 2);
}

#[test]
fn a_hand_written_note_is_pending_before_the_grace_period() {
    let f = fixture();
    std::fs::write(
        f.vault_path.join("note.md"),
        "---\nstate: todo\ntitle: Hand made\n---\nx\n",
    )
    .unwrap();
    let r = f.app.reconcile(0).unwrap();
    assert_eq!(r.pending_adoption, 1);
    assert_eq!(r.adopted, 0);
    assert!(f.app.list(false).unwrap().is_empty());
}

#[test]
fn a_hand_written_note_is_adopted_after_the_grace_period() {
    let f = fixture();
    std::fs::write(
        f.vault_path.join("note.md"),
        "---\nstate: todo\ntitle: Hand made\n---\nx\n",
    )
    .unwrap();
    f.app.reconcile(0).unwrap();
    let r = f.app.reconcile(60_001).unwrap();
    assert_eq!(r.adopted, 1);
    let raw = std::fs::read_to_string(f.vault_path.join("note.md")).unwrap();
    assert!(raw.contains("uid: "), "adoption must write uid back");
    assert!(raw.contains("key: P-"), "adoption must write key back");
    assert!(raw.contains("Hand made"), "the original title must survive");
}

#[test]
fn hand_written_note_adoption_is_held_when_task_key_numbers_are_exhausted() {
    let f = fixture();
    plant_task_file(
        &f,
        "max.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F54",
        u32::MAX,
        "max",
        "2026-01-01T00:00:00Z",
    );
    let note = "---\nstate: todo\ntitle: Hand made\n---\nx\n";
    std::fs::write(f.vault_path.join("note.md"), note).unwrap();
    let unadopted = "no task key number is left above 4294967295 — note.md stays unadopted until \
                     that is resolved"
        .to_string();

    f.app.reconcile(0).unwrap();
    f.app.drain_warnings();

    for now in [60_001, 60_002] {
        let r = f.app.reconcile(now).unwrap();
        assert_eq!(r.adopted, 0, "the note must not be adopted at t={now}");
        // A cleared pending row would restart the grace period here, and this
        // pass would be counting the note as newly pending instead.
        assert_eq!(
            r.pending_adoption, 0,
            "the pending row must have survived at t={now}"
        );
        assert_eq!(
            f.app.drain_warnings(),
            vec![unadopted.clone()],
            "the hold must be reported on every pass"
        );
        assert_eq!(
            std::fs::read_to_string(f.vault_path.join("note.md")).unwrap(),
            note
        );
        let listed: Vec<String> = f
            .app
            .list(true)
            .unwrap()
            .into_iter()
            .map(|s| s.title)
            .collect();
        assert_eq!(listed, vec!["max".to_string()]);
    }
}

#[test]
fn a_pending_note_adopts_after_the_grace_period_even_when_polled() {
    let f = fixture();
    std::fs::write(
        f.vault_path.join("note.md"),
        "---\nstate: todo\ntitle: Hand made\n---\nx\n",
    )
    .unwrap();
    // Poll repeatedly inside the grace window, as running `cadet ls` more
    // than once a minute would. Each poll must not restart the clock.
    for t in [0, 10_000, 20_000, 30_000, 40_000, 50_000, 59_000] {
        let r = f.app.reconcile(t).unwrap();
        assert_eq!(
            r.adopted, 0,
            "must not adopt before the grace period, t={t}"
        );
    }
    let r = f.app.reconcile(60_001).unwrap();
    assert_eq!(
        r.adopted, 1,
        "polling during the grace period must not have reset since_ms"
    );
}

#[test]
fn adopt_pending_bypasses_the_grace_period_for_a_hand_written_note() {
    let f = fixture();
    std::fs::write(
        f.vault_path.join("note.md"),
        "---\nstate: todo\ntitle: Hand made\n---\nx\n",
    )
    .unwrap();
    // Never polled before — `adopt_pending` still adopts immediately: the
    // explicit request is itself the confirmation the grace period waits for.
    let r = f.app.adopt_pending(0).unwrap();
    assert_eq!(r.adopted, 1);
    assert_eq!(f.app.list(true).unwrap().len(), 1);
}

#[test]
fn a_write_does_not_drop_another_task_that_is_mid_grace_period() {
    let f = fixture();
    let a = f.app.add("vanishing").unwrap();
    f.app.add("steady").unwrap();
    f.app.reconcile(0).unwrap();

    std::fs::remove_file(f.vault_path.join("vanishing.md")).unwrap();
    let r = f.app.reconcile(1_000).unwrap();
    assert_eq!(
        r.pending_deletion, 1,
        "the vanished task must start a grace period"
    );

    // An ordinary write, unrelated to the vanished task, made while it is
    // still mid grace period. `add`'s internal `refresh_cache` must not
    // silently drop it from the cache just because this scan doesn't see it.
    f.app.add("third task").unwrap();

    let tasks = f.app.list(true).unwrap();
    assert!(
        tasks.iter().any(|t| t.uid == a.uid.as_str()),
        "a task mid pending-deletion grace period must survive an unrelated write, got: {tasks:?}"
    );
    assert!(tasks.iter().any(|t| t.title == "steady"));
    assert!(tasks.iter().any(|t| t.title == "third task"));
}

#[test]
fn an_explicitly_removed_task_does_not_reappear() {
    let f = fixture();
    let a = f.app.add("delete me").unwrap();
    // Mirrors the real CLI: a reconcile always runs before a command
    // dispatches, so `entries` already knows this uid by the time `delete`
    // runs — exactly the condition that let the stale row linger before
    // this fix.
    f.app.reconcile(0).unwrap();
    f.app.delete(&a.key).unwrap();

    // Reconcile twice, both times well past what the deletion grace period
    // would have been had this gone through the inferred-absence path.
    let r1 = f.app.reconcile(1_000).unwrap();
    assert_eq!(
        r1.pending_deletion, 0,
        "an explicit delete must never enter the deletion grace period"
    );
    assert_eq!(
        r1.deleted, 0,
        "there is nothing left to (re)discover as deleted"
    );
    assert!(
        !f.app
            .list(true)
            .unwrap()
            .iter()
            .any(|t| t.uid == a.uid.as_str()),
        "the explicitly removed task must not be listed"
    );

    let r2 = f.app.reconcile(1_000 + 60_000 + 1).unwrap();
    assert_eq!(r2.pending_deletion, 0);
    assert_eq!(r2.deleted, 0);
    assert!(
        !f.app
            .list(true)
            .unwrap()
            .iter()
            .any(|t| t.uid == a.uid.as_str()),
        "the explicitly removed task must never reappear"
    );
}

/// `task_from_summary` reconstructs a placeholder `Task` from the cache for
/// any task the scan didn't observe this cycle (only pending deletion), so
/// it can round-trip back through `cache_tasks` without vanishing from
/// `list()` a full deletion cycle early. Now that `cache_tasks` persists
/// tags and custom fields (not just uid/key/title/state/due/priority), that
/// reconstruction has to carry them over too, or an unrelated write mid
/// grace period silently wipes them from the cache.
#[test]
fn a_task_mid_grace_period_keeps_its_tags_and_fields_through_a_cache_rebuild() {
    let f = fixture();
    std::fs::write(
        f.vault_path.join("tagged.md"),
        "---\nstate: todo\ntitle: Tagged\ntags: [home, errand]\n---\nx\n",
    )
    .unwrap();
    f.app.reconcile(0).unwrap();
    f.app.reconcile(60_001).unwrap();
    let before = f.app.list(true).unwrap();
    let tagged = before
        .iter()
        .find(|t| t.title == "Tagged")
        .expect("the hand-written note must have been adopted");
    assert_eq!(
        tagged.tags,
        vec!["home".to_string(), "errand".to_string()],
        "tags must be cached once the task is adopted"
    );

    let original_updated = tagged.updated.clone();
    std::fs::remove_file(f.vault_path.join("tagged.md")).unwrap();
    let r = f.app.reconcile(120_002).unwrap();
    assert_eq!(
        r.pending_deletion, 1,
        "the vanished task must start a grace period"
    );

    // An ordinary write, unrelated to the vanished task, made while it is
    // still mid grace period. This forces `cache_tasks` to rewrite the
    // whole project's cache from `cached_by_uid` (via `task_from_summary`)
    // union the freshly scanned tasks.
    f.app.add("unrelated").unwrap();

    let after = f.app.list(true).unwrap();
    let tagged_after = after
        .iter()
        .find(|t| t.title == "Tagged")
        .expect("a task mid pending-deletion grace period must survive an unrelated write");
    assert_eq!(tagged_after.updated, original_updated);
    assert_eq!(
        tagged_after.tags,
        vec!["home".to_string(), "errand".to_string()],
        "tags must survive a cache rebuild while the task is mid grace period"
    );
}

#[test]
fn removing_one_task_does_not_disturb_another_mid_grace_period() {
    let f = fixture();
    let vanishing = f.app.add("vanishing").unwrap();
    let doomed = f.app.add("doomed").unwrap();
    f.app.reconcile(0).unwrap();

    // `vanishing` disappears externally and starts its own grace period,
    // entirely unrelated to anything `delete` will do below.
    std::fs::remove_file(f.vault_path.join("vanishing.md")).unwrap();
    let r = f.app.reconcile(1_000).unwrap();
    assert_eq!(
        r.pending_deletion, 1,
        "the vanished task must start its own grace period"
    );
    assert!(
        f.app
            .list(true)
            .unwrap()
            .iter()
            .any(|t| t.uid == vanishing.uid.as_str()),
        "the vanished task must still be listed during its grace period"
    );

    // An explicit `cadet rm` of a completely different task.
    f.app.delete(&doomed.key).unwrap();

    let tasks = f.app.list(true).unwrap();
    assert!(
        tasks.iter().any(|t| t.uid == vanishing.uid.as_str()),
        "an unrelated explicit delete must not disturb another task's own grace period"
    );
    assert!(
        !tasks.iter().any(|t| t.uid == doomed.uid.as_str()),
        "the explicitly removed task must be gone immediately"
    );

    // The vanished task's own grace period must still run its normal,
    // untouched course.
    let r2 = f.app.reconcile(1_000 + 60_000 + 1).unwrap();
    assert_eq!(r2.deleted, 1);
    assert!(
        !f.app
            .list(true)
            .unwrap()
            .iter()
            .any(|t| t.uid == vanishing.uid.as_str())
    );
}

#[test]
fn undo_does_not_discard_another_tasks_pending_deletion() {
    let f = fixture();

    // Task A: removed by hand (as an external sync tool might) and
    // committed on its own, entirely independent of anything `undo` will
    // later revert. Reconciled into its own, independent pending-deletion
    // window.
    let _a = f.app.add("unrelated").unwrap();
    f.app.reconcile(0).unwrap();
    std::fs::remove_file(f.vault_path.join("unrelated.md")).unwrap();
    commit_raw(&f.repo_dir, &f.vault_path, "remove unrelated by hand");
    let r1 = f.app.reconcile(1_000).unwrap();
    assert_eq!(
        r1.pending_deletion, 1,
        "task A must start its own grace period"
    );
    assert!(
        f.app
            .list(true)
            .unwrap()
            .iter()
            .any(|t| t.title == "unrelated"),
        "task A must still be listed during its grace period"
    );

    // Task B: added through the ordinary `App::add` write path — its own
    // git commit, and its own `refresh_cache` call. `refresh_cache` must
    // now carry task A's placeholder forward too (that's the fix this
    // round), so this exercises the exact path `cadet add` followed by
    // `cadet undo` takes in practice, rather than sidestepping it.
    let _b = f.app.add("mistake").unwrap();
    assert!(
        f.app
            .list(true)
            .unwrap()
            .iter()
            .any(|t| t.title == "unrelated"),
        "an unrelated write must not have dropped task A mid-grace-period"
    );
    f.app.reconcile(1_500).unwrap();

    f.app.undo().unwrap();
    let r2 = f.app.reconcile_after_undo(2_000).unwrap();
    assert_eq!(r2.deleted, 1, "the undone task must be deleted immediately");
    assert_eq!(
        r2.pending_deletion, 1,
        "task A's unrelated pending deletion must still be tracked, not silently dropped"
    );

    let tasks = f.app.list(true).unwrap();
    assert!(
        tasks.iter().any(|t| t.title == "unrelated"),
        "an unrelated task's pending-deletion grace period must survive an unconnected undo"
    );
    assert!(
        !tasks.iter().any(|t| t.title == "mistake"),
        "the undone task must be gone"
    );

    // Advance well past task A's ORIGINAL grace-period baseline (since_ms
    // = 1_000). If the undo pass had reset or extended it, this would
    // either already have fired early or would still be pending here.
    let r3 = f.app.reconcile(1_000 + 60_000 + 1).unwrap();
    assert_eq!(
        r3.deleted, 1,
        "task A's own grace period must have run its normal, untouched course"
    );
}

#[test]
fn external_deletion_is_pending_then_applied() {
    let f = fixture();
    let a = f.app.add("doomed").unwrap();
    f.app.reconcile(0).unwrap();
    std::fs::remove_file(f.vault_path.join("doomed.md")).unwrap();

    let r1 = f.app.reconcile(1_000).unwrap();
    assert_eq!(r1.pending_deletion, 1);
    assert_eq!(f.app.list(false).unwrap().len(), 1, "not deleted yet");

    let r2 = f.app.reconcile(70_000).unwrap();
    assert_eq!(r2.deleted, 1);
    assert!(f.app.list(false).unwrap().is_empty());
    let _ = a;
}

#[test]
fn a_task_that_returns_then_vanishes_again_gets_a_fresh_grace_period() {
    let f = fixture();
    let a = f.app.add("flaky").unwrap();
    f.app.reconcile(0).unwrap();
    let path = f.vault_path.join("flaky.md");
    let saved = std::fs::read_to_string(&path).unwrap();

    // Vanishes — pending deletion recorded.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(f.app.reconcile(1_000).unwrap().pending_deletion, 1);

    // Returns — the pending-deletion record must be cleared.
    std::fs::write(&path, &saved).unwrap();
    f.app.reconcile(2_000).unwrap();

    // Vanishes again, long after the original absence. It must be PENDING again,
    // not deleted outright on the strength of the stale first timestamp.
    std::fs::remove_file(&path).unwrap();
    let r = f.app.reconcile(500_000).unwrap();
    assert_eq!(
        r.deleted, 0,
        "a stale pending-deletion record must not skip the grace period"
    );
    assert_eq!(r.pending_deletion, 1);
    let _ = a;
}

#[test]
fn a_mass_disappearance_is_rejected_rather_than_deleted() {
    let f = fixture();
    for i in 0..20 {
        f.app.add(&format!("task {i}")).unwrap();
    }
    f.app.reconcile(0).unwrap();
    for entry in std::fs::read_dir(&f.vault_path).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "md") {
            std::fs::remove_file(p).unwrap();
        }
    }
    let r = f.app.reconcile(1_000).unwrap();
    assert_eq!(
        r.scan_rejected,
        Some(RejectReason::SuspectedIncompleteScan),
        "a 100% drop must reject the scan"
    );
    assert_eq!(
        f.app.list(false).unwrap().len(),
        20,
        "nothing may be deleted"
    );
}

#[test]
fn index_rebuild_reproduces_the_same_state() {
    let f = fixture();
    f.app.add("one").unwrap();
    f.app.add("two").unwrap();
    let before = f.app.list(true).unwrap();

    f.app.clear_index().unwrap();
    f.app.reconcile(0).unwrap();
    let after = f.app.list(true).unwrap();

    assert_eq!(before.len(), after.len());
    for (a, b) in before.iter().zip(after.iter()) {
        assert_eq!(a.uid, b.uid);
        assert_eq!(a.key, b.key);
        assert_eq!(a.title, b.title);
    }
}

#[test]
fn an_external_rename_preserves_identity() {
    let f = fixture();
    let a = f.app.add("movable").unwrap();
    f.app.reconcile(0).unwrap();

    std::fs::rename(
        f.vault_path.join("movable.md"),
        f.vault_path.join("relocated.md"),
    )
    .unwrap();

    let r = f.app.reconcile(1_000).unwrap();
    assert_eq!(r.renamed, 1);

    let after = f.app.list(true).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].uid, a.uid.as_str());
    assert_eq!(after[0].key, a.key);
    assert_eq!(after[0].title, a.title);
}

/// §5 names this exact case: "closes the everyday failure where a rename
/// delivered mid-sync (create lands before delete) is read as a duplicate and
/// permanently renumbered". A copy is a first observation like any other, so
/// neither file may be touched until the grace period has run.
#[test]
fn an_external_copy_gets_a_fresh_identity_only_after_the_grace_period() {
    let f = fixture();
    let a = f.app.add("duplicatable").unwrap();
    f.app.reconcile(0).unwrap();

    let original = f.vault_path.join("duplicatable.md");
    let duplicate = f.vault_path.join("duplicatable-copy.md");
    std::fs::copy(&original, &duplicate).unwrap();
    let before = std::fs::read_to_string(&original).unwrap();

    let r = f.app.reconcile(1_000).unwrap();
    assert_eq!(r.copies, 0, "§5: never mutate on first observation");
    assert_eq!(r.pending_adoption, 1);
    assert_eq!(
        std::fs::read_to_string(&original).unwrap(),
        before,
        "the original must not lose its identity to a copy of itself"
    );
    assert_eq!(
        std::fs::read_to_string(&duplicate).unwrap(),
        before,
        "the copy must not be written to on first observation either"
    );
    let tasks = f.app.list(true).unwrap();
    assert_eq!(tasks.len(), 1, "the copy is not a task yet");
    assert_eq!(tasks[0].uid, a.uid.as_str());

    let r = f.app.reconcile(61_001).unwrap();
    assert_eq!(r.copies, 1);
    assert_eq!(
        std::fs::read_to_string(&original).unwrap(),
        before,
        "the file that held the uid first keeps it"
    );

    let tasks = f.app.list(true).unwrap();
    assert_eq!(
        tasks.len(),
        2,
        "the original and its copy must both be visible"
    );
    let copy = tasks
        .iter()
        .find(|t| t.uid != a.uid.as_str())
        .expect("the copy must have gotten a distinct uid");
    assert_ne!(copy.key, a.key, "the copy must have gotten a distinct key");

    let b = f.app.add("brand new").unwrap();
    assert_ne!(
        b.key, copy.key,
        "add() must not mint a key that collides with one the copy was given"
    );
    assert_ne!(b.key, a.key);
}

/// The rebuild half of the same defect: `cp -p` a task file, delete the
/// index, and the two files share a uid with nothing in the index to say so.
/// The incremental path produces two tasks; the rebuild path must not
/// produce one (spec §1 — you get back everything the backend has).
#[test]
fn a_duplicated_uid_survives_a_rebuild_instead_of_collapsing() {
    let f = fixture();
    let a = f.app.add("alpha").unwrap();
    std::fs::copy(
        f.vault_path.join("alpha.md"),
        f.vault_path.join("alpha-copy.md"),
    )
    .unwrap();

    let rebuilt = f.with_a_deleted_index();
    rebuilt.reconcile(0).unwrap();
    assert_eq!(
        rebuilt.list(true).unwrap().len(),
        1,
        "the copy waits out its grace period first"
    );
    rebuilt.reconcile(61_001).unwrap();

    let tasks = rebuilt.list(true).unwrap();
    assert_eq!(
        tasks.len(),
        2,
        "a rebuild must not silently swallow a file, got {tasks:?}"
    );
    assert!(tasks.iter().any(|t| t.uid == a.uid.as_str()));
    assert!(tasks.iter().any(|t| t.uid != a.uid.as_str()));
}

/// Finding 6: `Copy` must retire the pending record it just consumed. Paths,
/// unlike uids, are reused — a stale row grants whatever file lands here next
/// an adoption with no grace period at all.
#[test]
fn a_path_reused_after_a_copy_does_not_inherit_instant_adoption() {
    let f = fixture();
    f.app.add("original").unwrap();
    let copy_path = f.vault_path.join("original-copy.md");
    std::fs::copy(f.vault_path.join("original.md"), &copy_path).unwrap();
    f.app.reconcile(0).unwrap();
    assert_eq!(f.app.reconcile(61_001).unwrap().copies, 1);

    // The copy is deleted and a brand-new hand-written note takes its path.
    std::fs::remove_file(&copy_path).unwrap();
    std::fs::write(&copy_path, "---\nstate: todo\ntitle: Successor\n---\n").unwrap();

    let r = f.app.reconcile(62_000).unwrap();
    assert_eq!(
        r.adopted, 0,
        "a stale pending row must not grant instant adoption at a reused path"
    );
    assert_eq!(r.pending_adoption, 1);
}

#[test]
fn a_path_reused_after_adopting_an_existing_uid_does_not_inherit_instant_adoption() {
    let f = fixture();
    let note = "---\nstate: todo\ntitle: Hand made\n---\nx\n";
    let note_path = f.vault_path.join("note.md");
    std::fs::write(&note_path, note).unwrap();
    assert_eq!(f.app.reconcile(0).unwrap().pending_adoption, 1);

    plant_task_file(
        &f,
        "note.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F42",
        7,
        "Identified",
        "2026-01-01T00:00:00Z",
    );
    assert_eq!(f.app.reconcile(1_000).unwrap().adopted, 1);
    assert!(
        std::fs::read_to_string(&note_path)
            .unwrap()
            .contains("uid: 01ARZ3NDEKTSV4RRFFQ69G5F42"),
        "the uid the file arrived with is the identity that gets registered"
    );

    // Byte-identical to the first note on purpose: a pending row only grants
    // instant adoption while the revision it recorded still matches.
    std::fs::write(&note_path, note).unwrap();
    assert_eq!(
        f.app.reconcile(100_000).unwrap().pending_adoption,
        1,
        "the successor at this path starts its own grace period"
    );
    assert_eq!(f.app.reconcile(159_000).unwrap().pending_adoption, 1);
    assert_eq!(f.app.reconcile(160_001).unwrap().adopted, 1);
}

/// A backend that reports every scan as incomplete, wrapping a real
/// `MarkdownBackend` so every other operation behaves normally. That is what a
/// single unreadable file or an unmaterialised cloud placeholder does to a
/// scan — and an incomplete snapshot is never evidence of absence (§5 guard
/// 1). `reconcile` honours that; `refresh_cache` runs on every write and
/// must not quietly reach the opposite conclusion.
struct IncompleteBackend {
    inner: MarkdownBackend,
    incomplete: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Makes `scan` fail outright rather than return a partial view — a
    /// broken `project.toml`, a vanished vault root. Everything a write
    /// needs (`put`, `delete`) still works, so the write lands and only the
    /// cache refresh on top of it fails.
    fail_scan: std::sync::Arc<std::sync::atomic::AtomicBool>,
    fail_put: Option<cadet_core::TaskKey>,
}

impl cadet_core::Backend for IncompleteBackend {
    fn capabilities(&self) -> cadet_core::SourceCapabilities {
        self.inner.capabilities()
    }
    fn load_project(&self) -> Result<cadet_core::ProjectConfig, cadet_core::BackendError> {
        self.inner.load_project()
    }
    fn save_project(&self, cfg: cadet_core::ProjectConfig) -> Result<(), cadet_core::BackendError> {
        self.inner.save_project(cfg)
    }
    fn get(
        &self,
        uid: cadet_core::TaskUid,
    ) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
        self.inner.get(uid)
    }
    fn put(
        &self,
        task: cadet_core::Task,
        expected: Option<cadet_core::Revision>,
        options: cadet_core::PutOptions,
    ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
        if self.fail_put.as_ref() == Some(&task.key) {
            return Err(cadet_core::BackendError::Io(
                "injected write failure".into(),
            ));
        }
        self.inner.put(task, expected, options)
    }
    fn location_of(
        &self,
        uid: cadet_core::TaskUid,
    ) -> Result<Option<String>, cadet_core::BackendError> {
        self.inner.location_of(uid)
    }
    fn delete(
        &self,
        uid: cadet_core::TaskUid,
        expected: Option<cadet_core::Revision>,
    ) -> Result<(), cadet_core::BackendError> {
        self.inner.delete(uid, expected)
    }
    fn adopt(
        &self,
        path: String,
        uid: cadet_core::TaskUid,
        key: cadet_core::TaskKey,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<cadet_core::TaskUid>,
    ) -> Result<cadet_core::Task, cadet_core::BackendError> {
        self.inner.adopt(path, uid, key, now, possible_duplicate_of)
    }
    fn scan(
        &self,
        since: Option<cadet_core::Cursor>,
    ) -> Result<cadet_core::ChangeSet, cadet_core::BackendError> {
        if self.fail_scan.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(cadet_core::BackendError::Io("scan is unavailable".into()));
        }
        let mut cs = self.inner.scan(since)?;
        if !self.incomplete.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(cs);
        }
        if let cadet_core::ChangeSet::Snapshot {
            snapshot,
            mut tasks,
            cursor,
        } = cs
        {
            // An incomplete scan is one that did not see everything: drop a
            // file from the snapshot as well as clearing the flag.
            let mut observed = snapshot.observed;
            if !observed.is_empty() {
                let d = observed.remove(0);
                tasks.remove(&d.path);
            }
            cs = cadet_core::ChangeSet::Snapshot {
                snapshot: cadet_core::Snapshot {
                    complete: false,
                    observed,
                    ..Default::default()
                },
                tasks,
                cursor,
            };
        }
        Ok(cs)
    }
}

#[test]
fn a_partial_completion_reports_durable_changes_and_newly_unblocked_tasks() {
    let f = fixture();
    let first = f.app.add("first").unwrap();
    let second = f.app.add("second").unwrap();
    let leaf = f.app.add("leaf").unwrap();
    f.app
        .change_dependency(&leaf.key, first.uid.as_str(), true)
        .unwrap();
    let app = App::new(
        Box::new(IncompleteBackend {
            inner: MarkdownBackend::new(f.vault_path.clone()),
            incomplete: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fail_scan: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fail_put: Some(second.key.clone()),
        }),
        SqliteIndex::open_in_memory().unwrap(),
        Some(GitNet::new(f.repo_dir.clone(), f.vault_path.clone())),
        "p".into(),
    );
    app.reconcile(0).unwrap();
    let report = app
        .complete_tasks(&[first.key.clone(), second.key.clone()], true)
        .unwrap();
    assert!(report.error.is_some());
    assert_eq!(
        report
            .tasks
            .iter()
            .map(|task| &task.key)
            .collect::<Vec<_>>(),
        vec![&first.key]
    );
    assert_eq!(report.unblocked.unwrap()[0].key, leaf.key);
    assert_eq!(app.get_by_key(&first.key).unwrap().state, "done");
    assert_eq!(app.get_by_key(&second.key).unwrap().state, "todo");
    app.undo().unwrap();
    assert_eq!(app.get_by_key(&first.key).unwrap().state, "todo");
}

#[test]
fn incomplete_completion_reports_unavailable_delta_without_failing_the_write() {
    let f = fixture();
    let first = f.app.add("first").unwrap();
    let leaf = f.app.add("leaf").unwrap();
    f.app
        .change_dependency(&leaf.key, first.uid.as_str(), true)
        .unwrap();
    let incomplete = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let app = App::new(
        Box::new(IncompleteBackend {
            inner: MarkdownBackend::new(f.vault_path.clone()),
            incomplete: std::sync::Arc::clone(&incomplete),
            fail_scan: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fail_put: None,
        }),
        SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(0).unwrap();
    incomplete.store(true, std::sync::atomic::Ordering::Relaxed);
    let report = app.move_task(&first.key, "done", true).unwrap();
    assert!(report.unblocked.is_none());
    assert_eq!(report.tasks[0].state, "done");
    assert!(
        app.drain_warnings()
            .iter()
            .any(|warning| warning.contains("unblocked tasks unavailable"))
    );
}

#[test]
fn an_incomplete_scan_does_not_drop_a_task_from_the_cache_on_a_write() {
    let f = fixture();
    let a = f.app.add("unseen").unwrap();
    let b = f.app.add("visible").unwrap();
    f.app.reconcile(0).unwrap();

    let incomplete = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let app = App::new(
        Box::new(IncompleteBackend {
            inner: MarkdownBackend::new(f.vault_path.clone()),
            incomplete: std::sync::Arc::clone(&incomplete),
            fail_scan: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fail_put: None,
        }),
        SqliteIndex::open_in_memory().unwrap(),
        Some(GitNet::new(f.repo_dir.clone(), f.vault_path.clone())),
        "p".into(),
    );
    app.reconcile(0).unwrap();
    assert_eq!(
        app.list(true).unwrap().len(),
        2,
        "both tasks start out cached"
    );

    let original_updated = app
        .list(true)
        .unwrap()
        .iter()
        .find(|t| t.uid == a.uid.as_str())
        .unwrap()
        .updated
        .clone();
    incomplete.store(true, std::sync::atomic::Ordering::Relaxed);
    // An ordinary write, whose `refresh_cache` sees the partial scan.
    app.set_state(&b.key, "done").unwrap();

    let tasks = app.list(true).unwrap();
    assert_eq!(
        tasks
            .iter()
            .find(|t| t.uid == a.uid.as_str())
            .unwrap()
            .updated,
        original_updated
    );
    assert!(
        tasks.iter().any(|t| t.uid == a.uid.as_str()),
        "an incomplete scan is not evidence a task is gone, got {tasks:?}"
    );
}

/// Finding 8: the reason a scan was rejected has to reach the user, or the
/// message names the wrong cause — "a large number of tasks disappeared"
/// when the truth is one file Cadet could not open.
#[cfg(unix)]
#[test]
fn an_unreadable_file_with_a_missing_task_rejects_as_incomplete_not_as_a_mass_deletion() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    f.app.add("locked").unwrap();
    f.app.add("missing").unwrap();
    f.app.add("other").unwrap();
    f.app.reconcile(0).unwrap();

    let locked = f.vault_path.join("locked.md");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::remove_file(f.vault_path.join("missing.md")).unwrap();
    let r = f.app.reconcile(1_000).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert_eq!(r.scan_rejected, Some(RejectReason::Incomplete));
}

#[test]
fn a_failed_commit_does_not_fail_the_write() {
    let vault = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(vault.path().join("project.toml"), CFG).unwrap();
    let backend = MarkdownBackend::new(vault.path().to_path_buf());
    let index = SqliteIndex::open_in_memory().unwrap();
    let broken_repo = repo.path().join("not-a-directory.git");
    std::fs::write(&broken_repo, "occupied").unwrap();
    let git = GitNet::new(broken_repo, vault.path().to_path_buf());
    let app = App::new(Box::new(backend), index, Some(git), "p".into());

    let task = app.add("resilient").unwrap();

    let tasks = app.list(true).unwrap();
    assert_eq!(
        tasks.len(),
        1,
        "the write must have succeeded regardless of git"
    );
    assert_eq!(tasks[0].title, "resilient");

    let warnings = app.drain_warnings();
    assert_eq!(warnings.len(), 1, "the failed commit must be surfaced");
    assert!(
        warnings[0].contains("safety net"),
        "unexpected warning text: {}",
        warnings[0]
    );
    assert!(
        app.drain_warnings().is_empty(),
        "drain must clear the queue"
    );
    let _ = task;
}

/// A hand-written task file, uid and key exactly as given — including a key
/// the project's own prefix does not cover, or one that does not parse at
/// all. `App::add` cannot produce these; a sync from another vault, a
/// hand-edited note, or a restored backup can.
fn write_raw_task(
    dir: &std::path::Path,
    name: &str,
    uid: &str,
    key: &str,
    title: &str,
    created: &str,
) {
    std::fs::write(
        dir.join(name),
        format!(
            "---\nuid: {uid}\nkey: {key}\ntitle: {title}\nstate: todo\ncreated: {created}\nupdated: {created}\n---\n"
        ),
    )
    .unwrap();
}

fn uid_str(n: u8) -> String {
    format!("01ARZ3NDEKTSV4RRFFQ69G5F{n:02}")
}

/// D1c: a genuine duplicate key plus any incomplete snapshot. The
/// `!complete` early return in `renumber_duplicate_keys` skipped resolution
/// entirely while `cache_tasks` stayed unconditional, so `ls` — a pure read
/// — died with a raw SQLite error and deleting the index did not recover,
/// because the fresh index IS the failing state.
#[cfg(unix)]
#[test]
fn a_duplicate_key_under_an_incomplete_scan_does_not_kill_every_read() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    write_raw_task(
        &f.vault_path,
        "dup-a.md",
        &uid_str(1),
        "P-1",
        "dup a",
        "2026-01-01T00:00:00Z",
    );
    write_raw_task(
        &f.vault_path,
        "dup-b.md",
        &uid_str(2),
        "P-1",
        "dup b",
        "2026-01-02T00:00:00Z",
    );
    write_raw_task(
        &f.vault_path,
        "locked.md",
        &uid_str(3),
        "P-9",
        "locked",
        "2026-01-03T00:00:00Z",
    );
    let locked = f.vault_path.join("locked.md");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

    let result = f.app.reconcile(0);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        result.is_ok(),
        "a read must never be killed by data the backend legitimately contains: {result:?}"
    );

    let tasks = f.app.list(true).unwrap();
    assert_eq!(
        tasks.len(),
        2,
        "both duplicates must be listed, got {tasks:?}"
    );
    let mut keys: Vec<String> = tasks.iter().map(|t| t.key.to_string()).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(
        keys.len(),
        2,
        "the duplicate key must have been resolved, got {tasks:?}"
    );
}

/// D1a: two files carrying a key under a prefix this project does not own.
/// `collision_candidates` filtered them out of resolution, but `cache_tasks`
/// still had to store both. Reproduces only when the files carry a `uid` —
/// without one they are adopted, and `Backend::adopt` restamps the key under
/// the project prefix before the conflict is ever reached.
#[test]
fn two_files_sharing_a_foreign_prefix_key_do_not_kill_every_read() {
    let f = fixture();
    write_raw_task(
        &f.vault_path,
        "f1.md",
        &uid_str(4),
        "OTHER-1",
        "foreign one",
        "2026-01-01T00:00:00Z",
    );
    write_raw_task(
        &f.vault_path,
        "f2.md",
        &uid_str(5),
        "OTHER-1",
        "foreign two",
        "2026-01-02T00:00:00Z",
    );

    assert!(
        f.app.reconcile(0).is_ok(),
        "a foreign-prefix duplicate must not abort the read"
    );
    let tasks = f.app.list(true).unwrap();
    assert_eq!(tasks.len(), 2, "got {tasks:?}");
    let mut keys: Vec<String> = tasks.iter().map(|t| t.key.to_string()).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(
        keys.len(),
        2,
        "the duplicate key must have been resolved, got {tasks:?}"
    );
}

/// D1b: two files whose `key:` does not parse. Both read back as the `?-0`
/// placeholder, so both were excluded from resolution and both landed in
/// `cache_tasks` under `?-0`.
#[test]
fn two_files_with_an_unparseable_key_do_not_kill_every_read() {
    let f = fixture();
    write_raw_task(
        &f.vault_path,
        "b1.md",
        &uid_str(6),
        "not a key!!",
        "broken one",
        "2026-01-01T00:00:00Z",
    );
    write_raw_task(
        &f.vault_path,
        "b2.md",
        &uid_str(7),
        "also bad!!",
        "broken two",
        "2026-01-02T00:00:00Z",
    );

    assert!(
        f.app.reconcile(0).is_ok(),
        "an unparseable duplicate key must not abort the read"
    );
    let tasks = f.app.list(true).unwrap();
    assert_eq!(tasks.len(), 2, "got {tasks:?}");
    let mut keys: Vec<String> = tasks.iter().map(|t| t.key.to_string()).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(
        keys.len(),
        2,
        "the duplicate placeholder key must have been resolved, got {tasks:?}"
    );
}

/// D2: `cp -p` of any note made every mutating command exit 1 AFTER its
/// write had already landed. `reconcile_with` drops a `PendingCopy` from
/// `parsed`; `refresh_cache` had no identity pass at all, so both files
/// reached `cache_tasks` under one uid.
#[test]
fn a_duplicated_uid_does_not_fail_a_write_that_already_landed() {
    let f = fixture();
    let alpha = f.app.add("alpha").unwrap();
    f.app.add("beta").unwrap();
    // The index has to know `alpha.md` BEFORE the copy appears, or this is
    // the cold-index case instead, where the copy legitimately keeps the uid
    // (the §5 limitation recorded in the spec, not this regression).
    f.app.reconcile(0).unwrap();
    // `cp -p`: the copy carries alpha's uid. Retitled afterwards purely so
    // the two are told apart below — `alpha-copy.md` sorts BEFORE `alpha.md`
    // ('-' < '.'), so a resolver that just takes the first path silently
    // hands the original's row to the copy.
    let original = std::fs::read_to_string(f.vault_path.join("alpha.md")).unwrap();
    std::fs::write(
        f.vault_path.join("alpha-copy.md"),
        original.replace("title: alpha", "title: alpha copy"),
    )
    .unwrap();
    f.app.reconcile(0).unwrap();

    let gamma = f.app.add("gamma");
    assert!(
        gamma.is_ok(),
        "the write landed; it must not report failure: {gamma:?}"
    );

    let beta_key = cadet_core::TaskKey::new("P", 2);
    let removed = f.app.delete(&beta_key);
    assert!(
        removed.is_ok(),
        "the delete landed; it must not report failure: {removed:?}"
    );

    let tasks = f.app.list(true).unwrap();
    let titles: Vec<&str> = tasks.iter().map(|t| t.title.as_str()).collect();
    assert!(titles.contains(&"gamma"), "got {titles:?}");
    assert!(!titles.contains(&"beta"), "got {titles:?}");
    // The file the index already records for that uid keeps the row. A bare
    // refresh that chose otherwise would disagree with the next reconcile
    // and the two would swap the row on alternate commands.
    assert!(
        titles.contains(&"alpha"),
        "the original must keep its row, got {titles:?}"
    );
    assert!(
        !titles.contains(&"alpha copy"),
        "the copy must not take it, got {titles:?}"
    );
    assert_eq!(f.app.get_by_key(&alpha.key).unwrap().uid, alpha.uid);
}

/// D4: `add`/`done`/`rm` run backend write → index update → cache refresh.
/// The first two are durable by the time the third runs, so a failure there
/// is a stale display, not a failed operation. Reporting it as one made
/// every retry duplicate the work — the exact failure `commit_or_warn` was
/// written to prevent on the git side.
#[test]
fn a_failed_cache_refresh_warns_instead_of_failing_a_durable_write() {
    let f = fixture();
    let fail_scan = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let app = App::new(
        Box::new(IncompleteBackend {
            inner: MarkdownBackend::new(f.vault_path.clone()),
            incomplete: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fail_scan: std::sync::Arc::clone(&fail_scan),
            fail_put: None,
        }),
        SqliteIndex::open_in_memory().unwrap(),
        Some(GitNet::new(f.repo_dir.clone(), f.vault_path.clone())),
        "p".into(),
    );

    fail_scan.store(true, std::sync::atomic::Ordering::Relaxed);
    let added = app.add("durable");
    assert!(
        added.is_ok(),
        "the file was written before the refresh ran; the command must not report failure: {added:?}"
    );
    assert!(
        f.vault_path.join("durable.md").exists(),
        "the write really did land"
    );
    let warnings = app.drain_warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("could not be refreshed")),
        "the failure must still reach the user, got {warnings:?}"
    );
}

/// D3, the eighth instance of the same signature: `renumber_duplicate_keys`
/// cleared `pending_renumbers` only for paths still in `parsed`, and only
/// under a complete scan, while `forget` cleared three of five tables. The
/// row for a file that is simply gone had nothing left to reap it. Growth is
/// the mild half; the sharp half is that a byte-identical file restored at
/// the same path inherits a countdown that is already satisfied.
#[test]
fn a_pending_renumber_row_does_not_outlive_its_file() {
    let f = fixture();
    f.app.add("keeper").unwrap();
    // Created LATER than `keeper`, so §5 makes `dup.md` the loser and the
    // `pending_renumbers` row is the one that names it. With the timestamps
    // the other way round the row lands on `keeper.md`, which stays on disk
    // and is cleared by the ordinary settled path — the reaper never runs.
    std::fs::write(
        f.vault_path.join("dup.md"),
        "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5F42\nkey: P-1\ntitle: dup\nstate: todo\ncreated: 2099-01-01T00:00:00Z\nupdated: 2099-01-01T00:00:00Z\n---\n",
    )
    .unwrap();
    f.app.reconcile(0).unwrap();
    assert_eq!(
        f.app.renumber_status().unwrap().pending,
        1,
        "the collision must be on record before the reap can be tested"
    );

    std::fs::remove_file(f.vault_path.join("dup.md")).unwrap();
    for now in [1_000, 2_000, 3_000] {
        f.app.reconcile(now).unwrap();
    }
    assert_eq!(
        f.app.renumber_status().unwrap().pending,
        0,
        "a pending_renumbers row must not outlive the file it names"
    );
}

fn waiting_renumber_at_the_ceiling() -> Fixture {
    let f = fixture();
    f.app.add("keeper").unwrap();
    plant_task_file(
        &f,
        "dup.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F42",
        1,
        "dup",
        "2099-01-01T00:00:00Z",
    );
    f.app.reconcile(0).unwrap();
    assert_eq!(f.app.renumber_status().unwrap().pending, 1);
    plant_task_file(
        &f,
        "ceiling.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F43",
        u32::MAX,
        "ceiling",
        "2099-01-02T00:00:00Z",
    );
    f
}

#[test]
fn a_renumber_keeps_the_key_it_showed_when_no_higher_number_is_left() {
    let f = waiting_renumber_at_the_ceiling();
    let report = f.app.reconcile(100_000).unwrap();
    assert_eq!(report.renumbered, 1);
    let renumbered = std::fs::read_to_string(f.vault_path.join("dup.md")).unwrap();
    assert!(renumbered.contains("key: P-2"), "{renumbered}");
}

#[test]
fn a_group_that_becomes_unresolvable_clears_the_renumber_it_can_no_longer_mint() {
    let f = waiting_renumber_at_the_ceiling();
    plant_task_file(
        &f,
        "taken.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F44",
        2,
        "taken",
        "2099-01-03T00:00:00Z",
    );
    let report = f.app.reconcile(100_000).unwrap();

    assert_eq!(report.renumbered, 0);
    assert_eq!(
        f.app.renumber_status().unwrap().pending,
        0,
        "the queued number can never be minted, so the row is obsolete"
    );
}

/// D7: `report.renumbered` counts what THIS reconcile pass did, and the pass
/// that does the renumbering is whichever command reconciles first — almost
/// never `doctor`. The user's diagnostic therefore reported 0 for a renumber
/// that had demonstrably happened.
#[test]
fn doctor_reports_a_renumber_that_an_earlier_command_performed() {
    let f = fixture();
    f.app.add("keeper").unwrap();
    std::fs::write(
        f.vault_path.join("dup.md"),
        "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5F43\nkey: P-1\ntitle: dup\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n",
    )
    .unwrap();
    f.app.reconcile(0).unwrap();
    // The pass that actually renumbers — stand-in for the `cadet ls` the
    // user ran before thinking to ask `doctor`.
    let renumbering_pass = f.app.reconcile(60_001).unwrap();
    assert_eq!(
        renumbering_pass.renumbered, 1,
        "the renumber really happened"
    );

    // The `doctor` invocation itself: its own reconcile has nothing left to
    // do, so the per-pass counter is 0 and always will be.
    let doctor_pass = f.app.reconcile(60_002).unwrap();
    assert_eq!(doctor_pass.renumbered, 0);
    assert_eq!(
        f.app.renumber_status().unwrap().recorded,
        1,
        "doctor must report the renumber from its durable breadcrumb, not from its own pass"
    );
}

/// D9: the rebuild-path copy gets its fresh uid through `Backend::adopt`,
/// not the renumber path, so it recorded neither `renumbered_from` nor
/// `possible_duplicate_of` — a file silently lost its identity and said
/// nothing. `possible_duplicate_of` was dead plumbing: read back by the
/// backend, never written by production code.
///
/// The `due` here is what makes this the coverage for `adopt`'s breadcrumb
/// `put`: it passes `PutOptions::default()`, so the hand-written spelling has
/// to survive a write the user never asked for.
#[test]
fn a_copy_given_a_fresh_identity_records_what_it_was_copied_from() {
    let f = fixture();
    let shared = "01ARZ3NDEKTSV4RRFFQ69G5F44";
    for name in ["a.md", "b.md"] {
        std::fs::write(
            f.vault_path.join(name),
            format!(
                "---\nuid: {shared}\nkey: P-1\ntitle: twin\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\ndue: 2026-8-10\n---\n"
            ),
        )
        .unwrap();
    }
    // `a.md` claims the uid; `b.md` is the copy and waits out the grace period.
    f.app.reconcile(0).unwrap();
    let r = f.app.reconcile(60_001).unwrap();
    assert_eq!(r.copies, 1, "the copy must have been given an identity");

    let copy = std::fs::read_to_string(f.vault_path.join("b.md")).unwrap();
    assert!(
        copy.contains(&format!("possible_duplicate_of: {shared}")),
        "the copy must record the identity it was split from:\n{copy}"
    );
    assert!(
        !copy.contains(&format!("uid: {shared}")),
        "the copy must have a fresh uid of its own:\n{copy}"
    );
    assert!(
        copy.contains("\ndue: 2026-8-10\n"),
        "the breadcrumb write carries `due` forward; it does not re-spell it:\n{copy}"
    );
    let kept = std::fs::read_to_string(f.vault_path.join("a.md")).unwrap();
    assert!(
        kept.contains(&format!("uid: {shared}")),
        "the original must keep the uid:\n{kept}"
    );
}

#[test]
fn duplicate_breadcrumb_adoption_is_held_when_task_key_numbers_are_exhausted() {
    let f = fixture();
    let shared = "01ARZ3NDEKTSV4RRFFQ69G5F55";
    let twin = format!(
        "---\nuid: {shared}\nkey: P-1\ntitle: twin\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\ndue: 2026-8-10\n---\n"
    );
    for name in ["a.md", "b.md"] {
        std::fs::write(f.vault_path.join(name), &twin).unwrap();
    }
    plant_task_file(
        &f,
        "max.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F56",
        u32::MAX,
        "max",
        "2026-01-02T00:00:00Z",
    );
    let unadopted =
        "no task key number is left above 4294967295 — b.md stays unadopted until that \
                     is resolved"
            .to_string();

    f.app.reconcile(0).unwrap();
    f.app.drain_warnings();

    for now in [60_001, 60_002] {
        let r = f.app.reconcile(now).unwrap();
        assert_eq!(r.copies, 0, "the copy must not be adopted at t={now}");
        // A cleared pending row would restart the grace period here, and this
        // pass would be counting the copy as newly pending instead.
        assert_eq!(
            r.pending_adoption, 0,
            "the pending row must have survived at t={now}"
        );
        assert!(
            f.app.drain_warnings().contains(&unadopted),
            "the hold must be reported on every pass"
        );
        assert_eq!(
            std::fs::read_to_string(f.vault_path.join("b.md")).unwrap(),
            twin
        );
        let mut listed: Vec<String> = f
            .app
            .list(true)
            .unwrap()
            .into_iter()
            .map(|s| s.title)
            .collect();
        listed.sort();
        assert_eq!(listed, vec!["max".to_string(), "twin".to_string()]);
    }
}

/// D8: `path_for` aborted on `Permission denied` and on `Malformed` where
/// `scan` degrades gracefully. `put` resolves a uid through `path_for`
/// first, so one unreadable note meant `cadet add` could never succeed again
/// anywhere in the project.
#[cfg(unix)]
#[test]
fn one_unreadable_file_does_not_block_every_write() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    f.app.add("existing").unwrap();

    let locked = f.vault_path.join("locked.md");
    std::fs::write(
        &locked,
        "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5F45\nkey: P-9\ntitle: locked\nstate: todo\n---\n",
    )
    .unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    // A second bad file, unreadable for the other reason `scan` tolerates:
    // task-shaped, but with no uid `read_task` can parse.
    std::fs::write(
        f.vault_path.join("nouid.md"),
        "---\nkey: P-8\ntitle: no uid\nstate: todo\n---\n",
    )
    .unwrap();

    let added = f.app.add("new one");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        added.is_ok(),
        "one file Cadet cannot read must not block every write: {added:?}"
    );
    assert!(f.vault_path.join("new-one.md").exists());
}

#[test]
fn add_with_writes_every_field_to_the_file() {
    let f = fixture();
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("estimate".to_string(), cadet_core::FieldValue::Int(3));
    let t = f
        .app
        .add_with(cadet_app::TaskDraft {
            title: "full task".into(),
            state: Some("doing".into()),
            due: Some("2026-08-10".into()),
            priority: Some(cadet_core::Priority::High),
            tags: vec!["home".into(), "urgent".into()],
            parent: None,
            fields,
            body: "\nOne-line description.\n".into(),
        })
        .unwrap();

    assert_eq!(t.state, "doing");
    assert_eq!(t.due.as_deref(), Some("2026-08-10"));
    assert_eq!(t.tags, vec!["home".to_string(), "urgent".to_string()]);
    assert_eq!(t.body, "\nOne-line description.\n");

    let src = std::fs::read_to_string(f.vault_path.join("full-task.md")).unwrap();
    assert!(src.contains("due: 2026-08-10"), "{src}");
    assert!(src.contains("estimate: 3"), "{src}");
    assert!(src.contains("urgent"), "{src}");
}

#[test]
fn update_changes_only_what_is_named() {
    let f = fixture();
    let t = f
        .app
        .add_with(cadet_app::TaskDraft {
            title: "keep most".into(),
            due: Some("2026-08-10".into()),
            tags: vec!["home".into()],
            ..Default::default()
        })
        .unwrap();

    let after = f
        .app
        .update(
            &t.key,
            cadet_app::TaskChanges {
                priority: Some(cadet_core::Priority::High),
                ..Default::default()
            },
        )
        .unwrap();

    assert_eq!(after.priority, cadet_core::Priority::High);
    assert_eq!(after.due.as_deref(), Some("2026-08-10"), "due must survive");
    assert_eq!(after.tags, vec!["home".to_string()], "tags must survive");
    assert_eq!(after.title, "keep most");
}

#[test]
fn update_can_replace_the_task_body() {
    let f = fixture();
    let t = f
        .app
        .add_with(cadet_app::TaskDraft {
            title: "editable requirement".into(),
            body: "\nOld body.\n".into(),
            ..Default::default()
        })
        .unwrap();

    let after = f
        .app
        .update(
            &t.key,
            cadet_app::TaskChanges {
                body: Some("\nNew body.\n".into()),
                ..Default::default()
            },
        )
        .unwrap();

    assert_eq!(after.body, "\nNew body.\n");
}

#[test]
fn update_can_clear_a_due_date_and_remove_a_field() {
    let f = fixture();
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("estimate".to_string(), cadet_core::FieldValue::Int(3));
    let t = f
        .app
        .add_with(cadet_app::TaskDraft {
            title: "clear me".into(),
            due: Some("2026-08-10".into()),
            fields,
            ..Default::default()
        })
        .unwrap();

    let mut changes = cadet_app::TaskChanges {
        due: Some(None),
        ..Default::default()
    };
    changes.fields.insert("estimate".to_string(), None);
    let after = f.app.update(&t.key, changes).unwrap();

    assert_eq!(after.due, None);
    assert!(!after.fields.contains_key("estimate"));
}

#[test]
fn set_state_still_works_and_is_now_an_update() {
    let f = fixture();
    let t = f.app.add("legacy path").unwrap();
    let after = f.app.set_state(&t.key, "doing").unwrap();
    assert_eq!(after.state, "doing");
}

#[test]
fn add_with_rejects_a_badly_formatted_due_date_and_writes_no_file() {
    let f = fixture();
    for due in ["2026-02-31", "20260810", "+002026-08-10"] {
        let err = f
            .app
            .add_with(cadet_app::TaskDraft {
                title: "bad due".into(),
                due: Some(due.into()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.to_string().contains("due"), "{due}: {err}");
    }
    assert!(!f.vault_path.join("bad-due.md").exists());
}

/// Reviewer-caught regression: validating the *merged* `due` (rather than
/// only what the caller supplied in `changes.due`) means a task whose file
/// already carries a hand-edited bad date — something Cadet itself never
/// wrote, and `reconcile`/adoption never validates — becomes permanently
/// stuck: `set_state` (and therefore `cadet done`, `cadet mv`) would refuse
/// every future transition forever, with no CLI flag able to fix `due` to
/// get unstuck. The amendment's own words: "you cannot fix a file that
/// already contains a bad date, but you can stop Cadet writing one" — i.e.
/// validate only what's supplied, not what's merely carried forward.
#[test]
fn set_state_still_works_when_due_on_disk_is_already_malformed() {
    let f = fixture();
    let t = f.app.add("hand edited due").unwrap();
    let path = f.vault_path.join("hand-edited-due.md");
    let src = std::fs::read_to_string(&path).unwrap();
    let with_bad_due = src.replacen("state: todo\n", "state: todo\ndue: banana\n", 1);
    assert_ne!(
        src, with_bad_due,
        "test setup must actually inject a bad due line"
    );
    std::fs::write(&path, with_bad_due).unwrap();

    let after = f
        .app
        .set_state(&t.key, "doing")
        .expect("a pre-existing bad `due` on disk must not block an unrelated transition");
    assert_eq!(after.state, "doing");
    assert_eq!(after.due.as_deref(), Some("banana"), "due is left alone");
}

/// The headline guarantee of read-time `due` normalization: it must cost the
/// author nothing. `App::update` is the layer that could regress it — it is
/// the only caller that decides whether a write is *setting* `due` — so the
/// preserve path is pinned here rather than only at the backend, and byte for
/// byte, quotes included.
#[test]
fn an_unrelated_update_leaves_a_handwritten_due_line_untouched() {
    let f = fixture();
    let t = f.app.add("preserve due").unwrap();
    let path = f.vault_path.join("preserve-due.md");
    let src = std::fs::read_to_string(&path).unwrap();
    let handwritten = src.replacen("state: todo\n", "state: todo\ndue: \"2026-8-10\"\n", 1);
    assert_ne!(
        src, handwritten,
        "test setup must actually inject a handwritten due line"
    );
    std::fs::write(&path, handwritten).unwrap();

    let after = f
        .app
        .update(
            &t.key,
            cadet_app::TaskChanges {
                state: Some("doing".into()),
                ..Default::default()
            },
        )
        .unwrap();

    assert_eq!(after.state, "doing");
    assert_eq!(after.due.as_deref(), Some("2026-08-10"));
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("\ndue: \"2026-8-10\"\n"), "{raw}");
}

#[test]
fn update_rejects_removing_a_field_the_project_never_declared() {
    let f = fixture();
    let t = f.app.add("undeclared field").unwrap();
    let path = f.vault_path.join("undeclared-field.md");
    let src = std::fs::read_to_string(&path).unwrap();
    let with_extra = src.replacen("state: todo\n", "state: todo\nmycolumn: hello\n", 1);
    std::fs::write(&path, with_extra).unwrap();

    let mut changes = cadet_app::TaskChanges::default();
    changes.fields.insert("mycolumn".to_string(), None);
    let err = f
        .app
        .update(&t.key, changes)
        .expect_err("removing an undeclared field must fail, not silently no-op");
    assert!(err.to_string().contains("mycolumn"), "{err}");

    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("mycolumn: hello"),
        "the undeclared field must be untouched on disk: {after}"
    );
}

#[test]
fn a_no_op_update_does_not_write_or_commit() {
    let f = fixture();
    let t = f.app.add("no-op test").unwrap();
    let path = f.vault_path.join("no-op-test.md");
    let before = std::fs::read_to_string(&path).unwrap();
    let commits_before = commit_count(&f.repo_dir, &f.vault_path);

    let after = f
        .app
        .update(&t.key, cadet_app::TaskChanges::default())
        .unwrap();

    assert_eq!(
        after.updated, t.updated,
        "a change set carrying nothing must not bump `updated`"
    );
    let src = std::fs::read_to_string(&path).unwrap();
    assert_eq!(src, before, "a no-op update must not rewrite the file");
    assert_eq!(
        commit_count(&f.repo_dir, &f.vault_path),
        commits_before,
        "a no-op update must not create a git commit"
    );
}

#[test]
fn list_filtered_narrows_by_tag_and_state() {
    let f = fixture();
    f.app
        .add_with(cadet_app::TaskDraft {
            title: "home one".into(),
            tags: vec!["home".into()],
            ..Default::default()
        })
        .unwrap();
    f.app
        .add_with(cadet_app::TaskDraft {
            title: "work one".into(),
            tags: vec!["work".into()],
            ..Default::default()
        })
        .unwrap();

    let filter = cadet_core::TaskFilter {
        tags: vec!["home".into()],
        ..Default::default()
    };
    let got = f.app.list_filtered(false, &filter).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].title, "home one");
}

#[test]
fn list_filtered_with_an_empty_filter_equals_list() {
    let f = fixture();
    f.app.add("a").unwrap();
    f.app.add("b").unwrap();
    let plain = f.app.list(false).unwrap();
    let filtered = f
        .app
        .list_filtered(false, &cadet_core::TaskFilter::default())
        .unwrap();
    assert_eq!(plain.len(), filtered.len());
    assert_eq!(plain.len(), 2);
}

#[test]
fn list_filtered_names_a_terminal_state_explicitly_and_sees_it_without_all() {
    let f = fixture();
    f.app
        .add_with(cadet_app::TaskDraft {
            title: "finished one".into(),
            state: Some("done".into()),
            ..Default::default()
        })
        .unwrap();

    let filter = cadet_core::TaskFilter {
        states: vec!["done".into()],
        ..Default::default()
    };
    let got = f.app.list_filtered(false, &filter).unwrap();
    assert_eq!(got.len(), 1, "naming a terminal state must surface it");
    assert_eq!(got[0].title, "finished one");
}

#[test]
fn bare_list_still_hides_terminal_states_without_all() {
    let f = fixture();
    f.app
        .add_with(cadet_app::TaskDraft {
            title: "finished one".into(),
            state: Some("done".into()),
            ..Default::default()
        })
        .unwrap();
    f.app.add("open one").unwrap();

    let got = f.app.list(false).unwrap();
    assert_eq!(
        got.len(),
        1,
        "an unfiltered list must still hide terminal states"
    );
    assert_eq!(got[0].title, "open one");
}

fn commit_count(repo_dir: &std::path::Path, work_tree: &std::path::Path) -> String {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo_dir)
        .arg("--work-tree")
        .arg(work_tree)
        .args(["rev-list", "--count", "HEAD"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn the_safety_net_never_touches_a_file_cadet_did_not_write() {
    let f = fixture();
    let note = f.vault_path.join("my-own-note.md");
    std::fs::write(&note, "notes I care about\n").unwrap();

    // A cadet write happens while that note exists.
    f.app.add("first task").unwrap();

    // The user edits their own note, then runs another cadet command.
    std::fs::write(&note, "notes I care about, now edited\n").unwrap();
    f.app.add("second task").unwrap();

    // Undo must revert cadet's own write and nothing else.
    f.app.undo().unwrap();

    assert_eq!(
        std::fs::read_to_string(&note).unwrap(),
        "notes I care about, now edited\n",
        "undo reverted a file cadet never wrote"
    );
}

#[test]
fn a_write_whose_earlier_state_was_not_recorded_is_left_out_of_undo() {
    let f = fixture();
    f.app.add("first").unwrap();
    let task = f.app.add("second").unwrap();
    let path = f.vault_path.join("second.md");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text + "by hand\n").unwrap();
    // Lets git stage the file and write the commit, then stops the branch from moving to it.
    let lock = f.repo_dir.join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    let before = commit_count(&f.repo_dir, &f.vault_path);
    f.app.set_state(&task.key, "doing").unwrap();
    std::fs::remove_file(&lock).unwrap();

    assert_eq!(commit_count(&f.repo_dir, &f.vault_path), before);
    let warnings = f.app.drain_warnings();
    assert!(warnings[0].contains("could not record it"), "{warnings:?}");
    assert!(f.app.left_unrecorded());
    let refused = f.app.undo().unwrap_err().to_string();
    assert!(
        refused.contains(&format!("{} -> doing", task.key)),
        "{refused}"
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.ends_with("by hand\n"));
}

#[test]
fn a_title_that_looks_like_an_undo_marker_does_not_move_the_undo_boundary() {
    for title in [
        "one\nsnapshot before write",
        "one\nsnapshot before undo\n\nCadet-Command: 01ARZ3NDEKTSV4RRFFQ69G5FAV",
        "one\ncadet-snapshot 1\ncadet-command 01ARZ3NDEKTSV4RRFFQ69G5FAV",
    ] {
        let f = fixture();
        let kept = f.app.add("kept").unwrap();
        for _ in 0..2 {
            f.app.add(title).unwrap();
        }
        let titles = || -> Vec<String> {
            let tasks = f.app.list(true).unwrap();
            tasks.into_iter().map(|task| task.title).collect()
        };
        assert_eq!(titles(), [&kept.title, title, title]);
        f.app.undo().unwrap();
        f.app.reconcile_after_undo(0).unwrap();
        assert_eq!(titles(), [&kept.title, title]);
    }
}

/// A backend with no work tree (e.g. SQLite-backed) has nothing for git to
/// hold, so `App` carries no `GitNet` at all — `undo` has to say so plainly
/// rather than fail as if pointed at an empty repository.
#[test]
fn a_project_with_no_safety_net_reports_that_undo_is_unavailable() {
    let f = fixture_without_git();
    f.app.add("a task").unwrap();
    let err = f.app.undo().unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("undo"),
        "the error must name the missing capability: {msg}"
    );
}

/// A missing safety net is a permanent property of the backend, not
/// something a user can act on — so it must never show up as a warning.
#[test]
fn writes_succeed_with_no_safety_net() {
    let f = fixture_without_git();
    let t = f.app.add("still works").unwrap();
    assert_eq!(f.app.list(false).unwrap().len(), 1);
    f.app.set_state(&t.key, "doing").unwrap();
    assert!(
        f.app.drain_warnings().is_empty(),
        "a missing safety net is not a warning — it is a property of the backend"
    );
}

/// A `LocalDbBackend`-backed fixture: the only backend in the workspace that
/// serves `ChangeSet::Delta`. Like `fixture_without_git`, there is no work
/// tree for git to hold, so the safety net is `None`.
struct LocalDbFixture {
    _dir: tempfile::TempDir,
    app: App,
}

fn local_db_fixture() -> LocalDbFixture {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("p.toml"), CFG).unwrap();
    let backend = LocalDbBackend::open_in_memory(dir.path().join("p.toml")).unwrap();
    let index = SqliteIndex::open_in_memory().unwrap();
    LocalDbFixture {
        app: App::new(Box::new(backend), index, None, "p".into()),
        _dir: dir,
    }
}

#[test]
fn local_db_add_with_preserves_the_body() {
    let f = local_db_fixture();
    let added = f
        .app
        .add_with(cadet_app::TaskDraft {
            title: "described task".into(),
            body: "\nOne-line description.\n".into(),
            ..Default::default()
        })
        .unwrap();

    assert_eq!(added.body, "\nOne-line description.\n");
    assert_eq!(
        f.app.get_by_key(&added.key).unwrap().body,
        "\nOne-line description.\n"
    );
}

#[test]
fn a_delta_updates_the_cache_without_a_full_rescan() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, 0);
    let mut a = app.add("first").unwrap();
    app.add("second").unwrap();
    app.reconcile(1_000).unwrap();

    a.state = "doing".into();
    cadet_core::Backend::put(&raw, a.clone(), None, cadet_core::PutOptions::default()).unwrap();
    let report = app.reconcile(2_000).unwrap();

    assert_eq!(
        report.updated, 1,
        "only the changed task should be in the delta"
    );
    let listed = app.list(true).unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|task| task.updated.is_some()));
    assert_eq!(
        listed.iter().find(|t| t.key == a.key).unwrap().state,
        "doing"
    );
}

#[test]
fn deleting_the_index_rebuilds_a_local_db_project_from_the_backend() {
    let f = local_db_fixture();
    f.app.add("survivor").unwrap();
    f.app.reconcile(1_000).unwrap();

    f.app.clear_index().unwrap();
    f.app.reconcile(2_000).unwrap();

    let listed = f.app.list(true).unwrap();
    assert_eq!(listed.len(), 1, "a lost cursor must force a full snapshot");
    assert_eq!(listed[0].title, "survivor");
}

/// Review finding 2 (CRITICAL): the snapshot arm of `reconcile` never stored
/// a cursor (`ChangeSet::Snapshot` used to carry none), so once
/// `LocalDbBackend`'s prune floor had risen above zero — which any ordinary
/// use does, just by consuming deltas — a `clear_index` (which drops our
/// stored cursor but not the backend's own floor) permanently pinned every
/// later reconcile onto the full-snapshot path: it asks from zero, zero is
/// below the floor, back to a snapshot, which (with no cursor to store)
/// leaves the next ask at zero again. There was no recovery. This must
/// clear the index only AFTER the floor has risen past zero — the existing
/// `deleting_the_index_rebuilds_a_local_db_project_from_the_backend` test
/// above does not, which is exactly why it missed this.
#[test]
fn a_lost_cursor_after_the_prune_floor_has_risen_still_recovers_to_delta_mode() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, 0);
    app.add("one").unwrap();
    app.reconcile(1_000).unwrap();
    app.add("two").unwrap();
    app.reconcile(2_000).unwrap();
    // The floor has now risen past zero: two deltas have been served and
    // consumed.

    app.clear_index().unwrap();
    let snapshot_report = app.reconcile(3_000).unwrap();
    assert_eq!(
        app.list(true).unwrap().len(),
        2,
        "the rebuild itself must still recover both tasks"
    );
    let _ = snapshot_report;

    // The decisive check: a change made AFTER the rebuild must come back as
    // a cheap delta containing only that one change, not another full
    // snapshot of everything. Under the bug this stays a snapshot forever,
    // because no cursor was ever stored by the reconcile just above.
    let three = arriving_task(&cadet_core::TaskKey::new("P", 3), "three", 1);
    cadet_core::Backend::put(&raw, three, None, cadet_core::PutOptions::default()).unwrap();
    let r = app.reconcile(4_000).unwrap();
    assert_eq!(
        r.adopted + r.updated,
        1,
        "a persisted cursor must have been stored by the snapshot-fallback \
         reconcile — otherwise every later reconcile re-adopts everything, got {r:?}"
    );
    assert_eq!(app.list(true).unwrap().len(), 3);
}

/// Review finding 3 (IMPORTANT): `apply_delta` ran neither `resolve_duplicates`
/// nor the warn-and-drop sweep `assemble_cache` runs on the snapshot path, so
/// a duplicate key reaching `cache_upsert_tasks` hit `tasks_unique_key` and
/// returned `Err`. Because every CLI command reconciles first, that one
/// duplicate bricked every command in the project — `ls` included — and did
/// not clear on its own. This constructs the arrival-order case
/// `resolve_duplicates` cannot see by itself: a second `LocalDbBackend`
/// handle onto the same on-disk database writes a colliding key directly
/// (independent devices syncing the same store, or a hand-restored backup),
/// so the very next reconcile's delta contains only the ONE new upsert
/// colliding against an already-cached, untouched task — not two upserts in
/// the same batch.
#[test]
fn a_delta_with_one_upsert_colliding_against_an_already_cached_task_does_not_brick_the_project() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("p.toml"), CFG).unwrap();
    let db_path = dir.path().join("p.db");

    let backend = LocalDbBackend::open(&db_path).unwrap();
    let index = SqliteIndex::open_in_memory().unwrap();
    let app = App::new(
        Box::new(DeltaBackend {
            inner: backend,
            canonicalize_due: false,
        }),
        index,
        None,
        "p".into(),
    );
    let first = app.add("first").unwrap();
    app.reconcile(1_000).unwrap();

    // A second handle onto the same store, standing in for a different
    // device or a direct restore — anything that can hand this project a
    // task under a key it already has, without going through `App::add`
    // (which would never mint a colliding key itself).
    let raw = LocalDbBackend::open(&db_path).unwrap();
    let collider = cadet_core::Task {
        uid: cadet_core::TaskUid::generate(),
        key: first.key.clone(),
        title: "collider".into(),
        state: "todo".into(),
        created: jiff::Timestamp::now(),
        updated: jiff::Timestamp::now(),
        due: None,
        priority: cadet_core::Priority::Normal,
        tags: vec![],
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: Default::default(),
        body: String::new(),
    };
    cadet_core::Backend::put(&raw, collider, None, cadet_core::PutOptions::default()).unwrap();

    let r = app
        .reconcile(2_000)
        .expect("one duplicate key must not brick reconcile, let alone every later `ls`");

    let listed = app.list(true).unwrap();
    assert_eq!(
        listed.len(),
        2,
        "both the original and the collider must be visible, got {listed:?}"
    );
    let mut keys: Vec<String> = listed.iter().map(|t| t.key.to_string()).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(
        keys.len(),
        2,
        "the duplicate key must have been resolved, got {listed:?}"
    );
    assert_eq!(
        r.renumbered, 1,
        "the incoming collider must be the one renumbered"
    );
    assert!(
        listed
            .iter()
            .any(|t| t.title == "first" && t.key == first.key),
        "the already-cached task must keep its key, got {listed:?}"
    );
}

#[test]
fn a_bulk_move_leaves_one_commit_for_the_whole_batch() {
    let f = fixture();
    let keys: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|t| f.app.add(t).unwrap().key)
        .collect();
    let before: usize = commit_count(&f.repo_dir, &f.vault_path).parse().unwrap();

    assert_eq!(f.app.move_tasks(&keys, "doing").unwrap(), 3);

    let after: usize = commit_count(&f.repo_dir, &f.vault_path).parse().unwrap();
    assert_eq!(
        after - before,
        1,
        "a bulk move must be one commit, not one per task"
    );
    for s in f.app.list(false).unwrap() {
        assert_eq!(s.state, "doing", "{s:?}");
    }
}

#[test]
fn a_bulk_move_rescues_a_task_whose_state_is_no_longer_declared() {
    let f = fixture();
    let key = f.app.add("stuck").unwrap().key;
    f.app.set_state(&key, "doing").unwrap();
    // The state is removed from the workflow while a task still holds it.
    std::fs::write(
        f.vault_path.join("project.toml"),
        CFG.replace(
            r#"states = ["todo", "doing", "done"]"#,
            r#"states = ["todo", "done"]"#,
        ),
    )
    .unwrap();

    assert!(
        f.app.set_state(&key, "todo").is_err(),
        "the ordinary write path must still refuse a stranded task"
    );
    assert_eq!(f.app.stranded().unwrap().len(), 1);

    assert_eq!(
        f.app
            .move_tasks(std::slice::from_ref(&key), "todo")
            .unwrap(),
        1
    );
    assert!(f.app.stranded().unwrap().is_empty());
    assert_eq!(f.app.get_by_key(&key).unwrap().state, "todo");
}

#[test]
fn a_bulk_move_rejects_an_undeclared_destination() {
    let f = fixture();
    let key = f.app.add("a").unwrap().key;
    assert!(f.app.move_tasks(&[key], "nope").is_err());
}

#[test]
fn a_bulk_move_of_nothing_leaves_no_commit() {
    let f = fixture();
    let key = f.app.add("a").unwrap().key;
    let before = commit_count(&f.repo_dir, &f.vault_path);
    assert_eq!(f.app.move_tasks(&[key], "todo").unwrap(), 0);
    assert_eq!(commit_count(&f.repo_dir, &f.vault_path), before);
}

#[test]
fn listing_groups_tasks_by_the_declared_state_order() {
    let f = fixture();
    let a = f.app.add("a").unwrap().key;
    let b = f.app.add("b").unwrap().key;
    let c = f.app.add("c").unwrap().key;
    f.app.set_state(&a, "doing").unwrap();
    f.app.set_state(&c, "doing").unwrap();
    let _ = b;

    let states: Vec<String> = f
        .app
        .list(false)
        .unwrap()
        .into_iter()
        .map(|s| s.state)
        .collect();
    assert_eq!(
        states,
        vec!["todo", "doing", "doing"],
        "declared order wins"
    );

    // Within a group the existing due/priority/key ordering survives.
    let keys: Vec<String> = f
        .app
        .list(false)
        .unwrap()
        .into_iter()
        .filter(|s| s.state == "doing")
        .map(|s| s.key.to_string())
        .collect();
    assert_eq!(keys, vec![a.to_string(), c.to_string()]);
}

#[test]
fn a_stranded_state_sorts_last() {
    let f = fixture();
    let a = f.app.add("a").unwrap().key;
    let b = f.app.add("b").unwrap().key;
    f.app.set_state(&a, "doing").unwrap();
    std::fs::write(
        f.vault_path.join("project.toml"),
        CFG.replace(
            r#"states = ["todo", "doing", "done"]"#,
            r#"states = ["todo", "done"]"#,
        ),
    )
    .unwrap();

    let keys: Vec<String> = f
        .app
        .list(false)
        .unwrap()
        .into_iter()
        .map(|s| s.key.to_string())
        .collect();
    assert_eq!(keys, vec![b.to_string(), a.to_string()]);
}

#[test]
fn add_and_its_undo_leave_every_file_that_holds_a_name_it_could_use() {
    let f = fixture();
    f.app.add("earlier").unwrap();
    let notes = [
        ("collide.md", "an ordinary note\n"),
        (
            "collide-P-2.md",
            "---\ntitle: a note of my own\ndue:\n  - 2026-01-05\n---\nbody\n",
        ),
    ];
    for (name, text) in notes {
        std::fs::write(f.vault_path.join(name), text).unwrap();
    }
    let assert_notes_are_intact = || {
        for (name, text) in notes {
            let path = f.vault_path.join(name);
            assert_eq!(std::fs::read_to_string(path).unwrap(), text);
        }
    };

    let t = f
        .app
        .add_with(cadet_app::TaskDraft {
            title: "collide".into(),
            due: Some("2026-08-10".into()),
            ..Default::default()
        })
        .unwrap();

    assert_eq!(t.key.to_string(), "P-2");
    assert_notes_are_intact();
    let src = std::fs::read_to_string(f.vault_path.join("collide-P-2-2.md")).unwrap();
    assert!(src.contains("\ndue: 2026-08-10\n"), "{src}");
    assert_eq!(
        f.app.get_by_key(&t.key).unwrap().due.as_deref(),
        Some("2026-08-10")
    );

    f.app.undo().unwrap();
    assert_notes_are_intact();
    assert_eq!(markdown_file_count(&f), 3);
    assert!(f.vault_path.join("earlier.md").exists());
}

/// Pins that `App::move_tasks` still passes the default options. The
/// conformance helper proves the backend honours them, not that this caller
/// asks for them.
#[test]
fn a_bulk_state_move_leaves_a_handwritten_due_spelling_alone() {
    let f = fixture();
    let t = f.app.add("movable").unwrap();
    rewrite_due_line(&f, "movable.md", "due: 2026-8-10\n");

    let moved = f
        .app
        .move_tasks(std::slice::from_ref(&t.key), "doing")
        .unwrap();

    assert_eq!(moved, 1);
    let src = std::fs::read_to_string(f.vault_path.join("movable.md")).unwrap();
    assert!(src.contains("\ndue: 2026-8-10\n"), "{src}");
    assert!(src.contains("\nstate: doing\n"), "{src}");
    assert_eq!(
        f.app.get_by_key(&t.key).unwrap().due.as_deref(),
        Some("2026-08-10"),
        "the bytes are only half of it — the preserved text must still read \
         back as the calendar day it names"
    );
}

/// The renumber writes in `reconcile` pass `PutOptions::default()` for the
/// same reason, and a renumber rewrites a task the user never asked to edit —
/// the one place a silent re-spelling would be easiest to miss.
#[test]
fn a_renumber_leaves_a_handwritten_due_spelling_alone() {
    let f = fixture();
    for (n, title, created) in [
        (1, "mine", "2026-01-01T00:00:00Z"),
        (2, "theirs", "2026-01-02T00:00:00Z"),
    ] {
        std::fs::write(
            f.vault_path.join(format!("{title}.md")),
            format!(
                "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5F0{n}\nkey: P-1\ntitle: {title}\nstate: todo\ncreated: {created}\nupdated: {created}\ndue: 2026-8-10\n---\n"
            ),
        )
        .unwrap();
    }
    f.app.reconcile(0).unwrap();

    assert_eq!(f.app.reconcile(60_001).unwrap().renumbered, 1);

    let loser = std::fs::read_to_string(f.vault_path.join("theirs.md")).unwrap();
    assert!(loser.contains("\nkey: P-2\n"), "{loser}");
    assert!(loser.contains("\ndue: 2026-8-10\n"), "{loser}");
    assert_eq!(
        f.app
            .get_by_key(&cadet_core::TaskKey::new("P", 2))
            .unwrap()
            .due
            .as_deref(),
        Some("2026-08-10"),
        "the bytes are only half of it — the preserved text must still read \
         back as the calendar day it names"
    );
}

/// The `apply_delta` renumber writes pass the default options too. No backend
/// in the workspace can observe it: the delta arm is only taken for
/// `LocalDbBackend`, which stores no author text and ignores `options`.
///
/// So this stands in for a Delta-serving backend that does have author text to
/// lose, with the two halves `MarkdownBackend` has and `LocalDbBackend` does
/// not: `due` reaches the model in its canonical spelling, and a write that
/// does not ask for normalization leaves the stored text alone while it still
/// names the task's day. `expected` has to be checked here rather than passed
/// down, because a revision the caller took from this canonical view would
/// never match `inner`'s own raw row.
struct DeltaBackend {
    inner: LocalDbBackend,
    canonicalize_due: bool,
}

impl DeltaBackend {
    fn canonical(mut task: cadet_core::Task) -> cadet_core::Task {
        if let Some(due) = task.due.as_deref()
            && let Ok(day) = cadet_core::canonical_due_date(due)
        {
            task.due = Some(day);
        }
        task
    }
}

impl cadet_core::Backend for DeltaBackend {
    fn capabilities(&self) -> cadet_core::SourceCapabilities {
        self.inner.capabilities()
    }

    fn load_project(&self) -> Result<cadet_core::ProjectConfig, cadet_core::BackendError> {
        self.inner.load_project()
    }

    fn save_project(&self, cfg: cadet_core::ProjectConfig) -> Result<(), cadet_core::BackendError> {
        self.inner.save_project(cfg)
    }

    fn get(
        &self,
        uid: cadet_core::TaskUid,
    ) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
        let task = self.inner.get(uid)?;
        Ok(if self.canonicalize_due {
            task.map(Self::canonical)
        } else {
            task
        })
    }

    fn put(
        &self,
        mut task: cadet_core::Task,
        expected: Option<cadet_core::Revision>,
        options: cadet_core::PutOptions,
    ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
        if !self.canonicalize_due {
            return self.inner.put(task, expected, options);
        }
        let stored = self.inner.get(task.uid.clone())?;
        if let Some(want) = expected {
            let current = stored
                .clone()
                .map(Self::canonical)
                .map(|t| cadet_core::revision(&t));
            if current != Some(want) {
                return Err(cadet_core::BackendError::RevisionMismatch);
            }
        }
        if !options.normalize_due_spelling
            && let Some(text) = stored.as_ref().and_then(|t| t.due.as_deref())
            && cadet_core::canonical_due_date(text).ok() == task.due
        {
            task.due = Some(text.to_string());
        }
        self.inner.put(task, None, options)
    }

    fn delete(
        &self,
        uid: cadet_core::TaskUid,
        expected: Option<cadet_core::Revision>,
    ) -> Result<(), cadet_core::BackendError> {
        self.inner.delete(uid, expected)
    }

    fn adopt(
        &self,
        path: String,
        uid: cadet_core::TaskUid,
        key: cadet_core::TaskKey,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<cadet_core::TaskUid>,
    ) -> Result<cadet_core::Task, cadet_core::BackendError> {
        self.inner.adopt(path, uid, key, now, possible_duplicate_of)
    }

    fn scan(
        &self,
        since: Option<cadet_core::Cursor>,
    ) -> Result<cadet_core::ChangeSet, cadet_core::BackendError> {
        let scan = self.inner.scan(since)?;
        if !self.canonicalize_due {
            return Ok(scan);
        }
        Ok(match scan {
            cadet_core::ChangeSet::Snapshot {
                snapshot,
                tasks,
                cursor,
            } => cadet_core::ChangeSet::Snapshot {
                snapshot,
                tasks: tasks
                    .into_iter()
                    .map(|(k, t)| (k, Self::canonical(t)))
                    .collect(),
                cursor,
            },
            cadet_core::ChangeSet::Delta {
                upserts,
                deletes,
                cursor,
            } => cadet_core::ChangeSet::Delta {
                upserts: upserts.into_iter().map(Self::canonical).collect(),
                deletes,
                cursor,
            },
            cadet_core::ChangeSet::Partial {
                upserts,
                deletes,
                reason,
            } => cadet_core::ChangeSet::Partial {
                upserts: upserts.into_iter().map(Self::canonical).collect(),
                deletes,
                reason,
            },
        })
    }

    fn snapshots_are_complete_truth(&self) -> bool {
        !self.canonicalize_due
    }

    fn persisted_high_water(&self) -> Result<Option<u32>, cadet_core::BackendError> {
        self.inner.persisted_high_water()
    }

    fn persist_high_water(&self, min_value: u32) -> Result<(), cadet_core::BackendError> {
        self.inner.persist_high_water(min_value)
    }

    fn reserve_next_key_number(&self, floor: u32) -> Result<Option<u32>, cadet_core::BackendError> {
        self.inner.reserve_next_key_number(floor)
    }
}

fn delta_key_fixture(dir: &tempfile::TempDir, mark: u32) -> (App, LocalDbBackend) {
    std::fs::write(dir.path().join("p.toml"), CFG).unwrap();
    let db_path = dir.path().join("p.db");
    let backend = LocalDbBackend::open(&db_path).unwrap();
    let index = SqliteIndex::open_in_memory().unwrap();
    index.bump_high_water("p", mark).unwrap();
    let app = App::new(
        Box::new(DeltaBackend {
            inner: backend,
            canonicalize_due: false,
        }),
        index,
        None,
        "p".into(),
    );
    (app, LocalDbBackend::open(&db_path).unwrap())
}

/// An `App` over a due-normalizing delta backend, plus a plain handle onto
/// the same database. Assertions read through the plain handle: what is at
/// stake is the stored text, and the wrapper's own `get` canonicalizes it away.
fn delta_due_fixture(dir: &tempfile::TempDir) -> (App, LocalDbBackend) {
    std::fs::write(dir.path().join("p.toml"), CFG).unwrap();
    let db_path = dir.path().join("p.db");
    let app = App::new(
        Box::new(DeltaBackend {
            inner: LocalDbBackend::open(&db_path).unwrap(),
            canonicalize_due: true,
        }),
        SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    (app, LocalDbBackend::open(&db_path).unwrap())
}

fn arriving_task(key: &cadet_core::TaskKey, title: &str, created_ms: i64) -> cadet_core::Task {
    cadet_core::Task {
        uid: cadet_core::TaskUid::generate(),
        key: key.clone(),
        title: title.into(),
        state: "todo".into(),
        created: jiff::Timestamp::from_millisecond(created_ms).unwrap(),
        updated: jiff::Timestamp::from_millisecond(created_ms).unwrap(),
        due: Some("2026-8-10".into()),
        priority: cadet_core::Priority::Normal,
        tags: vec![],
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: Default::default(),
        body: String::new(),
    }
}

// `assemble_cache` keeps a group's first member in uid order, so the survivor has to be fixed.
fn arriving_task_with_uid(
    uid: &str,
    key: &cadet_core::TaskKey,
    title: &str,
    created_ms: i64,
) -> cadet_core::Task {
    cadet_core::Task {
        uid: cadet_core::TaskUid::parse(uid).unwrap(),
        ..arriving_task(key, title, created_ms)
    }
}

fn stored_due(raw: &LocalDbBackend, uid: &cadet_core::TaskUid) -> Option<String> {
    cadet_core::Backend::get(raw, uid.clone())
        .unwrap()
        .unwrap()
        .due
}

fn stored_key(raw: &LocalDbBackend, uid: &cadet_core::TaskUid) -> cadet_core::TaskKey {
    cadet_core::Backend::get(raw, uid.clone())
        .unwrap()
        .unwrap()
        .key
}

/// `apply_delta`'s first renumber write: two upserts in one delta claiming the
/// same key, which `resolve_duplicates` settles before either reaches the cache.
#[test]
fn a_delta_renumbering_two_arrivals_leaves_their_due_spelling_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_due_fixture(&dir);
    app.add("resident").unwrap();
    app.reconcile(1_000).unwrap();

    let contested = cadet_core::TaskKey::new("P", 5);
    let theirs = arriving_task(&contested, "theirs", 1);
    let mine = arriving_task(&contested, "mine", 2);
    for t in [&theirs, &mine] {
        cadet_core::Backend::put(&raw, t.clone(), None, cadet_core::PutOptions::default()).unwrap();
    }

    assert_eq!(
        app.reconcile(2_000).unwrap().renumbered,
        1,
        "one of the two arrivals must have been renumbered"
    );
    assert_eq!(
        stored_key(&raw, &theirs.uid),
        contested,
        "the older arrival must keep the contested key"
    );
    assert_eq!(
        stored_key(&raw, &mine.uid),
        cadet_core::TaskKey::new("P", 6),
        "the renumbered arrival must have been written back under its new key"
    );
    for t in [&theirs, &mine] {
        assert_eq!(
            stored_due(&raw, &t.uid).as_deref(),
            Some("2026-8-10"),
            "`{}` must keep the spelling it arrived with",
            t.title
        );
    }
}

/// `apply_delta`'s second renumber write: one upsert colliding against a task
/// the cache already holds, which `resolve_duplicates` cannot see at all
/// because only the newcomer is in the batch.
#[test]
fn a_delta_renumbering_one_arrival_leaves_its_due_spelling_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_due_fixture(&dir);
    let resident = app.add("resident").unwrap();
    app.reconcile(1_000).unwrap();

    let collider = arriving_task(&resident.key, "collider", 1);
    cadet_core::Backend::put(
        &raw,
        collider.clone(),
        None,
        cadet_core::PutOptions::default(),
    )
    .unwrap();

    assert_eq!(
        app.reconcile(2_000).unwrap().renumbered,
        1,
        "the incoming collider must be the one renumbered"
    );
    assert_eq!(
        app.get_by_key(&cadet_core::TaskKey::new("P", 2))
            .unwrap()
            .uid,
        collider.uid,
        "the collider must be the task that moved to P-2"
    );
    assert_eq!(
        stored_due(&raw, &collider.uid).as_deref(),
        Some("2026-8-10"),
        "the collider must keep the spelling it arrived with"
    );
}

#[test]
fn a_delta_renumbering_one_arrival_is_held_when_task_key_numbers_are_exhausted() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, u32::MAX - 1);
    let resident = app.add("resident").unwrap();
    assert_eq!(resident.key, cadet_core::TaskKey::new("P", u32::MAX));
    app.reconcile(1_000).unwrap();
    app.drain_warnings();

    let collider = arriving_task(&resident.key, "collider", 1);
    cadet_core::Backend::put(
        &raw,
        collider.clone(),
        None,
        cadet_core::PutOptions::default(),
    )
    .unwrap();

    assert_eq!(app.reconcile(2_000).unwrap().renumbered, 0);
    assert_eq!(
        app.drain_warnings(),
        vec![held_back_at_the_ceiling("collider")]
    );
    assert_eq!(
        stored_key(&raw, &collider.uid),
        cadet_core::TaskKey::new("P", u32::MAX)
    );
    assert_eq!(
        stored_key(&raw, &resident.uid),
        cadet_core::TaskKey::new("P", u32::MAX)
    );
    let tasks = match cadet_core::Backend::scan(&raw, None).unwrap() {
        cadet_core::ChangeSet::Snapshot { tasks, .. } => tasks,
        _ => panic!("expected a snapshot"),
    };
    assert_eq!(tasks.len(), 2);
    assert!(
        tasks
            .values()
            .all(|task| task.key == cadet_core::TaskKey::new("P", u32::MAX))
    );
    // The held row must be out of `parsed` before `assemble_cache`, or
    // `cache_upsert_tasks` trades the exhaustion error for a `tasks_unique_key`
    // abort on the resident's key.
    assert_eq!(
        app.get_by_key(&cadet_core::TaskKey::new("P", u32::MAX))
            .unwrap()
            .uid,
        resident.uid
    );
}

fn stored_renumbered_from(
    raw: &LocalDbBackend,
    uid: &cadet_core::TaskUid,
) -> Option<cadet_core::TaskKey> {
    cadet_core::Backend::get(raw, uid.clone())
        .unwrap()
        .unwrap()
        .renumbered_from
}

#[test]
fn two_delta_colliders_on_one_resident_key_apply_nothing_at_the_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, u32::MAX - 2);
    let contested = cadet_core::TaskKey::new("P", u32::MAX - 1);
    let resident = app.add("resident").unwrap();
    assert_eq!(resident.key, contested);
    app.reconcile(1_000).unwrap();
    app.drain_warnings();

    let theirs = arriving_task(&contested, "theirs", 1);
    let mine = arriving_task(&contested, "mine", 2);
    for t in [&theirs, &mine] {
        cadet_core::Backend::put(&raw, t.clone(), None, cadet_core::PutOptions::default()).unwrap();
    }

    let assert_nothing_applied = || {
        for t in [&theirs, &mine, &resident] {
            assert_eq!(
                stored_key(&raw, &t.uid),
                contested,
                "`{}` must still be stored under the key it came with",
                t.title
            );
            assert_eq!(
                stored_renumbered_from(&raw, &t.uid),
                None,
                "`{}` must carry no renumber breadcrumb",
                t.title
            );
        }
        let stored = match cadet_core::Backend::scan(&raw, None).unwrap() {
            cadet_core::ChangeSet::Snapshot { tasks, .. } => tasks,
            _ => panic!("expected a snapshot"),
        };
        assert_eq!(stored.len(), 3);
        assert!(stored.values().all(|t| t.key == contested));
        assert_eq!(
            app.get_by_key(&contested).unwrap().uid,
            resident.uid,
            "the cache must hold the resident alone under the contested key"
        );
        let listed: Vec<String> = app
            .list(true)
            .unwrap()
            .into_iter()
            .map(|s| s.title)
            .collect();
        assert_eq!(listed, vec!["resident".to_string()]);
    };

    let report = app.reconcile(2_000).unwrap();
    assert_eq!(report.renumbered, 0);
    let first = app.drain_warnings();
    for t in [&theirs, &mine] {
        assert!(
            first.contains(&held_back_at_the_ceiling(&t.title)),
            "`{}` must be named as held back, got {first:?}",
            t.title
        );
    }
    assert_nothing_applied();

    assert_eq!(app.reconcile(3_000).unwrap().renumbered, 0);
    assert_eq!(
        app.drain_warnings(),
        first,
        "the delta must be re-delivered, so the same rows are named again"
    );
    assert_nothing_applied();

    assert_eq!(
        app.add("after").unwrap().key,
        cadet_core::TaskKey::new("P", u32::MAX),
        "the high-water mark must still be one below the ceiling"
    );
}

#[test]
fn one_delta_collider_on_one_resident_key_renumbers_when_the_budget_exactly_fits() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, u32::MAX - 2);
    let contested = cadet_core::TaskKey::new("P", u32::MAX - 1);
    let resident = app.add("resident").unwrap();
    assert_eq!(resident.key, contested);
    app.reconcile(1_000).unwrap();
    app.drain_warnings();

    let collider = arriving_task(&contested, "collider", 1);
    cadet_core::Backend::put(
        &raw,
        collider.clone(),
        None,
        cadet_core::PutOptions::default(),
    )
    .unwrap();

    let report = app.reconcile(2_000).unwrap();
    assert_eq!(report.renumbered, 1);
    assert_eq!(report.held_from_list, 0);
    assert_eq!(
        stored_key(&raw, &collider.uid),
        cadet_core::TaskKey::new("P", u32::MAX),
        "the last free number must be spent on the collider"
    );
    assert_eq!(
        stored_renumbered_from(&raw, &collider.uid),
        Some(contested.clone())
    );
    assert_eq!(stored_key(&raw, &resident.uid), contested);
    assert_eq!(stored_renumbered_from(&raw, &resident.uid), None);
    assert_eq!(app.drain_warnings(), Vec::<String>::new());
    let mut listed: Vec<String> = app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|s| format!("{} {}", s.key, s.title))
        .collect();
    listed.sort();
    assert_eq!(
        listed,
        vec![
            "P-4294967294 resident".to_string(),
            "P-4294967295 collider".to_string(),
        ]
    );
}

#[test]
fn a_read_at_the_budget_boundary_holds_back_instead_of_aborting() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, u32::MAX - 3);
    let first = app.add("resident one").unwrap();
    let second = app.add("resident two").unwrap();
    assert_eq!(first.key, cadet_core::TaskKey::new("P", u32::MAX - 2));
    assert_eq!(second.key, cadet_core::TaskKey::new("P", u32::MAX - 1));
    app.reconcile(1_000).unwrap();
    app.drain_warnings();

    // One number left, two colliders: only the budget check keeps the second mint off the ceiling.
    let one = arriving_task(&first.key, "collider one", 1);
    let two = arriving_task(&second.key, "collider two", 2);
    for t in [&one, &two] {
        cadet_core::Backend::put(&raw, t.clone(), None, cadet_core::PutOptions::default()).unwrap();
    }

    let report = app
        .reconcile(2_000)
        .expect("a read must hold back rather than propagate KeySpaceExhausted");
    assert_eq!(report.renumbered, 0);
    assert_eq!(report.held_from_list, 2);
    let mut warnings = app.drain_warnings();
    warnings.sort();
    assert_eq!(
        warnings,
        vec![
            held_back_one_below_the_ceiling("collider one"),
            held_back_one_below_the_ceiling("collider two"),
        ]
    );

    for (collider, resident) in [(&one, &first), (&two, &second)] {
        assert_eq!(stored_key(&raw, &collider.uid), resident.key);
        assert_eq!(stored_renumbered_from(&raw, &collider.uid), None);
        assert_eq!(app.get_by_key(&resident.key).unwrap().uid, resident.uid);
    }

    assert_eq!(
        app.add("after").unwrap().key,
        cadet_core::TaskKey::new("P", u32::MAX),
        "the held pass must leave the last number mintable"
    );
    assert_key_space_exhausted(&app.add("beyond").unwrap_err(), u32::MAX);
}

#[test]
fn a_batch_hold_at_the_ceiling_is_reported_again_on_the_next_pass() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, u32::MAX);
    let contested = cadet_core::TaskKey::new("P", u32::MAX);
    let theirs = arriving_task_with_uid("01ARZ3NDEKTSV4RRFFQ69G5FA1", &contested, "theirs", 1);
    let mine = arriving_task_with_uid("01ARZ3NDEKTSV4RRFFQ69G5FA2", &contested, "mine", 2);
    for t in [&theirs, &mine] {
        cadet_core::Backend::put(&raw, t.clone(), None, cadet_core::PutOptions::default()).unwrap();
    }

    // No index row holds the contested key, so this lands in the refusal arm
    // shared with the snapshot path rather than the budget branch.
    // The second pass is the assertion: an advanced cursor would hand it an
    // empty delta, and the row would be missing from the list from here on with
    // nothing said about it.
    for now in [1_000, 2_000] {
        assert_eq!(app.reconcile(now).unwrap().renumbered, 0);
        let warnings = app.drain_warnings();
        for t in [&theirs, &mine] {
            assert!(
                warnings.contains(&keeps_the_duplicate_key_at_the_ceiling(&t.title)),
                "the pass at t={now} must name `{}`, got {warnings:?}",
                t.title
            );
            assert_eq!(stored_key(&raw, &t.uid), contested);
        }
        let listed: Vec<String> = app
            .list(true)
            .unwrap()
            .into_iter()
            .map(|s| s.title)
            .collect();
        assert_eq!(
            listed,
            vec!["theirs".to_string()],
            "the lower uid keeps the key and stays listed at t={now}"
        );
        // R-1's invariant, and the reason the refusal arm has a message of its
        // own: whichever member the pass drops is the only one told it is gone.
        // Each pass owes the message of the arm it takes — `assemble_cache`
        // hides the extra row on the first pass, and once one member is cached
        // the second reaches `apply_delta`'s budget branch and holds it back.
        let absence = if now == 1_000 {
            "2 tasks claim key P-4294967295 — `mine` is hidden from the list until that is \
             resolved"
                .to_string()
        } else {
            held_back_at_the_ceiling("mine")
        };
        assert!(
            warnings.contains(&absence),
            "the pass at t={now} must report `mine` absent as {absence:?}, got {warnings:?}"
        );
        assert!(
            !warnings.iter().any(|w| {
                w.contains("`theirs`")
                    && (w.contains("is hidden from the list")
                        || w.contains("is held back from the list"))
            }),
            "the listed member must not be reported absent, got {warnings:?}"
        );
    }
}

#[test]
fn a_snapshot_hold_at_the_ceiling_is_reported_again_on_the_next_pass() {
    let dir = tempfile::tempdir().unwrap();
    let (first, raw) = delta_key_fixture(&dir, u32::MAX);
    let innocent = arriving_task(&cadet_core::TaskKey::new("P", 1), "innocent", 1);
    cadet_core::Backend::put(
        &raw,
        innocent.clone(),
        None,
        cadet_core::PutOptions::default(),
    )
    .unwrap();
    // Each served delta raises `prune_floor` to the cursor it answered, so two
    // passes leave it above zero. That is what later sends a scan with no
    // stored cursor down the full-snapshot path instead of `apply_delta`.
    first.reconcile(1_000).unwrap();
    first.reconcile(2_000).unwrap();
    first.drain_warnings();

    let contested = cadet_core::TaskKey::new("P", u32::MAX);
    let theirs = arriving_task_with_uid("01ARZ3NDEKTSV4RRFFQ69G5FA3", &contested, "theirs", 2);
    let mine = arriving_task_with_uid("01ARZ3NDEKTSV4RRFFQ69G5FA4", &contested, "mine", 3);
    for t in [&theirs, &mine] {
        cadet_core::Backend::put(&raw, t.clone(), None, cadet_core::PutOptions::default()).unwrap();
    }

    // The arm under test, asserted rather than assumed: without this the test
    // would still pass while exercising `apply_delta`'s own (already guarded)
    // cursor advance, and would pin nothing about the snapshot path.
    match cadet_core::Backend::scan(&raw, Some(cadet_core::Cursor(b"0".to_vec()))).unwrap() {
        cadet_core::ChangeSet::Snapshot { cursor, .. } => assert!(
            cursor.is_some(),
            "the fallback snapshot must carry the resume point this test is about"
        ),
        cadet_core::ChangeSet::Delta { .. } | cadet_core::ChangeSet::Partial { .. } => {
            panic!("a cursor below `prune_floor` must fall back to a full snapshot")
        }
    }

    // A fresh index over the same database: no stored cursor, so every pass
    // asks from zero and lands on the snapshot arm above.
    let (app, _) = delta_key_fixture(&dir, u32::MAX);
    for now in [3_000, 4_000] {
        assert_eq!(app.reconcile(now).unwrap().renumbered, 0);
        let warnings = app.drain_warnings();
        for t in [&theirs, &mine] {
            assert!(
                warnings.contains(&keeps_the_duplicate_key_at_the_ceiling(&t.title)),
                "the pass at t={now} must name `{}`, got {warnings:?}",
                t.title
            );
            assert_eq!(stored_key(&raw, &t.uid), contested);
        }
        assert_eq!(
            app.get_by_key(&cadet_core::TaskKey::new("P", 1))
                .unwrap()
                .uid,
            innocent.uid,
            "a row the hold did not name must still reach the cache"
        );
        assert_eq!(
            app.get_by_key(&contested).unwrap().uid,
            theirs.uid,
            "the lower uid keeps the contested key at t={now}"
        );
        // On this arm the hidden-row warning is the user's only notice that a
        // row went missing, so it has to repeat alongside the exhaustion one.
        assert!(
            warnings.contains(
                &"2 tasks claim key P-4294967295 — `mine` is hidden from the list until that \
                  is resolved"
                    .to_string()
            ),
            "the pass at t={now} must report `mine` hidden, got {warnings:?}"
        );
    }
}

#[test]
fn a_delta_hold_at_the_ceiling_still_caches_the_rows_it_did_not_hold() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, u32::MAX - 1);
    let resident = app.add("resident").unwrap();
    assert_eq!(resident.key, cadet_core::TaskKey::new("P", u32::MAX));
    app.reconcile(1_000).unwrap();
    app.drain_warnings();

    let free = cadet_core::TaskKey::new("P", 7);
    let collider = arriving_task(&resident.key, "collider", 1);
    let innocent = arriving_task(&free, "innocent", 2);
    for t in [&collider, &innocent] {
        cadet_core::Backend::put(&raw, t.clone(), None, cadet_core::PutOptions::default()).unwrap();
    }

    app.reconcile(2_000).unwrap();

    assert_eq!(
        app.get_by_key(&free).unwrap().uid,
        innocent.uid,
        "a row the hold did not name must still reach the cache"
    );
    assert_eq!(
        app.get_by_key(&resident.key).unwrap().uid,
        resident.uid,
        "the resident must keep the contested key"
    );
    let mut listed: Vec<String> = app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|s| s.title)
        .collect();
    listed.sort();
    assert_eq!(listed, vec!["innocent".to_string(), "resident".to_string()]);
    assert_eq!(
        app.drain_warnings(),
        vec![held_back_at_the_ceiling("collider")]
    );

    assert_eq!(stored_key(&raw, &collider.uid), resident.key);
    assert_eq!(stored_renumbered_from(&raw, &collider.uid), None);
    assert_eq!(stored_key(&raw, &innocent.uid), free);
    assert_eq!(stored_key(&raw, &resident.uid), resident.key);
    assert_key_space_exhausted(&app.add("after").unwrap_err(), u32::MAX);
}

#[test]
fn a_budget_hold_still_bumps_the_mark_past_the_rows_it_cached() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, u32::MAX - 4);
    let first = app.add("resident one").unwrap();
    let second = app.add("resident two").unwrap();
    assert_eq!(first.key, cadet_core::TaskKey::new("P", u32::MAX - 3));
    assert_eq!(second.key, cadet_core::TaskKey::new("P", u32::MAX - 2));
    app.reconcile(1_000).unwrap();
    app.drain_warnings();

    let survivor_key = cadet_core::TaskKey::new("P", u32::MAX - 1);
    let one = arriving_task(&first.key, "collider one", 1);
    let two = arriving_task(&second.key, "collider two", 2);
    let survivor = arriving_task(&survivor_key, "survivor", 3);
    for t in [&one, &two, &survivor] {
        cadet_core::Backend::put(&raw, t.clone(), None, cadet_core::PutOptions::default()).unwrap();
    }

    let report = app.reconcile(2_000).unwrap();
    assert_eq!(report.renumbered, 0);
    assert_eq!(report.held_from_list, 2);
    let mut warnings = app.drain_warnings();
    warnings.sort();
    assert_eq!(
        warnings,
        vec![
            held_back_one_below_the_ceiling("collider one"),
            held_back_one_below_the_ceiling("collider two"),
        ]
    );
    assert_eq!(app.get_by_key(&survivor_key).unwrap().uid, survivor.uid);

    assert_eq!(
        app.add("after").unwrap().key,
        cadet_core::TaskKey::new("P", u32::MAX),
        "the mark must have moved past the row the hold left in the cache"
    );
    let mut keys: Vec<String> = app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|s| s.key.to_string())
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "P-4294967292".to_string(),
            "P-4294967293".to_string(),
            "P-4294967294".to_string(),
            "P-4294967295".to_string(),
        ]
    );
}

#[test]
fn a_refused_pass_leaves_the_mark_where_it_found_it() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, 5);
    let free = cadet_core::TaskKey::new("P", 9);
    let innocent = arriving_task(&free, "innocent", 1);
    let contested = cadet_core::TaskKey::new("P", u32::MAX);
    let theirs = arriving_task_with_uid("01ARZ3NDEKTSV4RRFFQ69G5FC1", &contested, "theirs", 2);
    let mine = arriving_task_with_uid("01ARZ3NDEKTSV4RRFFQ69G5FC2", &contested, "mine", 3);
    for t in [&innocent, &theirs, &mine] {
        cadet_core::Backend::put(&raw, t.clone(), None, cadet_core::PutOptions::default()).unwrap();
    }

    assert_eq!(app.reconcile(1_000).unwrap().held_from_list, 1);
    let mut warnings = app.drain_warnings();
    warnings.sort();
    assert_eq!(
        warnings,
        vec![
            "2 tasks claim key P-4294967295 — `mine` is hidden from the list until that is \
             resolved"
                .to_string(),
            keeps_the_duplicate_key_at_the_ceiling("mine"),
            keeps_the_duplicate_key_at_the_ceiling("theirs"),
        ]
    );

    for t in [&theirs, &mine] {
        cadet_core::Backend::delete(&raw, t.uid.clone(), None).unwrap();
    }

    let report = app.reconcile(2_000).unwrap();
    assert_eq!(report.deleted, 2);
    assert_eq!(report.held_from_list, 0);
    assert_eq!(app.drain_warnings(), Vec::<String>::new());
    assert_eq!(
        app.list(true)
            .unwrap()
            .into_iter()
            .map(|s| s.title)
            .collect::<Vec<String>>(),
        vec!["innocent".to_string()]
    );
    assert_eq!(
        app.add("after").unwrap().key,
        cadet_core::TaskKey::new("P", 10),
        "the ceiling a refused pass reported must not outlive the rows that caused it"
    );
}

#[test]
fn a_row_a_later_pass_holds_back_stops_being_listed() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, u32::MAX - 1);
    let resident = app.add("resident").unwrap();
    assert_eq!(resident.key, cadet_core::TaskKey::new("P", u32::MAX));
    let free = cadet_core::TaskKey::new("P", 7);
    let wanderer = arriving_task(&free, "wanderer", 1);
    cadet_core::Backend::put(
        &raw,
        wanderer.clone(),
        None,
        cadet_core::PutOptions::default(),
    )
    .unwrap();
    app.reconcile(1_000).unwrap();
    app.drain_warnings();
    assert_eq!(app.get_by_key(&free).unwrap().uid, wanderer.uid);

    let moved = cadet_core::Task {
        key: resident.key.clone(),
        ..wanderer.clone()
    };
    cadet_core::Backend::put(&raw, moved, None, cadet_core::PutOptions::default()).unwrap();

    assert_eq!(app.reconcile(2_000).unwrap().held_from_list, 1);
    assert_eq!(
        app.drain_warnings(),
        vec![held_back_at_the_ceiling("wanderer")]
    );
    assert_eq!(
        app.list(true)
            .unwrap()
            .into_iter()
            .map(|s| s.title)
            .collect::<Vec<String>>(),
        vec!["resident".to_string()],
        "a row reported held back must leave the list the earlier pass put it in"
    );
}

#[test]
fn a_three_member_duplicate_group_at_the_ceiling_keeps_one_listed() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, u32::MAX);
    let contested = cadet_core::TaskKey::new("P", u32::MAX);
    let members = [
        arriving_task_with_uid("01ARZ3NDEKTSV4RRFFQ69G5FD1", &contested, "first", 1),
        arriving_task_with_uid("01ARZ3NDEKTSV4RRFFQ69G5FD2", &contested, "second", 2),
        arriving_task_with_uid("01ARZ3NDEKTSV4RRFFQ69G5FD3", &contested, "third", 3),
    ];
    for t in &members {
        cadet_core::Backend::put(&raw, t.clone(), None, cadet_core::PutOptions::default()).unwrap();
    }

    let report = app.reconcile(1_000).unwrap();
    assert_eq!(report.renumbered, 0);
    assert_eq!(report.held_from_list, 2);
    let keeps = |title: &str| {
        format!(
            "moving 2 duplicate(s) off P-4294967295 needs more task key numbers than the 0 left \
             above 4294967295 — `{title}` keeps the duplicate key until that is resolved"
        )
    };
    let hidden = |title: &str| {
        format!(
            "3 tasks claim key P-4294967295 — `{title}` is hidden from the list until that is \
             resolved"
        )
    };
    let mut warnings = app.drain_warnings();
    warnings.sort();
    assert_eq!(
        warnings,
        vec![
            hidden("second"),
            hidden("third"),
            keeps("first"),
            keeps("second"),
            keeps("third"),
        ]
    );
    for t in &members {
        assert_eq!(stored_key(&raw, &t.uid), contested);
        assert_eq!(stored_renumbered_from(&raw, &t.uid), None);
    }
    assert_eq!(
        app.list(true)
            .unwrap()
            .into_iter()
            .map(|s| s.title)
            .collect::<Vec<String>>(),
        vec!["first".to_string()]
    );
}

#[test]
fn a_pass_with_nothing_to_renumber_at_the_ceiling_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let (app, raw) = delta_key_fixture(&dir, u32::MAX - 1);
    let resident = app.add("resident").unwrap();
    assert_eq!(resident.key, cadet_core::TaskKey::new("P", u32::MAX));
    app.reconcile(1_000).unwrap();
    app.drain_warnings();

    let free = cadet_core::TaskKey::new("P", 3);
    let arrival = arriving_task(&free, "arrival", 1);
    cadet_core::Backend::put(
        &raw,
        arrival.clone(),
        None,
        cadet_core::PutOptions::default(),
    )
    .unwrap();

    let report = app.reconcile(2_000).unwrap();
    assert_eq!(report.adopted, 1);
    assert_eq!(report.renumbered, 0);
    assert_eq!(report.held_from_list, 0);
    assert_eq!(app.drain_warnings(), Vec::<String>::new());
    assert_eq!(app.get_by_key(&free).unwrap().uid, arrival.uid);
    let mut listed: Vec<String> = app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|s| s.title)
        .collect();
    listed.sort();
    assert_eq!(listed, vec!["arrival".to_string(), "resident".to_string()]);
}

struct MockState {
    config: cadet_core::ProjectConfig,
    load_project_error: Option<String>,
    scan_results:
        std::collections::VecDeque<Result<cadet_core::ChangeSet, cadet_core::BackendError>>,
    scan_calls: Vec<Option<cadet_core::Cursor>>,
    next_keys: std::collections::VecDeque<u32>,
    exhaust_keys: bool,
    allocate_calls: usize,
    authoritative: bool,
    put_calls: Vec<cadet_core::Task>,
    put_results: std::collections::VecDeque<Result<(), cadet_core::BackendError>>,
    get_tasks: std::collections::BTreeMap<cadet_core::TaskUid, cadet_core::Task>,
}

#[derive(Clone)]
struct MockBackend(std::sync::Arc<std::sync::Mutex<MockState>>);

impl MockBackend {
    fn new(config_toml: &str, authoritative: bool) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(MockState {
            config: cadet_core::ProjectConfig::parse(config_toml).unwrap(),
            load_project_error: None,
            scan_results: std::collections::VecDeque::new(),
            scan_calls: Vec::new(),
            next_keys: std::collections::VecDeque::new(),
            exhaust_keys: false,
            allocate_calls: 0,
            authoritative,
            put_calls: Vec::new(),
            put_results: std::collections::VecDeque::new(),
            get_tasks: std::collections::BTreeMap::new(),
        })))
    }
}

impl cadet_core::Backend for MockBackend {
    fn capabilities(&self) -> cadet_core::SourceCapabilities {
        cadet_core::SourceCapabilities::full()
    }

    fn load_project(&self) -> Result<cadet_core::ProjectConfig, cadet_core::BackendError> {
        let state = self.0.lock().unwrap();
        if let Some(msg) = &state.load_project_error {
            return Err(cadet_core::BackendError::Unavailable(msg.clone()));
        }
        Ok(state.config.clone())
    }

    fn save_project(&self, cfg: cadet_core::ProjectConfig) -> Result<(), cadet_core::BackendError> {
        self.0.lock().unwrap().config = cfg;
        Ok(())
    }

    fn get(
        &self,
        uid: cadet_core::TaskUid,
    ) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
        let state = self.0.lock().unwrap();
        if let Some(task) = state.get_tasks.get(&uid) {
            return Ok(Some(task.clone()));
        }
        Err(cadet_core::BackendError::Unavailable("offline".into()))
    }

    fn put(
        &self,
        task: cadet_core::Task,
        _expected: Option<cadet_core::Revision>,
        _options: cadet_core::PutOptions,
    ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
        let rev = cadet_core::revision(&task);
        let mut state = self.0.lock().unwrap();
        state.put_calls.push(task);
        if let Some(outcome) = state.put_results.pop_front() {
            outcome?;
        }
        Ok(rev)
    }

    fn delete(
        &self,
        _uid: cadet_core::TaskUid,
        _expected: Option<cadet_core::Revision>,
    ) -> Result<(), cadet_core::BackendError> {
        Ok(())
    }

    fn adopt(
        &self,
        _path: String,
        _uid: cadet_core::TaskUid,
        _key: cadet_core::TaskKey,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<cadet_core::TaskUid>,
    ) -> Result<cadet_core::Task, cadet_core::BackendError> {
        Err(cadet_core::BackendError::Unsupported {
            capability: "adopt".into(),
        })
    }

    fn scan(
        &self,
        since: Option<cadet_core::Cursor>,
    ) -> Result<cadet_core::ChangeSet, cadet_core::BackendError> {
        let mut state = self.0.lock().unwrap();
        state.scan_calls.push(since);
        state
            .scan_results
            .pop_front()
            .unwrap_or_else(|| Err(cadet_core::BackendError::Unavailable("offline".into())))
    }

    fn allocate_key_number(
        &self,
        _prefix: String,
    ) -> Result<Option<u32>, cadet_core::BackendError> {
        let mut state = self.0.lock().unwrap();
        state.allocate_calls += 1;
        if state.exhaust_keys {
            return Err(cadet_core::BackendError::KeySpaceExhausted);
        }
        Ok(state.next_keys.pop_front())
    }

    fn has_authoritative_snapshots(&self) -> bool {
        self.0.lock().unwrap().authoritative
    }
}

fn snapshot_of(
    tasks: &[cadet_core::Task],
    fixed_rev: Option<&str>,
    cursor: Option<&str>,
) -> cadet_core::ChangeSet {
    let mut observed = Vec::new();
    let mut map = std::collections::BTreeMap::new();
    for t in tasks {
        let path = t.uid.as_str().to_string();
        observed.push(cadet_core::Observed {
            uid: Some(t.uid.clone()),
            path: path.clone(),
            revision: fixed_rev
                .map(cadet_core::Revision::from_raw)
                .unwrap_or_else(|| cadet_core::revision(t)),
            unsafe_dependency_target: false,
            unidentified_dependencies: Vec::new(),
        });
        map.insert(path, t.clone());
    }
    cadet_core::ChangeSet::Snapshot {
        snapshot: cadet_core::Snapshot {
            complete: true,
            observed,
            ..Default::default()
        },
        tasks: map,
        cursor: cursor.map(|c| cadet_core::Cursor(c.as_bytes().to_vec())),
    }
}

const REMOTE_TEST_CFG: &str = r#"
[project]
id = "p"
name = "P"
prefix = "P"
[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]
[[fields]]
name = "area"
type = "str"
"#;

#[test]
fn authoritative_snapshot_replaces_cache_immediately_after_mass_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("index.db");
    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    let tasks: Vec<cadet_core::Task> = (1..=10)
        .map(|n| {
            arriving_task(
                &cadet_core::TaskKey::new("P", n),
                &format!("t{n}"),
                n as i64,
            )
        })
        .collect();
    mock.0
        .lock()
        .unwrap()
        .scan_results
        .push_back(Ok(snapshot_of(&tasks, None, Some("e:10"))));
    mock.0
        .lock()
        .unwrap()
        .scan_results
        .push_back(Ok(snapshot_of(&tasks[..2], None, Some("e:18"))));

    let app = App::new(
        Box::new(mock),
        cadet_store_sqlite::SqliteIndex::open(&db_path).unwrap(),
        None,
        "p".into(),
    );
    assert_eq!(app.reconcile(1_000).unwrap().adopted, 10);

    let inspector = cadet_store_sqlite::SqliteIndex::open(&db_path).unwrap();
    let rev = cadet_core::revision(&tasks[0]);
    inspector
        .mark_pending("p", "stale.md", &rev, 1_000)
        .unwrap();
    inspector
        .mark_pending_deletion("p", &tasks[0].uid, 1_000)
        .unwrap();
    inspector
        .mark_pending_renumber("p", tasks[0].uid.as_str(), &rev, 1_000)
        .unwrap();

    let report = app.reconcile(2_000).unwrap();
    assert_eq!(report.scan_rejected, None);
    assert_eq!(report.deleted, 8);
    let listed: Vec<String> = app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert_eq!(listed, vec!["t1", "t2"]);

    let view = inspector.view("p").unwrap();
    assert!(view.pending.is_empty());
    assert!(view.pending_deletions.is_empty());
    assert!(inspector.pending_renumbers("p").unwrap().is_empty());
}

#[test]
fn cache_matches_detects_full_task_changes_even_when_revision_is_unchanged() {
    let mock = MockBackend::new(REMOTE_TEST_CFG, false);
    let base = arriving_task(&cadet_core::TaskKey::new("P", 1), "t1", 1);
    let mut updated = base.clone();
    updated.updated = "2026-08-03T00:00:00Z".parse().unwrap();
    let mut renumbered = updated.clone();
    renumbered.renumbered_from = Some(cadet_core::TaskKey::new("OLD", 1));
    let mut duplicated = renumbered.clone();
    duplicated.possible_duplicate_of = Some(cadet_core::TaskUid::generate());
    let mut bodied = duplicated.clone();
    bodied.body = "new body".into();

    let versions = [base.clone(), updated, renumbered, duplicated, bodied];
    for v in &versions {
        mock.0
            .lock()
            .unwrap()
            .scan_results
            .push_back(Ok(snapshot_of(std::slice::from_ref(v), Some("same"), None)));
    }

    let app = App::new(
        Box::new(mock),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    for expected in &versions {
        app.reconcile(1_000).unwrap();
        assert_eq!(app.get_cached_by_key(&base.key).unwrap(), *expected);
    }
}

#[test]
fn apply_delta_persists_config_and_leaves_cache_untouched_when_load_project_unavailable() {
    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    let t1 = arriving_task(&cadet_core::TaskKey::new("P", 1), "first", 1);
    let t2 = arriving_task(&cadet_core::TaskKey::new("P", 2), "second", 2);
    mock.0
        .lock()
        .unwrap()
        .scan_results
        .push_back(Ok(snapshot_of(
            std::slice::from_ref(&t1),
            None,
            Some("e:1"),
        )));

    let app = App::new(
        Box::new(mock.clone()),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();

    {
        let mut s = mock.0.lock().unwrap();
        s.load_project_error = Some("down".into());
        s.scan_results.push_back(Ok(cadet_core::ChangeSet::Delta {
            upserts: vec![t2.clone()],
            deletes: vec![t1.uid.clone()],
            cursor: cadet_core::Cursor(b"e:3".to_vec()),
        }));
    }
    let err = app.reconcile(2_000).unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(app.get_cached_by_key(&t1.key).unwrap(), t1);
    assert!(app.get_cached_by_key(&t2.key).is_err());

    let updated_cfg = format!("{REMOTE_TEST_CFG}\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n");
    {
        let mut s = mock.0.lock().unwrap();
        s.load_project_error = None;
        s.config = cadet_core::ProjectConfig::parse(&updated_cfg).unwrap();
        s.scan_results.push_back(Ok(cadet_core::ChangeSet::Delta {
            upserts: vec![t2.clone()],
            deletes: vec![t1.uid.clone()],
            cursor: cadet_core::Cursor(b"e:3".to_vec()),
        }));
    }
    app.reconcile(3_000).unwrap();
    assert_eq!(
        app.load_cached_project()
            .unwrap()
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        vec!["area", "owner"]
    );
    assert!(app.get_cached_by_key(&t1.key).is_err());
    assert_eq!(app.get_cached_by_key(&t2.key).unwrap(), t2);
}

#[test]
fn refresh_cache_uses_delta_when_cursor_exists_and_add_uses_allocate_key_number() {
    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    mock.0
        .lock()
        .unwrap()
        .scan_results
        .push_back(Ok(snapshot_of(&[], None, Some("e:0"))));

    let app = App::new(
        Box::new(mock.clone()),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();
    mock.0.lock().unwrap().scan_calls.clear();

    let created_template = arriving_task(&cadet_core::TaskKey::new("P", 12), "remote task", 1);
    {
        let mut s = mock.0.lock().unwrap();
        s.next_keys.push_back(12);
        s.scan_results.push_back(Ok(cadet_core::ChangeSet::Delta {
            upserts: vec![created_template.clone()],
            deletes: vec![],
            cursor: cadet_core::Cursor(b"e:12".to_vec()),
        }));
    }
    let added = app.add("remote task").unwrap();
    assert_eq!(added.key, cadet_core::TaskKey::new("P", 12));
    {
        let s = mock.0.lock().unwrap();
        assert_eq!(s.allocate_calls, 1);
        assert_eq!(
            s.scan_calls,
            vec![Some(cadet_core::Cursor(b"e:0".to_vec()))]
        );
    }
    assert_eq!(
        app.get_cached_by_key(&added.key).unwrap().title,
        "remote task"
    );

    let dir = tempfile::tempdir().unwrap();
    let (local_app, _raw) = delta_key_fixture(&dir, 0);
    local_app.reconcile(1_000).unwrap();
    let local_added = local_app.add("local task").unwrap();
    assert_eq!(local_added.key, cadet_core::TaskKey::new("P", 1));
    assert_eq!(
        local_app.get_cached_by_key(&local_added.key).unwrap(),
        local_added
    );
}

#[test]
fn offline_read_methods_serve_full_cached_tasks_and_fail_cleanly_when_never_synced() {
    let empty_app = App::new(
        Box::new(MockBackend::new(REMOTE_TEST_CFG, true)),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    assert!(matches!(
        empty_app.load_cached_project(),
        Err(AppError::NoCachedProject(_))
    ));
    assert!(matches!(
        empty_app.list_cached_filtered(false, &cadet_core::TaskFilter::default()),
        Err(AppError::NoCachedProject(_))
    ));
    assert!(matches!(
        empty_app.get_cached_by_key(&cadet_core::TaskKey::new("P", 1)),
        Err(AppError::NoSuchKey(_))
    ));

    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    let mut dep = arriving_task(&cadet_core::TaskKey::new("P", 1), "prereq", 1);
    dep.state = "done".into();
    let mut task = arriving_task(&cadet_core::TaskKey::new("P", 2), "main", 2);
    task.body = "details here".into();
    task.tags = vec!["ops".into()];
    task.depends_on = vec![dep.uid.as_str().to_string()];
    task.fields
        .insert("area".into(), cadet_core::FieldValue::Str("api".into()));

    mock.0
        .lock()
        .unwrap()
        .scan_results
        .push_back(Ok(snapshot_of(
            &[dep.clone(), task.clone()],
            None,
            Some("e:2"),
        )));

    let app = App::new(
        Box::new(mock.clone()),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();

    mock.0.lock().unwrap().load_project_error = Some("offline".into());
    mock.0.lock().unwrap().scan_calls.clear();

    let cfg = app.load_cached_project().unwrap();
    assert_eq!(cfg.prefix, "P");
    let full = app.get_cached_by_key(&task.key).unwrap();
    assert_eq!(full, task);

    let filter = cadet_core::TaskFilter {
        states: vec!["todo".into()],
        fields: vec![("area".into(), cadet_core::FieldValue::Str("api".into()))],
        ..Default::default()
    };
    let mut listed = app.list_cached_filtered(false, &filter).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].uid, task.uid.as_str());

    let deps = app.cached_list_dependencies(&mut listed).unwrap();
    assert_eq!(deps[task.uid.as_str()].len(), 1);
    assert_eq!(deps[task.uid.as_str()][0].reason, None);

    let task_deps = app.cached_task_dependencies(&full).unwrap();
    assert_eq!(task_deps.len(), 1);
    assert_eq!(task_deps[0].uid, dep.uid.as_str());
    assert_eq!(mock.0.lock().unwrap().scan_calls, Vec::new());

    let mut online_listed = listed.clone();
    mock.0.lock().unwrap().load_project_error = None;
    let online_deps = app.list_dependencies(&mut online_listed, false).unwrap();
    assert_eq!(online_deps[task.uid.as_str()].len(), 1);
    assert_eq!(mock.0.lock().unwrap().scan_calls, Vec::new());
}

#[test]
fn intra_batch_duplicate_renumbering_uses_allocate_key_number() {
    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    let a = arriving_task(&cadet_core::TaskKey::new("P", 5), "winner", 1);
    let b = arriving_task(&cadet_core::TaskKey::new("P", 5), "loser", 2);
    {
        let mut s = mock.0.lock().unwrap();
        s.next_keys.push_back(11);
        s.scan_results
            .push_back(Ok(snapshot_of(&[a.clone(), b.clone()], None, Some("e:2"))));
    }
    let app = App::new(
        Box::new(mock.clone()),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    assert_eq!(app.reconcile(1_000).unwrap().renumbered, 1);
    assert_eq!(
        app.get_cached_by_key(&cadet_core::TaskKey::new("P", 11))
            .unwrap()
            .uid,
        b.uid
    );
    assert_eq!(mock.0.lock().unwrap().allocate_calls, 1);

    let c = arriving_task(&cadet_core::TaskKey::new("P", 12), "delta-winner", 3);
    let d = arriving_task(&cadet_core::TaskKey::new("P", 12), "delta-loser", 4);
    {
        let mut s = mock.0.lock().unwrap();
        s.next_keys.push_back(20);
        s.scan_results.push_back(Ok(cadet_core::ChangeSet::Delta {
            upserts: vec![c.clone(), d.clone()],
            deletes: vec![],
            cursor: cadet_core::Cursor(b"e:4".to_vec()),
        }));
    }
    assert_eq!(app.reconcile(2_000).unwrap().renumbered, 1);
    assert_eq!(
        app.get_cached_by_key(&cadet_core::TaskKey::new("P", 20))
            .unwrap()
            .uid,
        d.uid
    );
    assert_eq!(mock.0.lock().unwrap().allocate_calls, 2);
}

#[test]
fn snapshot_renumber_lost_reply_is_not_unavailable_and_earlier_landed_write_is_reported() {
    let mock1 = MockBackend::new(REMOTE_TEST_CFG, true);
    let a1 = arriving_task(&cadet_core::TaskKey::new("P", 5), "winner", 1);
    let b1 = arriving_task(&cadet_core::TaskKey::new("P", 5), "loser", 2);
    {
        let mut s = mock1.0.lock().unwrap();
        s.next_keys.push_back(11);
        s.scan_results
            .push_back(Ok(snapshot_of(&[a1, b1], None, Some("e:2"))));
        s.put_results
            .push_back(Err(cadet_core::BackendError::WriteUncertain(
                "connection reset; the change may have been saved — check with `cadet show P-11`"
                    .into(),
            )));
    }
    let app1 = App::new(
        Box::new(mock1),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    let err1 = app1.reconcile(1_000).unwrap_err();
    assert!(!err1.is_unavailable(), "{err1:?}");
    assert!(
        matches!(
            err1,
            AppError::Backend(cadet_core::BackendError::WriteUncertain(_))
        ),
        "{err1:?}"
    );
    let msg1 = err1.to_string();
    assert!(msg1.contains("the change may have been saved"), "{msg1}");
    assert!(msg1.contains("cadet show P-11"), "{msg1}");

    let mock2 = MockBackend::new(REMOTE_TEST_CFG, true);
    let a2 = arriving_task(&cadet_core::TaskKey::new("P", 5), "winner-1", 1);
    let b2 = arriving_task(&cadet_core::TaskKey::new("P", 5), "loser-1", 2);
    let c2 = arriving_task(&cadet_core::TaskKey::new("P", 6), "winner-2", 3);
    let d2 = arriving_task(&cadet_core::TaskKey::new("P", 6), "loser-2", 4);
    {
        let mut s = mock2.0.lock().unwrap();
        s.next_keys.push_back(11);
        s.next_keys.push_back(12);
        s.scan_results
            .push_back(Ok(snapshot_of(&[a2, b2, c2, d2], None, Some("e:4"))));
        s.put_results.push_back(Ok(()));
        s.put_results
            .push_back(Err(cadet_core::BackendError::Unavailable(
                "connection failed".into(),
            )));
    }
    let app2 = App::new(
        Box::new(mock2),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    let err2 = app2.reconcile(1_000).unwrap_err();
    assert!(!err2.is_unavailable(), "{err2:?}");
    let msg2 = err2.to_string();
    assert!(
        msg2.contains("duplicate-key renumbering already saved P-11 during refresh"),
        "{msg2}"
    );
    assert!(msg2.contains("cadet ls"), "{msg2}");
}

#[test]
fn delta_renumber_earlier_landed_write_is_reported_on_later_failure() {
    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    let a = arriving_task(&cadet_core::TaskKey::new("P", 5), "winner-1", 1);
    let b = arriving_task(&cadet_core::TaskKey::new("P", 5), "loser-1", 2);
    let c = arriving_task(&cadet_core::TaskKey::new("P", 6), "winner-2", 3);
    let d = arriving_task(&cadet_core::TaskKey::new("P", 6), "loser-2", 4);
    {
        let mut s = mock.0.lock().unwrap();
        s.next_keys.push_back(20);
        s.next_keys.push_back(21);
        s.scan_results.push_back(Ok(cadet_core::ChangeSet::Delta {
            upserts: vec![a, b, c, d],
            deletes: vec![],
            cursor: cadet_core::Cursor(b"e:4".to_vec()),
        }));
        s.put_results.push_back(Ok(()));
        s.put_results
            .push_back(Err(cadet_core::BackendError::WriteUncertain(
                "timeout; the change may have been saved — check with `cadet show P-21`".into(),
            )));
    }
    let app = App::new(
        Box::new(mock),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    let err = app.reconcile(1_000).unwrap_err();
    assert!(!err.is_unavailable(), "{err:?}");
    let msg = err.to_string();
    assert!(msg.contains("the change may have been saved"), "{msg}");
    assert!(
        msg.contains("duplicate-key renumbering already saved P-20 during refresh"),
        "{msg}"
    );
    assert!(msg.contains("cadet ls"), "{msg}");
}

#[test]
fn failed_refresh_after_complete_tasks_reports_unblocked_unavailable() {
    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    let prereq = arriving_task(&cadet_core::TaskKey::new("P", 1), "prereq", 1);
    let mut dependent = arriving_task(&cadet_core::TaskKey::new("P", 2), "dependent", 2);
    dependent.depends_on = vec![prereq.uid.as_str().to_string()];
    {
        let mut s = mock.0.lock().unwrap();
        s.get_tasks.insert(prereq.uid.clone(), prereq.clone());
        s.scan_results.push_back(Ok(snapshot_of(
            &[prereq.clone(), dependent.clone()],
            None,
            Some("e:2"),
        )));
    }

    let app = App::new(
        Box::new(mock.clone()),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();

    let report = app
        .complete_tasks(std::slice::from_ref(&prereq.key), true)
        .unwrap();
    assert_eq!(report.unblocked, None);
    let warnings = app.drain_warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("unblocked tasks unavailable")),
        "expected unavailable warning, got: {warnings:?}"
    );
}

#[test]
fn delta_delete_and_key_reuse_does_not_renumber_incoming_task() {
    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    let old = arriving_task(&cadet_core::TaskKey::new("P", 1), "old", 1);
    let replacement = arriving_task(&cadet_core::TaskKey::new("P", 1), "replacement", 2);
    {
        let mut s = mock.0.lock().unwrap();
        s.scan_results.push_back(Ok(snapshot_of(
            std::slice::from_ref(&old),
            None,
            Some("e:1"),
        )));
        s.scan_results.push_back(Ok(cadet_core::ChangeSet::Delta {
            upserts: vec![replacement.clone()],
            deletes: vec![old.uid.clone()],
            cursor: cadet_core::Cursor(b"e:2".to_vec()),
        }));
    }

    let app = App::new(
        Box::new(mock.clone()),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();
    let report = app.reconcile(2_000).unwrap();

    assert_eq!(report.renumbered, 0);
    assert_eq!(report.deleted, 1);
    assert!(mock.0.lock().unwrap().put_calls.is_empty());
    let cached = app
        .get_cached_by_key(&cadet_core::TaskKey::new("P", 1))
        .unwrap();
    assert_eq!(cached.uid, replacement.uid);
    assert_eq!(cached.renumbered_from, None);
}

#[test]
fn delta_key_swap_does_not_renumber_or_fail() {
    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    let a = arriving_task(&cadet_core::TaskKey::new("P", 1), "A", 1);
    let b = arriving_task(&cadet_core::TaskKey::new("P", 2), "B", 2);
    let mut a_swapped = a.clone();
    a_swapped.key = cadet_core::TaskKey::new("P", 2);
    let mut b_swapped = b.clone();
    b_swapped.key = cadet_core::TaskKey::new("P", 1);
    {
        let mut s = mock.0.lock().unwrap();
        s.scan_results
            .push_back(Ok(snapshot_of(&[a.clone(), b.clone()], None, Some("e:2"))));
        s.scan_results.push_back(Ok(cadet_core::ChangeSet::Delta {
            upserts: vec![a_swapped.clone(), b_swapped.clone()],
            deletes: vec![],
            cursor: cadet_core::Cursor(b"e:4".to_vec()),
        }));
    }

    let app = App::new(
        Box::new(mock.clone()),
        cadet_store_sqlite::SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();
    let report = app.reconcile(2_000).unwrap();

    assert_eq!(report.renumbered, 0);
    assert!(mock.0.lock().unwrap().put_calls.is_empty());
    assert_eq!(
        app.get_cached_by_key(&cadet_core::TaskKey::new("P", 2))
            .unwrap()
            .uid,
        a.uid
    );
    assert_eq!(
        app.get_cached_by_key(&cadet_core::TaskKey::new("P", 1))
            .unwrap()
            .uid,
        b.uid
    );
}

#[test]
fn authoritative_snapshot_holds_back_rows_on_remote_key_space_exhaustion() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("index.db");
    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    let a = arriving_task(&cadet_core::TaskKey::new("P", 1), "winner", 1);
    let b = arriving_task(&cadet_core::TaskKey::new("P", 1), "loser", 2);
    {
        let mut s = mock.0.lock().unwrap();
        s.exhaust_keys = true;
        s.scan_results
            .push_back(Ok(snapshot_of(&[a.clone(), b.clone()], None, Some("e:2"))));
    }

    let app = App::new(
        Box::new(mock.clone()),
        cadet_store_sqlite::SqliteIndex::open(&db_path).unwrap(),
        None,
        "p".into(),
    );
    let report = app.reconcile(1_000).unwrap();

    assert_eq!(report.held_from_list, 1);
    assert_eq!(report.renumbered, 0);
    assert!(mock.0.lock().unwrap().put_calls.is_empty());
    assert_eq!(
        app.get_cached_by_key(&cadet_core::TaskKey::new("P", 1))
            .unwrap()
            .uid,
        a.uid
    );
    assert_eq!(app.list(true).unwrap().len(), 1);
    let inspector = cadet_store_sqlite::SqliteIndex::open(&db_path).unwrap();
    assert_eq!(inspector.cursor("p").unwrap(), None);
    assert!(!app.drain_warnings().is_empty());
}

#[test]
fn delta_holds_back_rows_on_remote_key_space_exhaustion() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("index.db");
    let mock = MockBackend::new(REMOTE_TEST_CFG, true);
    let resident = arriving_task(&cadet_core::TaskKey::new("P", 1), "resident", 1);
    let incoming_dup = arriving_task(&cadet_core::TaskKey::new("P", 1), "incoming dup", 2);
    {
        let mut s = mock.0.lock().unwrap();
        s.scan_results.push_back(Ok(snapshot_of(
            std::slice::from_ref(&resident),
            None,
            Some("e:1"),
        )));
    }

    let app = App::new(
        Box::new(mock.clone()),
        cadet_store_sqlite::SqliteIndex::open(&db_path).unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();

    {
        let mut s = mock.0.lock().unwrap();
        s.exhaust_keys = true;
        s.scan_results.push_back(Ok(cadet_core::ChangeSet::Delta {
            upserts: vec![incoming_dup],
            deletes: vec![],
            cursor: cadet_core::Cursor(b"e:2".to_vec()),
        }));
    }
    let report = app.reconcile(2_000).unwrap();

    assert_eq!(report.held_from_list, 1);
    assert_eq!(report.renumbered, 0);
    assert!(mock.0.lock().unwrap().put_calls.is_empty());
    let inspector = cadet_store_sqlite::SqliteIndex::open(&db_path).unwrap();
    assert_eq!(
        inspector.cursor("p").unwrap(),
        Some(cadet_core::Cursor(b"e:1".to_vec()))
    );
    assert_eq!(
        app.get_cached_by_key(&cadet_core::TaskKey::new("P", 1))
            .unwrap()
            .uid,
        resident.uid
    );
    assert!(!app.drain_warnings().is_empty());

    let b1 = arriving_task(&cadet_core::TaskKey::new("P", 2), "batch winner", 3);
    let b2 = arriving_task(&cadet_core::TaskKey::new("P", 2), "batch loser", 4);
    mock.0
        .lock()
        .unwrap()
        .scan_results
        .push_back(Ok(cadet_core::ChangeSet::Delta {
            upserts: vec![b1.clone(), b2],
            deletes: vec![],
            cursor: cadet_core::Cursor(b"e:3".to_vec()),
        }));
    let report2 = app.reconcile(3_000).unwrap();

    assert_eq!(report2.held_from_list, 1);
    assert_eq!(report2.renumbered, 0);
    assert!(mock.0.lock().unwrap().put_calls.is_empty());
    assert_eq!(
        inspector.cursor("p").unwrap(),
        Some(cadet_core::Cursor(b"e:1".to_vec()))
    );
    assert_eq!(
        app.get_cached_by_key(&cadet_core::TaskKey::new("P", 2))
            .unwrap()
            .uid,
        b1.uid
    );
}

// The fixture's project with an index another connection can lock or break.
fn with_a_shared_index(f: &Fixture) -> (App, rusqlite::Connection) {
    let path = f.repo_dir.with_file_name("index.db");
    let app = App::new(
        Box::new(MarkdownBackend::new(f.vault_path.clone())),
        SqliteIndex::open(&path).unwrap(),
        Some(GitNet::new(f.repo_dir.clone(), f.vault_path.clone())),
        "p".into(),
    );
    app.reconcile(0).unwrap();
    (app, rusqlite::Connection::open(path).unwrap())
}

#[test]
fn a_locked_index_stops_a_removal_before_the_file_is_gone() {
    let f = fixture();
    let first = f.app.add("first").unwrap();
    f.app.add("second").unwrap();
    let (app, other) = with_a_shared_index(&f);
    let before = std::fs::read_to_string(f.vault_path.join("first.md")).unwrap();

    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let error = app.delete(&first.key).unwrap_err();
    other.execute_batch("ROLLBACK").unwrap();

    assert!(error.to_string().contains("locked"), "{error}");
    let after = std::fs::read_to_string(f.vault_path.join("first.md")).unwrap();
    assert_eq!(after, before);
    let report = app.reconcile(1_000).unwrap();
    assert_eq!(report.pending_deletion, 0);
    assert_eq!(app.list(true).unwrap().len(), 2);

    app.delete(&first.key).unwrap();
    app.undo().unwrap();
    let restored = std::fs::read_to_string(f.vault_path.join("first.md")).unwrap();
    assert_eq!(restored, before);
}

#[test]
fn a_locked_index_stops_an_add_before_there_is_a_file() {
    let f = fixture();
    let (app, other) = with_a_shared_index(&f);

    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let error = app.add("first").unwrap_err();
    other.execute_batch("ROLLBACK").unwrap();

    assert!(error.to_string().contains("locked"), "{error}");
    assert_eq!(markdown_file_count(&f), 0);
    assert_eq!(app.add("first").unwrap().key.number, 1);
}

#[test]
fn a_key_is_not_given_out_again_when_the_index_missed_its_task() {
    let f = fixture();
    let (app, other) = with_a_shared_index(&f);
    other
        .execute_batch(
            "CREATE TRIGGER stuck BEFORE INSERT ON tasks BEGIN SELECT RAISE(ABORT, 'stuck'); END",
        )
        .unwrap();
    let first = app.add("first").unwrap();
    assert!(app.drain_warnings()[0].contains("could not be refreshed"));
    other.execute_batch("DROP TRIGGER stuck").unwrap();

    std::fs::remove_file(f.vault_path.join("first.md")).unwrap();
    let second = app.add("second").unwrap();
    assert_eq!(second.key.number, first.key.number + 1);
}

#[test]
fn a_removal_that_fails_leaves_the_index_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    let task = f.app.add("first").unwrap();
    let (app, _) = with_a_shared_index(&f);
    let mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&f.vault_path, mode).unwrap();
    };

    mode(0o555);
    let error = app.delete(&task.key).unwrap_err();
    mode(0o755);

    assert!(error.to_string().starts_with("io: "), "{error}");
    assert_eq!(app.list(true).unwrap()[0].key, task.key);
}

#[test]
fn renumbering_changes_only_the_key_of_a_hand_written_task() {
    let f = fixture();
    plant_task_file(
        &f,
        "a.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F40",
        1,
        "First",
        "2026-01-01T00:00:00Z",
    );
    let text = "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5F41\nkey: P-1\ntitle: >-\n  Two\n  lines\n\
                state: todo\ncreated: 2026-02-01T00:00:00Z\nupdated: someday\npriority: High\n\
                tags:\n- home\n- work\n---\nbody\n";
    std::fs::write(f.vault_path.join("b.md"), text).unwrap();

    f.app.reconcile(0).unwrap();
    assert_eq!(f.app.reconcile(60_001).unwrap().renumbered, 1);
    assert_eq!(
        std::fs::read_to_string(f.vault_path.join("b.md")).unwrap(),
        text.replace("key: P-1\n", "key: P-2\n")
            .replace("- work\n", "- work\nrenumbered_from: P-1\n")
    );
}

#[test]
fn undo_steps_over_a_renumbering_and_keeps_it_in_the_history() {
    let f = fixture();
    for title in ["first", "second"] {
        f.app.add(title).unwrap();
    }
    for (n, title) in [(1, "mine"), (2, "theirs")] {
        std::fs::write(
            f.vault_path.join(format!("{title}.md")),
            format!(
                "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5F0{n}\nkey: P-9\ntitle: {title}\nstate: todo\ncreated: 2026-01-0{n}T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n"
            ),
        )
        .unwrap();
    }
    let now = jiff::Timestamp::now().as_millisecond();
    f.app.reconcile(now).unwrap();
    assert_eq!(f.app.reconcile(now + 60_001).unwrap().renumbered, 1);
    let renumbered = std::fs::read_to_string(f.vault_path.join("theirs.md")).unwrap();
    let recorded = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&f.repo_dir)
        .args(["show", "HEAD:theirs.md"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&recorded.stdout), renumbered);

    f.app.undo().unwrap();
    assert!(!f.vault_path.join("second.md").exists());
    assert_eq!(
        std::fs::read_to_string(f.vault_path.join("theirs.md")).unwrap(),
        renumbered
    );
}

#[cfg(unix)]
#[test]
fn unwritable_note_during_adoption_is_held_with_warning_and_other_tasks_proceed() {
    use std::os::unix::fs::PermissionsExt;

    let f = fixture();
    f.app.add("healthy").unwrap();
    let ro = f.vault_path.join("ro");
    std::fs::create_dir_all(&ro).unwrap();
    let ro_note = ro.join("n.md");
    std::fs::write(&ro_note, "---\ntitle: RO note\nstate: todo\n---\nx\n").unwrap();
    std::fs::write(
        f.vault_path.join("other.md"),
        "---\ntitle: Other\nstate: todo\n---\ny\n",
    )
    .unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();

    let r0 = f.app.reconcile(0).unwrap();
    assert_eq!(r0.pending_adoption, 2);

    let r1 = f.app.reconcile(60_001).unwrap();
    let warnings = f.app.drain_warnings();
    assert_eq!(r1.adopted, 1, "healthy note must still adopt");
    assert_eq!(r1.held_adoptions, 1);
    assert_eq!(r1.held_writes.len(), 1);
    assert_eq!(r1.held_writes[0].path, "ro/n.md");
    assert!(
        warnings.iter().any(|w| w.contains("ro/n.md")),
        "expected warning naming ro/n.md: {warnings:?}"
    );

    let r2 = f.app.reconcile(120_002).unwrap();
    assert_eq!(r2.held_adoptions, 1);
    assert_eq!(r2.held_writes.len(), 1);

    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    let r3 = f.app.reconcile(120_003).unwrap();
    assert_eq!(r3.adopted, 1);
    assert!(r3.held_writes.is_empty());
}

#[test]
fn duplicate_uid_note_is_held_without_mutating_disk() {
    let f = fixture();
    f.app.add("healthy").unwrap();
    let dup = f.vault_path.join("dup.md");
    let raw = "---\nuid: bad\nuid: worse\ntitle: Dup\nstate: todo\n---\nbody\n";
    std::fs::write(&dup, raw).unwrap();

    let r0 = f.app.reconcile(0).unwrap();
    assert_eq!(r0.pending_adoption, 1);

    let r1 = f.app.reconcile(60_001).unwrap();
    let warnings = f.app.drain_warnings();
    assert_eq!(r1.held_adoptions, 1);
    assert_eq!(r1.held_writes.len(), 1);
    assert_eq!(r1.held_writes[0].path, "dup.md");
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("dup.md") && w.contains("more than one `uid:` line")),
        "expected warning naming dup.md and reason: {warnings:?}"
    );
    assert_eq!(std::fs::read_to_string(&dup).unwrap(), raw);
}

#[test]
fn quoted_uid_note_is_adopted_and_stays_the_same_task() {
    let f = fixture();
    f.app.add("healthy").unwrap();
    let quoted = f.vault_path.join("quoted.md");
    let raw = "---\n\"uid\": abc\ntitle: Quoted\nstate: todo\n---\nbody\n";
    std::fs::write(&quoted, raw).unwrap();

    let r0 = f.app.reconcile(0).unwrap();
    assert_eq!(r0.pending_adoption, 1);

    let r1 = f.app.reconcile(60_001).unwrap();
    assert_eq!(r1.adopted, 1);
    assert!(r1.held_writes.is_empty());

    let listed = f.app.list(true).unwrap();
    let task = listed.iter().find(|t| t.title == "Quoted").unwrap().clone();

    let r2 = f.app.reconcile(120_002).unwrap();
    assert_eq!(r2.adopted, 0);
    assert!(r2.held_writes.is_empty());
    let listed2 = f.app.list(true).unwrap();
    let task2 = listed2.iter().find(|t| t.title == "Quoted").unwrap();
    assert_eq!(task2.uid, task.uid);
    assert_eq!(task2.key, task.key);
}

#[test]
fn mass_missing_report_and_accept_missing_behaviour() {
    let f = fixture();
    let mut created = Vec::new();
    for i in 1..=15 {
        created.push(f.app.add(&format!("Task {i}")).unwrap());
    }
    f.app.reconcile(0).unwrap();

    let mut removed_contents = Vec::new();
    for t in &created[..7] {
        let slug = format!("task-{}.md", t.title.strip_prefix("Task ").unwrap());
        let p = f.vault_path.join(&slug);
        removed_contents.push((p.clone(), std::fs::read_to_string(&p).unwrap()));
        std::fs::remove_file(&p).unwrap();
    }

    let rej = f.app.reconcile(1_000).unwrap();
    assert_eq!(
        rej.scan_rejected,
        Some(RejectReason::SuspectedIncompleteScan)
    );
    assert_eq!(rej.known_tasks, 15);
    assert_eq!(rej.missing_tasks.len(), 7);
    let warnings = format_incomplete_warnings(&rej);
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("7 of 15 task files are missing")
            && warnings[0].contains("P-1 (task-1.md)")
            && warnings[0].contains("put the files back")
            && warnings[0].contains("cadet doctor accept-missing"),
        "unexpected warning: {}",
        warnings[0]
    );

    let inspection = f.app.inspect_missing().unwrap();
    assert_eq!(inspection.missing.len(), 7);
    let accepted_set: std::collections::BTreeSet<cadet_core::TaskUid> =
        inspection.missing.iter().map(|m| m.uid.clone()).collect();

    // A file coming back between list and confirm must refuse.
    std::fs::write(&removed_contents[0].0, &removed_contents[0].1).unwrap();
    assert!(f.app.accept_missing(&accepted_set, 2_000).is_err());
    std::fs::remove_file(&removed_contents[0].0).unwrap();

    // Another file going missing between list and confirm must refuse.
    let eighth_path = f.vault_path.join("task-8.md");
    let eighth_body = std::fs::read_to_string(&eighth_path).unwrap();
    std::fs::remove_file(&eighth_path).unwrap();
    assert!(f.app.accept_missing(&accepted_set, 2_000).is_err());
    std::fs::write(&eighth_path, eighth_body).unwrap();

    let removed = f.app.accept_missing(&accepted_set, 2_000).unwrap();
    assert_eq!(removed.len(), 7);
    assert_eq!(f.app.list(true).unwrap().len(), 8);

    // High-water is never lowered: next add gets P-16.
    let next = f.app.add("Sixteenth").unwrap();
    assert_eq!(next.key, cadet_core::TaskKey::new("P", 16));

    // A second mass removal right after an accepted one hits the guard again (6 of 9 > 5 and > 10%).
    for i in 8..=13 {
        std::fs::remove_file(f.vault_path.join(format!("task-{i}.md"))).unwrap();
    }
    let second_rej = f.app.reconcile(3_000).unwrap();
    assert_eq!(
        second_rej.scan_rejected,
        Some(RejectReason::SuspectedIncompleteScan)
    );
}

#[test]
fn returning_accepted_file_is_adopted_again_as_the_same_task() {
    let f = fixture();
    let mut created = Vec::new();
    for i in 1..=10 {
        created.push(f.app.add(&format!("Task {i}")).unwrap());
    }
    f.app.reconcile(0).unwrap();

    let first_path = f.vault_path.join("task-1.md");
    let first_body = std::fs::read_to_string(&first_path).unwrap();
    for i in 1..=6 {
        std::fs::remove_file(f.vault_path.join(format!("task-{i}.md"))).unwrap();
    }
    let accepted: std::collections::BTreeSet<cadet_core::TaskUid> = f
        .app
        .inspect_missing()
        .unwrap()
        .missing
        .into_iter()
        .map(|m| m.uid)
        .collect();
    f.app.accept_missing(&accepted, 1_000).unwrap();
    assert_eq!(f.app.list(true).unwrap().len(), 4);

    std::fs::write(&first_path, first_body).unwrap();
    f.app.reconcile(2_000).unwrap();
    let listed = f.app.list(true).unwrap();
    let back = listed.iter().find(|t| t.title == "Task 1").unwrap();
    assert_eq!(back.uid.as_str(), created[0].uid.as_str());
    assert_eq!(back.key, created[0].key);
}

#[test]
fn accept_missing_refuses_on_local_db_and_empty_or_incomplete_folder() {
    let ldb = local_db_fixture();
    ldb.app.reconcile(0).unwrap();
    assert!(ldb.app.inspect_missing().is_err());

    let f = fixture();
    f.app.add("Only").unwrap();
    f.app.reconcile(0).unwrap();
    std::fs::remove_file(f.vault_path.join("only.md")).unwrap();
    let empty_err = f.app.inspect_missing().unwrap_err().to_string();
    assert!(
        empty_err.contains("none of the 1 task files is there"),
        "{empty_err}"
    );
}

#[test]
fn loose_note_only_refuses_full_wipe() {
    let f = fixture();
    for i in 1..=10 {
        f.app.add(&format!("Task {i}")).unwrap();
    }
    f.app.reconcile(0).unwrap();

    for i in 1..=10 {
        std::fs::remove_file(f.vault_path.join(format!("task-{i}.md"))).unwrap();
    }
    std::fs::write(
        f.vault_path.join("note.md"),
        "---\ntitle: Loose\nstate: todo\n---\n",
    )
    .unwrap();

    let rej = f.app.reconcile(1_000).unwrap();
    assert_eq!(
        rej.scan_rejected,
        Some(RejectReason::SuspectedIncompleteScan)
    );
    let warnings = format_incomplete_warnings(&rej);
    assert!(
        warnings[0].contains("none of the 10 task files is there")
            && warnings[0].contains("nothing was deleted")
            && !warnings[0].contains("accept-missing"),
        "{}",
        warnings[0]
    );

    let err = f.app.inspect_missing().unwrap_err().to_string();
    assert!(err.contains("none of the 10 task files is there"), "{err}");
}

#[test]
fn damaged_uid_files_are_reported_and_refused_by_accept_missing() {
    let f = fixture();
    for i in 1..=10 {
        f.app.add(&format!("Task {i}")).unwrap();
    }
    f.app.reconcile(0).unwrap();

    for i in 1..=6 {
        let p = f.vault_path.join(format!("task-{i}.md"));
        let raw = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, format!("<<<<<<< HEAD\n{raw}")).unwrap();
    }

    let rej = f.app.reconcile(1_000).unwrap();
    assert_eq!(
        rej.scan_rejected,
        Some(RejectReason::SuspectedIncompleteScan)
    );
    let warnings = format_incomplete_warnings(&rej);
    assert!(
        warnings[0].contains("still there, but without a readable uid: task-1.md")
            && warnings[0].contains("nothing was deleted")
            && !warnings[0].contains("accept-missing"),
        "{}",
        warnings[0]
    );
    let err = f.app.inspect_missing().unwrap_err().to_string();
    assert!(
        err.contains("still there, but without a readable uid: task-1.md"),
        "{err}"
    );

    // Also test a file whose uid: line was deleted.
    let f2 = fixture();
    for i in 1..=10 {
        f2.app.add(&format!("Task {i}")).unwrap();
    }
    f2.app.reconcile(0).unwrap();
    for i in 1..=6 {
        let p = f2.vault_path.join(format!("task-{i}.md"));
        let raw = std::fs::read_to_string(&p).unwrap();
        let stripped: String = raw
            .lines()
            .filter(|l| !l.starts_with("uid:"))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(&p, stripped).unwrap();
    }
    let rej2 = f2.app.reconcile(1_000).unwrap();
    let w2 = format_incomplete_warnings(&rej2);
    assert!(
        w2[0].contains("still there, but without a readable uid: task-1.md"),
        "{}",
        w2[0]
    );
    assert!(f2.app.inspect_missing().is_err());
}

#[test]
fn unscanned_added_task_is_listed_and_counted_in_accept_missing() {
    let f = fixture();
    for i in 1..=10 {
        f.app.add(&format!("Task {i}")).unwrap();
    }
    // Deliberately no reconcile() after the 10th add: task-10 is only in cached tasks, not entries.
    for i in [1, 2, 3, 4, 5, 6, 10] {
        std::fs::remove_file(f.vault_path.join(format!("task-{i}.md"))).unwrap();
    }

    let inspection = f.app.inspect_missing().unwrap();
    assert_eq!(inspection.total, 10);
    assert_eq!(inspection.missing.len(), 7);
    assert!(
        inspection
            .missing
            .iter()
            .any(|m| m.key == cadet_core::TaskKey::new("P", 10))
    );

    let accepted: std::collections::BTreeSet<cadet_core::TaskUid> =
        inspection.missing.iter().map(|m| m.uid.clone()).collect();
    let removed = f.app.accept_missing(&accepted, 1_000).unwrap();
    assert_eq!(removed.len(), 7);
    assert_eq!(f.app.list(true).unwrap().len(), 3);
}

#[cfg(unix)]
#[test]
fn unwritable_duplicate_key_file_is_held_during_renumber() {
    use std::os::unix::fs::PermissionsExt;

    let f = fixture();
    plant_task_file(
        &f,
        "a.md",
        "01ARZ3NDEKTSV4RRFFQ69G5F50",
        1,
        "First",
        "2026-01-01T00:00:00Z",
    );
    let ro = f.vault_path.join("ro");
    std::fs::create_dir_all(&ro).unwrap();
    std::fs::write(
        ro.join("b.md"),
        task_file(
            "01ARZ3NDEKTSV4RRFFQ69G5F51",
            1,
            "Second",
            "2026-02-01T00:00:00Z",
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();

    let r0 = f.app.reconcile(0).unwrap();
    assert_eq!(r0.pending_renumber, 1);

    let r1 = f.app.reconcile(60_001).unwrap();
    let warnings = f.app.drain_warnings();
    assert_eq!(r1.renumbered, 0);
    assert_eq!(r1.held_writes.len(), 1);
    assert_eq!(r1.held_writes[0].path, "ro/b.md");
    assert!(
        warnings.iter().any(|w| w.contains("ro/b.md")),
        "expected warning naming ro/b.md: {warnings:?}"
    );

    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    let r2 = f.app.reconcile(60_002).unwrap();
    assert_eq!(r2.renumbered, 1);
    assert!(r2.held_writes.is_empty());
}

#[cfg(unix)]
#[test]
fn many_unwritable_notes_emit_one_summary_warning() {
    use std::os::unix::fs::PermissionsExt;

    let f = fixture();
    f.app.add("healthy").unwrap();
    let ro = f.vault_path.join("ro");
    std::fs::create_dir_all(&ro).unwrap();
    for i in 1..=8 {
        std::fs::write(
            ro.join(format!("n{i}.md")),
            format!("---\ntitle: Note {i}\nstate: todo\n---\nx\n"),
        )
        .unwrap();
    }
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();

    f.app.reconcile(0).unwrap();
    let r1 = f.app.reconcile(60_001).unwrap();
    let warnings = f.app.drain_warnings();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(r1.held_adoptions, 8);
    assert_eq!(r1.held_writes.len(), 8);
    assert_eq!(
        warnings.len(),
        1,
        "expected one summary warning: {warnings:?}"
    );
    assert!(
        warnings[0].contains("could not write 8 file(s):")
            && warnings[0].contains("and 3 more")
            && warnings[0].contains("Permission denied"),
        "unexpected warning format: {}",
        warnings[0]
    );
}

#[test]
fn unreachable_backend_error_during_adopt_still_fails() {
    struct UnavailableAdoptBackend {
        inner: MarkdownBackend,
    }
    impl cadet_core::Backend for UnavailableAdoptBackend {
        fn capabilities(&self) -> cadet_core::SourceCapabilities {
            self.inner.capabilities()
        }
        fn load_project(&self) -> Result<cadet_core::ProjectConfig, cadet_core::BackendError> {
            self.inner.load_project()
        }
        fn save_project(
            &self,
            cfg: cadet_core::ProjectConfig,
        ) -> Result<(), cadet_core::BackendError> {
            self.inner.save_project(cfg)
        }
        fn get(
            &self,
            uid: cadet_core::TaskUid,
        ) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
            self.inner.get(uid)
        }
        fn put(
            &self,
            task: cadet_core::Task,
            expected: Option<cadet_core::Revision>,
            options: cadet_core::PutOptions,
        ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
            self.inner.put(task, expected, options)
        }
        fn delete(
            &self,
            uid: cadet_core::TaskUid,
            expected: Option<cadet_core::Revision>,
        ) -> Result<(), cadet_core::BackendError> {
            self.inner.delete(uid, expected)
        }
        fn adopt(
            &self,
            _path: String,
            _uid: cadet_core::TaskUid,
            _key: cadet_core::TaskKey,
            _now: jiff::Timestamp,
            _possible_duplicate_of: Option<cadet_core::TaskUid>,
        ) -> Result<cadet_core::Task, cadet_core::BackendError> {
            Err(cadet_core::BackendError::Unavailable(
                "remote unreachable".into(),
            ))
        }
        fn location_of(
            &self,
            uid: cadet_core::TaskUid,
        ) -> Result<Option<String>, cadet_core::BackendError> {
            self.inner.location_of(uid)
        }
        fn scan(
            &self,
            since: Option<cadet_core::Cursor>,
        ) -> Result<cadet_core::ChangeSet, cadet_core::BackendError> {
            self.inner.scan(since)
        }
    }

    let vault = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(vault.path().join("project.toml"), CFG).unwrap();
    std::fs::write(
        vault.path().join("note.md"),
        "---\ntitle: Note\nstate: todo\n---\n",
    )
    .unwrap();
    let app = App::new(
        Box::new(UnavailableAdoptBackend {
            inner: MarkdownBackend::new(vault.path().to_path_buf()),
        }),
        SqliteIndex::open_in_memory().unwrap(),
        Some(GitNet::new(
            repo.path().to_path_buf(),
            vault.path().to_path_buf(),
        )),
        "p".into(),
    );
    app.reconcile(0).unwrap();
    let err = app.reconcile(60_001).unwrap_err();
    assert!(
        matches!(
            err,
            AppError::Backend(cadet_core::BackendError::Unavailable(_))
        ),
        "expected Unavailable error, got: {err:?}"
    );
}

fn git_stdout(repo_dir: &std::path::Path, args: &[&str]) -> Vec<u8> {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo_dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

#[test]
fn adoption_preserves_exact_bytes_in_history_and_undo_skips_both_snapshots() {
    let f = fixture();
    let _first = f.app.add("First").unwrap();
    let second = f.app.add("Second").unwrap();
    f.app.reconcile(0).unwrap();

    let original = b"---\r\ntitle: Loose\r\nstate: todo\r\ncustom:  keep  \r\n---\r\nby hand\r\n";
    std::fs::write(f.vault_path.join("loose.md"), original).unwrap();

    let report = f.app.adopt_pending(0).unwrap();
    assert_eq!(report.adopted, 1);

    let log = String::from_utf8(git_stdout(&f.repo_dir, &["log", "--format=%s"])).unwrap();
    let subjects: Vec<&str> = log.lines().collect();
    assert_eq!(subjects[0], "snapshot after reconcile");
    assert_eq!(subjects[1], "snapshot before reconcile");

    let recovered = git_stdout(&f.repo_dir, &["show", "HEAD~1:loose.md"]);
    assert_eq!(recovered.as_slice(), original);

    let after = std::fs::read(f.vault_path.join("loose.md")).unwrap();
    assert_eq!(git_stdout(&f.repo_dir, &["show", "HEAD:loose.md"]), after);

    let next = f.app.next_undo(false).unwrap();
    assert_eq!(next.keys, vec![second.key.clone()]);
    let undone = f.app.undo().unwrap();
    assert_eq!(undone.id, next.id);
    assert_eq!(std::fs::read(f.vault_path.join("loose.md")).unwrap(), after);
}

#[cfg(unix)]
#[test]
fn linked_adoption_warns_that_pre_rewrite_target_bytes_were_not_recorded() {
    let f = fixture();
    let _first = f.app.add("First").unwrap();
    let second = f.app.add("Second").unwrap();
    f.app.reconcile(0).unwrap();

    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("target.md");
    std::fs::write(&target, "---\ntitle: Linked\nstate: todo\n---\nbody\n").unwrap();
    std::os::unix::fs::symlink(&target, f.vault_path.join("linked.md")).unwrap();

    let regular = b"---\ntitle: Regular\nstate: todo\n---\nregular body\n";
    std::fs::write(f.vault_path.join("regular.md"), regular).unwrap();

    let report = f.app.adopt_pending(0).unwrap();
    assert_eq!(report.adopted, 2);

    let warnings = f.app.drain_warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("before rewriting") && w.contains("linked.md")),
        "expected warning for linked pre-rewrite snapshot, got: {warnings:?}"
    );
    assert!(
        !warnings.iter().any(|w| w.contains("regular.md")),
        "regular.md was recorded and should not be warned on: {warnings:?}"
    );
    assert_eq!(
        git_stdout(&f.repo_dir, &["show", "HEAD~1:regular.md"]).as_slice(),
        regular
    );

    let next = f.app.next_undo(false).unwrap();
    assert_eq!(next.keys, vec![second.key.clone()]);
}

#[test]
fn renumbering_preserves_exact_bytes_in_history_and_undo_skips_both_snapshots() {
    let f = fixture();
    let _first = f.app.add("First").unwrap();
    let second = f.app.add("Second").unwrap();

    let winner_uid = cadet_core::TaskUid::generate();
    let loser_uid = cadet_core::TaskUid::generate();
    plant_task_file(
        &f,
        "winner.md",
        winner_uid.as_str(),
        10,
        "Winner",
        "2026-01-01T00:00:00Z",
    );
    let original_loser = format!(
        "---\r\nuid: {}\r\nkey: P-10\r\ntitle: Loser\r\nstate: todo\r\ncreated: 2026-01-02T00:00:00Z\r\nupdated: 2026-01-02T00:00:00Z\r\n---\r\nexact body\r\n",
        loser_uid.as_str()
    );
    std::fs::write(f.vault_path.join("loser.md"), original_loser.as_bytes()).unwrap();

    let first_pass = f.app.reconcile(0).unwrap();
    assert_eq!(first_pass.pending_renumber, 1);
    assert_eq!(first_pass.renumbered, 0);

    let second_pass = f.app.reconcile(60_001).unwrap();
    assert_eq!(second_pass.renumbered, 1);

    let log = String::from_utf8(git_stdout(&f.repo_dir, &["log", "--format=%s"])).unwrap();
    let subjects: Vec<&str> = log.lines().collect();
    assert_eq!(subjects[0], "snapshot after reconcile");
    assert_eq!(subjects[1], "snapshot before reconcile");

    let recovered = git_stdout(&f.repo_dir, &["show", "HEAD~1:loser.md"]);
    assert_eq!(recovered.as_slice(), original_loser.as_bytes());

    let after = std::fs::read(f.vault_path.join("loser.md")).unwrap();
    assert_eq!(git_stdout(&f.repo_dir, &["show", "HEAD:loser.md"]), after);
    assert!(String::from_utf8_lossy(&after).contains("renumbered_from: P-10"));

    let next = f.app.next_undo(false).unwrap();
    assert_eq!(next.keys, vec![second.key.clone()]);
    let undone = f.app.undo().unwrap();
    assert_eq!(undone.id, next.id);
    assert_eq!(std::fs::read(f.vault_path.join("loser.md")).unwrap(), after);
}

#[cfg(unix)]
#[test]
fn direct_edit_is_shown_while_another_known_file_is_unreadable_or_unmaterialised_and_recovers() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[derive(Clone, Copy)]
    enum Cause {
        NoPermission,
        NotUtf8,
        BrokenLink,
        #[cfg(target_os = "macos")]
        Placeholder,
    }

    let causes: &[Cause] = &[
        Cause::NoPermission,
        Cause::NotUtf8,
        Cause::BrokenLink,
        #[cfg(target_os = "macos")]
        Cause::Placeholder,
    ];

    for &cause in causes {
        let f = fixture();
        let t1 = f.app.add("First task").unwrap();
        let t2 = f.app.add("Second task").unwrap();
        f.app.reconcile(0).unwrap();

        let first_path = f.vault_path.join("first-task.md");
        let second_path = f.vault_path.join("second-task.md");
        let second_original = std::fs::read(&second_path).unwrap();
        #[cfg(target_os = "macos")]
        let sidecar = f.vault_path.join(".second-task.md.icloud");

        match cause {
            Cause::NoPermission => {
                std::fs::set_permissions(&second_path, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
            Cause::NotUtf8 => {
                let mut bad = second_original.clone();
                bad.extend_from_slice(b"\xff\xfe\xfd\n");
                std::fs::write(&second_path, bad).unwrap();
            }
            Cause::BrokenLink => {
                std::fs::remove_file(&second_path).unwrap();
                symlink(f.vault_path.join("missing.md"), &second_path).unwrap();
            }
            #[cfg(target_os = "macos")]
            Cause::Placeholder => {
                std::fs::write(&sidecar, "").unwrap();
            }
        }

        let edited_first = std::fs::read_to_string(&first_path)
            .unwrap()
            .replace("First task", "First task edited directly");
        std::fs::write(&first_path, edited_first).unwrap();

        let r1 = f.app.reconcile(120_000).unwrap();
        assert_eq!(r1.scan_rejected, None);
        assert!(r1.incomplete_scan);
        assert_eq!(r1.deleted, 0);
        assert_eq!(r1.pending_deletion, 0);
        let warnings = format_incomplete_warnings(&r1);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("second-task.md"), "{warnings:?}");

        let listed = f.app.list(true).unwrap();
        assert_eq!(listed.len(), 2);
        let first_row = listed.iter().find(|t| t.uid == t1.uid.as_str()).unwrap();
        let second_row = listed.iter().find(|t| t.uid == t2.uid.as_str()).unwrap();
        assert_eq!(first_row.title, "First task edited directly");
        assert_eq!(second_row.title, "Second task");

        let r2 = f.app.reconcile(240_000).unwrap();
        assert_eq!(r2.scan_rejected, None);
        assert!(r2.incomplete_scan);
        assert_eq!(r2.deleted, 0);
        assert_eq!(r2.pending_deletion, 0);
        assert_eq!(f.app.list(true).unwrap().len(), 2);

        let second_updated = String::from_utf8(second_original.clone())
            .unwrap()
            .replace("Second task", "Second task recovered");
        match cause {
            Cause::NoPermission => {
                std::fs::set_permissions(&second_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                std::fs::write(&second_path, second_updated).unwrap();
            }
            Cause::NotUtf8 => {
                std::fs::write(&second_path, second_updated).unwrap();
            }
            Cause::BrokenLink => {
                std::fs::remove_file(&second_path).unwrap();
                std::fs::write(&second_path, second_updated).unwrap();
            }
            #[cfg(target_os = "macos")]
            Cause::Placeholder => {
                std::fs::remove_file(&sidecar).unwrap();
                std::fs::write(&second_path, second_updated).unwrap();
            }
        }

        let r3 = f.app.reconcile(240_001).unwrap();
        assert_eq!(r3.scan_rejected, None);
        assert!(!r3.incomplete_scan);
        assert!(r3.unreadable_paths.is_empty());
        assert!(r3.unmaterialised_paths.is_empty());
        let recovered = f.app.list(true).unwrap();
        let second_after = recovered.iter().find(|t| t.uid == t2.uid.as_str()).unwrap();
        assert_eq!(second_after.title, "Second task recovered");
    }
}

#[cfg(unix)]
#[test]
fn unreadable_known_task_keeps_cached_row_across_key_collision_until_readable() {
    use std::os::unix::fs::PermissionsExt;

    let f = fixture();
    let _t1 = f.app.add("First").unwrap();
    let t2 = f.app.add("Locked").unwrap();
    f.app.reconcile(0).unwrap();

    let locked_path = f.vault_path.join("locked.md");
    std::fs::set_permissions(&locked_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    let collider_uid = cadet_core::TaskUid::generate();
    plant_task_file(
        &f,
        "collider.md",
        collider_uid.as_str(),
        2,
        "Collider",
        "2026-03-01T00:00:00Z",
    );

    for now in [1_000, 2_000] {
        let r = f.app.reconcile(now).unwrap();
        let warnings = f.app.drain_warnings();
        assert_eq!(r.scan_rejected, None);
        assert!(r.incomplete_scan);
        assert_eq!(r.held_from_list, 1);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("P-2") && w.contains("Collider")),
            "expected duplicate key warning for Collider: {warnings:?}"
        );
        let listed = f.app.list(true).unwrap();
        let locked_row = listed.iter().find(|t| t.uid == t2.uid.as_str()).unwrap();
        assert_eq!(locked_row.title, "Locked");
        assert_eq!(locked_row.key, cadet_core::TaskKey::new("P", 2));
    }

    std::fs::set_permissions(&locked_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let r3 = f.app.reconcile(3_000).unwrap();
    assert_eq!(r3.scan_rejected, None);
    assert!(!r3.incomplete_scan);
    assert_eq!(r3.held_from_list, 0);
    let listed = f.app.list(true).unwrap();
    assert_eq!(listed.len(), 3);
    assert!(listed.iter().any(|t| t.title == "Locked"));
    assert!(listed.iter().any(|t| t.title == "Collider"));
}

#[cfg(unix)]
#[test]
fn unreadable_known_file_plus_missing_file_rejects_and_keeps_unrelated_edit_out() {
    use std::os::unix::fs::PermissionsExt;

    let f = fixture();
    let t1 = f.app.add("First").unwrap();
    let _t2 = f.app.add("Locked").unwrap();
    let t3 = f.app.add("Missing").unwrap();
    f.app.reconcile(0).unwrap();

    let locked_path = f.vault_path.join("locked.md");
    std::fs::set_permissions(&locked_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::remove_file(f.vault_path.join("missing.md")).unwrap();
    let first_path = f.vault_path.join("first.md");
    let edited = std::fs::read_to_string(&first_path)
        .unwrap()
        .replace("First", "Should not apply");
    std::fs::write(&first_path, edited).unwrap();

    let r = f.app.reconcile(120_000).unwrap();
    std::fs::set_permissions(&locked_path, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert_eq!(r.scan_rejected, Some(RejectReason::Incomplete));
    assert_eq!(r.deleted, 0);
    assert_eq!(r.pending_deletion, 0);
    let listed = f.app.list(true).unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(
        listed
            .iter()
            .find(|t| t.uid == t1.uid.as_str())
            .unwrap()
            .title,
        "First"
    );
    assert!(listed.iter().any(|t| t.uid == t3.uid.as_str()));
}

#[cfg(unix)]
#[test]
fn copied_note_adoption_failure_in_read_only_dir_and_retry_preserves_identity_hint_history_and_pending()
 {
    use std::os::unix::fs::PermissionsExt;

    let f = fixture();
    let _first = f.app.add("First").unwrap();
    let orig = f.app.add("Original").unwrap();
    f.app.reconcile(0).unwrap();

    let ro = f.vault_path.join("ro");
    std::fs::create_dir_all(&ro).unwrap();
    let copy_path = ro.join("copy.md");
    let original_bytes = std::fs::read(f.vault_path.join("original.md")).unwrap();
    std::fs::write(&copy_path, &original_bytes).unwrap();

    let r0 = f.app.reconcile(0).unwrap();
    assert_eq!(r0.pending_adoption, 1);
    assert_eq!(f.app.earliest_pending_since_ms().unwrap(), Some(0));
    let _ = f.app.drain_warnings();

    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
    let r1 = f.app.reconcile(60_001).unwrap();
    let warnings = f.app.drain_warnings();
    assert_eq!(r1.copies, 0);
    assert_eq!(r1.held_adoptions, 1);
    assert_eq!(r1.held_write_adoptions, 1);
    assert_eq!(r1.held_writes.len(), 1);
    assert_eq!(r1.held_writes[0].path, "ro/copy.md");
    assert!(
        warnings.iter().any(|w| w.contains("ro/copy.md")),
        "expected held-write warning for ro/copy.md: {warnings:?}"
    );
    assert!(
        !warnings
            .iter()
            .any(|w| w.contains("carries the same identity")),
        "failed copy adoption must not emit a duplicate-identity warning: {warnings:?}"
    );
    assert_eq!(
        std::fs::read(&copy_path).unwrap(),
        original_bytes,
        "failed copy adoption must leave file bytes untouched"
    );
    assert_eq!(f.app.earliest_pending_since_ms().unwrap(), Some(0));

    let log_before = String::from_utf8(git_stdout(&f.repo_dir, &["log", "--format=%s"])).unwrap();
    let subjects_before: Vec<&str> = log_before.lines().collect();
    assert_eq!(subjects_before[0], "snapshot before reconcile");

    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    let r2 = f.app.reconcile(60_002).unwrap();
    assert_eq!(r2.copies, 1);
    assert_eq!(r2.held_adoptions, 0);
    assert!(r2.held_writes.is_empty());
    assert_eq!(f.app.earliest_pending_since_ms().unwrap(), None);

    let listed = f.app.list(true).unwrap();
    assert_eq!(listed.len(), 3);
    let copy_row = listed
        .iter()
        .find(|t| t.title == "Original" && t.uid != orig.uid.as_str())
        .expect("copy must be listed with a distinct uid");
    assert_eq!(copy_row.key, cadet_core::TaskKey::new("P", 3));
    let copy_task = f.app.get_by_key(&copy_row.key).unwrap();
    assert_eq!(copy_task.possible_duplicate_of, Some(orig.uid.clone()));

    let after_bytes = std::fs::read(&copy_path).unwrap();
    let after_text = String::from_utf8(after_bytes.clone()).unwrap();
    assert!(after_text.contains(&format!("uid: {}", copy_task.uid.as_str())));
    assert!(after_text.contains("key: P-3"));
    assert!(after_text.contains(&format!("possible_duplicate_of: {}", orig.uid.as_str())));

    let log_after = String::from_utf8(git_stdout(&f.repo_dir, &["log", "--format=%s"])).unwrap();
    let subjects_after: Vec<&str> = log_after.lines().collect();
    assert_eq!(subjects_after[0], "snapshot after reconcile");
    assert_eq!(subjects_after[1], "snapshot before reconcile");
    assert_eq!(
        git_stdout(&f.repo_dir, &["show", "HEAD~1:ro/copy.md"]),
        original_bytes
    );
    assert_eq!(
        git_stdout(&f.repo_dir, &["show", "HEAD:ro/copy.md"]),
        after_bytes
    );

    let next = f.app.next_undo(false).unwrap();
    assert_eq!(next.keys, vec![orig.key.clone()]);
}

#[test]
fn copied_note_adoption_fault_injection_and_retry_preserves_identity_hint_and_pending() {
    struct FailAdoptOnce {
        inner: MarkdownBackend,
        fail_next: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl cadet_core::Backend for FailAdoptOnce {
        fn capabilities(&self) -> cadet_core::SourceCapabilities {
            self.inner.capabilities()
        }
        fn load_project(&self) -> Result<cadet_core::ProjectConfig, cadet_core::BackendError> {
            self.inner.load_project()
        }
        fn save_project(
            &self,
            cfg: cadet_core::ProjectConfig,
        ) -> Result<(), cadet_core::BackendError> {
            self.inner.save_project(cfg)
        }
        fn get(
            &self,
            uid: cadet_core::TaskUid,
        ) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
            self.inner.get(uid)
        }
        fn put(
            &self,
            task: cadet_core::Task,
            expected: Option<cadet_core::Revision>,
            options: cadet_core::PutOptions,
        ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
            self.inner.put(task, expected, options)
        }
        fn delete(
            &self,
            uid: cadet_core::TaskUid,
            expected: Option<cadet_core::Revision>,
        ) -> Result<(), cadet_core::BackendError> {
            self.inner.delete(uid, expected)
        }
        fn adopt(
            &self,
            path: String,
            uid: cadet_core::TaskUid,
            key: cadet_core::TaskKey,
            now: jiff::Timestamp,
            possible_duplicate_of: Option<cadet_core::TaskUid>,
        ) -> Result<cadet_core::Task, cadet_core::BackendError> {
            if self
                .fail_next
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(cadet_core::BackendError::RevisionMismatch);
            }
            self.inner.adopt(path, uid, key, now, possible_duplicate_of)
        }
        fn location_of(
            &self,
            uid: cadet_core::TaskUid,
        ) -> Result<Option<String>, cadet_core::BackendError> {
            self.inner.location_of(uid)
        }
        fn scan(
            &self,
            since: Option<cadet_core::Cursor>,
        ) -> Result<cadet_core::ChangeSet, cadet_core::BackendError> {
            self.inner.scan(since)
        }
    }

    let vault = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(vault.path().join("project.toml"), CFG).unwrap();
    let fail_next = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let app = App::new(
        Box::new(FailAdoptOnce {
            inner: MarkdownBackend::new(vault.path().to_path_buf()),
            fail_next: std::sync::Arc::clone(&fail_next),
        }),
        SqliteIndex::open_in_memory().unwrap(),
        Some(GitNet::new(
            repo.path().to_path_buf(),
            vault.path().to_path_buf(),
        )),
        "p".into(),
    );

    let orig = app.add("Original").unwrap();
    app.reconcile(0).unwrap();
    let copy_path = vault.path().join("original-copy.md");
    let original_bytes = std::fs::read(vault.path().join("original.md")).unwrap();
    std::fs::write(&copy_path, &original_bytes).unwrap();

    assert_eq!(app.reconcile(0).unwrap().pending_adoption, 1);
    let r1 = app.reconcile(60_001).unwrap();
    assert_eq!(r1.copies, 0);
    assert_eq!(r1.held_adoptions, 1);
    assert_eq!(r1.held_write_adoptions, 1);
    assert_eq!(std::fs::read(&copy_path).unwrap(), original_bytes);
    assert_eq!(app.earliest_pending_since_ms().unwrap(), Some(0));

    let r2 = app.reconcile(60_002).unwrap();
    assert_eq!(r2.copies, 1);
    assert_eq!(r2.held_adoptions, 0);
    assert_eq!(app.earliest_pending_since_ms().unwrap(), None);

    let listed = app.list(true).unwrap();
    assert_eq!(listed.len(), 2);
    let copy_row = listed
        .iter()
        .find(|t| t.uid != orig.uid.as_str())
        .expect("copy must be listed");
    assert_eq!(copy_row.key, cadet_core::TaskKey::new("P", 2));
    let copy_task = app.get_by_key(&copy_row.key).unwrap();
    assert_eq!(copy_task.possible_duplicate_of, Some(orig.uid.clone()));

    // Even if a crash happens immediately after the atomic backend adopt before index cleanup,
    // the file already holds the hint and the next pass registers it and clears pending state.
    let second_copy = vault.path().join("crash-copy.md");
    std::fs::write(&second_copy, &original_bytes).unwrap();
    assert_eq!(app.reconcile(70_000).unwrap().pending_adoption, 1);
    assert_eq!(app.earliest_pending_since_ms().unwrap(), Some(70_000));
    let direct_backend = MarkdownBackend::new(vault.path().to_path_buf());
    let crash_uid = cadet_core::TaskUid::generate();
    cadet_core::Backend::adopt(
        &direct_backend,
        "crash-copy.md".into(),
        crash_uid.clone(),
        cadet_core::TaskKey::new("P", 3),
        "2026-01-01T00:02:00Z".parse().unwrap(),
        Some(orig.uid.clone()),
    )
    .unwrap();
    let r3 = app.reconcile(130_001).unwrap();
    assert_eq!(r3.adopted, 1);
    assert_eq!(app.earliest_pending_since_ms().unwrap(), None);
    let recovered = app.get_by_key(&cadet_core::TaskKey::new("P", 3)).unwrap();
    assert_eq!(recovered.uid, crash_uid);
    assert_eq!(recovered.possible_duplicate_of, Some(orig.uid));
}

#[test]
fn deleted_highest_key_and_empty_project_preserve_high_water_across_index_rebuild() {
    let f = fixture();
    let idx_dir = tempfile::tempdir().unwrap();
    let index_path = idx_dir.path().join("rebuilt-index.db");
    let open = || {
        App::new(
            Box::new(MarkdownBackend::new(f.vault_path.clone())),
            SqliteIndex::open(&index_path).unwrap(),
            None,
            "p".into(),
        )
    };

    let hw_path = f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE);
    let app = open();
    app.reconcile(0).unwrap();
    assert_eq!(app.list(true).unwrap().len(), 0);
    assert!(!hw_path.exists());

    let t1 = app.add("Only").unwrap();
    assert_eq!(t1.key, cadet_core::TaskKey::new("P", 1));
    app.delete(&t1.key).unwrap();
    drop(app);

    std::fs::remove_file(&index_path).unwrap();
    let rebuilt = open();
    rebuilt.reconcile(1_000).unwrap();
    assert_eq!(rebuilt.list(true).unwrap().len(), 0);
    let t2 = rebuilt.add("Second").unwrap();
    assert_eq!(t2.key, cadet_core::TaskKey::new("P", 2));
    let t3 = rebuilt.add("Third").unwrap();
    assert_eq!(t3.key, cadet_core::TaskKey::new("P", 3));
    rebuilt.delete(&t3.key).unwrap();
    drop(rebuilt);

    std::fs::remove_file(&index_path).unwrap();
    let rebuilt2 = open();
    rebuilt2.reconcile(2_000).unwrap();
    let t4 = rebuilt2.add("Fourth").unwrap();
    assert_eq!(t4.key, cadet_core::TaskKey::new("P", 4));
}

#[test]
fn existing_high_index_mark_is_persisted_and_survives_index_rebuild() {
    let f = fixture();
    let idx_dir = tempfile::tempdir().unwrap();
    let index_path = idx_dir.path().join("legacy-index.db");
    let hw_path = f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE);
    plant_task_file(
        &f,
        "one.md",
        "01ARZ3NDEKTSV4RRFFQ69G5G01",
        1,
        "One",
        "2026-01-01T00:00:00Z",
    );
    plant_task_file(
        &f,
        "two.md",
        "01ARZ3NDEKTSV4RRFFQ69G5G02",
        2,
        "Two",
        "2026-01-02T00:00:00Z",
    );
    let one_before = std::fs::read(f.vault_path.join("one.md")).unwrap();
    let two_before = std::fs::read(f.vault_path.join("two.md")).unwrap();
    let index = SqliteIndex::open(&index_path).unwrap();
    index.bump_high_water("p", 10).unwrap();
    let app = App::new(
        Box::new(MarkdownBackend::new(f.vault_path.clone())),
        index,
        None,
        "p".into(),
    );

    app.reconcile(0).unwrap();
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 10\n"
    );
    assert_eq!(
        std::fs::read(f.vault_path.join("one.md")).unwrap(),
        one_before
    );
    assert_eq!(
        std::fs::read(f.vault_path.join("two.md")).unwrap(),
        two_before
    );
    drop(app);

    std::fs::remove_file(&index_path).unwrap();
    let rebuilt = App::new(
        Box::new(MarkdownBackend::new(f.vault_path.clone())),
        SqliteIndex::open(&index_path).unwrap(),
        None,
        "p".into(),
    );
    rebuilt.reconcile(1_000).unwrap();
    let next = rebuilt.add("After rebuild").unwrap();
    assert_eq!(next.key, cadet_core::TaskKey::new("P", 11));
}

#[test]
fn imported_high_key_is_preserved_across_deletion_and_rebuild_without_foreign_prefix_bump() {
    let f = fixture();
    let idx_dir = tempfile::tempdir().unwrap();
    let index_path = idx_dir.path().join("import-index.db");
    let hw_path = f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE);
    plant_task_file(
        &f,
        "imported.md",
        "01ARZ3NDEKTSV4RRFFQ69G5G10",
        50,
        "Imported",
        "2026-01-01T00:00:00Z",
    );
    let foreign_text = "---\nuid: 01ARZ3NDEKTSV4RRFFQ69G5G11\nkey: OTHER-999\ntitle: Foreign\n\
                        state: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n";
    std::fs::write(f.vault_path.join("foreign.md"), foreign_text).unwrap();
    let imported_before = std::fs::read(f.vault_path.join("imported.md")).unwrap();

    let open = || {
        App::new(
            Box::new(MarkdownBackend::new(f.vault_path.clone())),
            SqliteIndex::open(&index_path).unwrap(),
            None,
            "p".into(),
        )
    };
    let app = open();
    app.reconcile(0).unwrap();
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 50\n"
    );
    assert_eq!(
        std::fs::read(f.vault_path.join("imported.md")).unwrap(),
        imported_before
    );
    assert_eq!(
        std::fs::read_to_string(f.vault_path.join("foreign.md")).unwrap(),
        foreign_text
    );
    drop(app);

    std::fs::remove_file(f.vault_path.join("imported.md")).unwrap();
    std::fs::remove_file(&index_path).unwrap();
    let rebuilt = open();
    rebuilt.reconcile(1_000).unwrap();
    let next = rebuilt.add("After import delete").unwrap();
    assert_eq!(next.key, cadet_core::TaskKey::new("P", 51));
}

#[test]
fn renumbering_persists_new_key_only_when_written_and_survives_rebuild() {
    let f = fixture();
    let idx_dir = tempfile::tempdir().unwrap();
    let index_path = idx_dir.path().join("renumber-index.db");
    let hw_path = f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE);
    plant_task_file(
        &f,
        "a.md",
        "01ARZ3NDEKTSV4RRFFQ69G5G20",
        1,
        "First",
        "2026-01-01T00:00:00Z",
    );
    plant_task_file(
        &f,
        "b.md",
        "01ARZ3NDEKTSV4RRFFQ69G5G21",
        1,
        "Second",
        "2026-01-02T00:00:00Z",
    );
    let open = || {
        App::new(
            Box::new(MarkdownBackend::new(f.vault_path.clone())),
            SqliteIndex::open(&index_path).unwrap(),
            None,
            "p".into(),
        )
    };
    let app = open();
    let r0 = app.reconcile(0).unwrap();
    assert_eq!(r0.pending_renumber, 1);
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 1\n"
    );

    let r1 = app.reconcile(60_001).unwrap();
    assert_eq!(r1.renumbered, 1);
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 2\n"
    );
    app.delete(&cadet_core::TaskKey::new("P", 2)).unwrap();
    drop(app);

    std::fs::remove_file(&index_path).unwrap();
    let rebuilt = open();
    rebuilt.reconcile(60_002).unwrap();
    let next = rebuilt.add("Fresh").unwrap();
    assert_eq!(next.key, cadet_core::TaskKey::new("P", 3));
}

#[test]
fn failed_add_after_durable_reservation_never_reuses_key_on_retry_or_rebuild() {
    struct FailFirstPutBackend {
        inner: MarkdownBackend,
        fail_next_put: std::sync::atomic::AtomicBool,
    }
    impl cadet_core::Backend for FailFirstPutBackend {
        fn capabilities(&self) -> cadet_core::SourceCapabilities {
            self.inner.capabilities()
        }
        fn load_project(&self) -> Result<cadet_core::ProjectConfig, cadet_core::BackendError> {
            self.inner.load_project()
        }
        fn save_project(
            &self,
            cfg: cadet_core::ProjectConfig,
        ) -> Result<(), cadet_core::BackendError> {
            self.inner.save_project(cfg)
        }
        fn get(
            &self,
            uid: cadet_core::TaskUid,
        ) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
            self.inner.get(uid)
        }
        fn put(
            &self,
            task: cadet_core::Task,
            expected: Option<cadet_core::Revision>,
            options: cadet_core::PutOptions,
        ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
            if self
                .fail_next_put
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(cadet_core::BackendError::Io("simulated disk full".into()));
            }
            self.inner.put(task, expected, options)
        }
        fn delete(
            &self,
            uid: cadet_core::TaskUid,
            expected: Option<cadet_core::Revision>,
        ) -> Result<(), cadet_core::BackendError> {
            self.inner.delete(uid, expected)
        }
        fn adopt(
            &self,
            path: String,
            uid: cadet_core::TaskUid,
            key: cadet_core::TaskKey,
            now: jiff::Timestamp,
            possible_duplicate_of: Option<cadet_core::TaskUid>,
        ) -> Result<cadet_core::Task, cadet_core::BackendError> {
            self.inner.adopt(path, uid, key, now, possible_duplicate_of)
        }
        fn scan(
            &self,
            since: Option<cadet_core::Cursor>,
        ) -> Result<cadet_core::ChangeSet, cadet_core::BackendError> {
            self.inner.scan(since)
        }
        fn persisted_high_water(&self) -> Result<Option<u32>, cadet_core::BackendError> {
            self.inner.persisted_high_water()
        }
        fn persist_high_water(&self, min_value: u32) -> Result<(), cadet_core::BackendError> {
            self.inner.persist_high_water(min_value)
        }
        fn reserve_next_key_number(
            &self,
            floor: u32,
        ) -> Result<Option<u32>, cadet_core::BackendError> {
            self.inner.reserve_next_key_number(floor)
        }
    }

    let f = fixture();
    let idx_dir = tempfile::tempdir().unwrap();
    let index_path = idx_dir.path().join("retry-index.db");
    let app = App::new(
        Box::new(FailFirstPutBackend {
            inner: MarkdownBackend::new(f.vault_path.clone()),
            fail_next_put: std::sync::atomic::AtomicBool::new(true),
        }),
        SqliteIndex::open(&index_path).unwrap(),
        None,
        "p".into(),
    );

    let err = app.add("Will fail").unwrap_err();
    assert!(err.to_string().contains("simulated disk full"), "{err}");
    assert_eq!(markdown_file_count(&f), 0);
    assert_eq!(
        std::fs::read_to_string(f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE))
            .unwrap(),
        "high_water = 1\n"
    );
    drop(app);

    std::fs::remove_file(&index_path).unwrap();
    let rebuilt = App::new(
        Box::new(MarkdownBackend::new(f.vault_path.clone())),
        SqliteIndex::open(&index_path).unwrap(),
        None,
        "p".into(),
    );
    rebuilt.reconcile(0).unwrap();
    let retry = rebuilt.add("Retry").unwrap();
    assert_eq!(retry.key, cadet_core::TaskKey::new("P", 2));
}

#[test]
fn undo_and_backup_restore_preserve_monotonic_high_water() {
    let f = fixture();
    let idx_dir = tempfile::tempdir().unwrap();
    let index_path = idx_dir.path().join("restore-index.db");
    let hw_path = f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE);
    let open = || {
        App::new(
            Box::new(MarkdownBackend::new(f.vault_path.clone())),
            SqliteIndex::open(&index_path).unwrap(),
            Some(GitNet::new(f.repo_dir.clone(), f.vault_path.clone())),
            "p".into(),
        )
    };

    let app = open();
    let t1 = app.add("First").unwrap();
    let t2 = app.add("Second").unwrap();
    assert_eq!(t1.key, cadet_core::TaskKey::new("P", 1));
    assert_eq!(t2.key, cadet_core::TaskKey::new("P", 2));
    app.undo().unwrap();
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 2\n"
    );
    drop(app);

    std::fs::remove_file(&index_path).unwrap();
    let rebuilt = open();
    rebuilt.reconcile(1_000).unwrap();
    let t3 = rebuilt.add("Third").unwrap();
    assert_eq!(t3.key, cadet_core::TaskKey::new("P", 3));

    std::fs::write(&hw_path, "high_water = 1\n").unwrap();
    rebuilt.reconcile(2_000).unwrap();
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 3\n"
    );
    drop(rebuilt);

    std::fs::write(&hw_path, "high_water = 12\n").unwrap();
    std::fs::remove_file(&index_path).unwrap();
    let from_backup = open();
    from_backup.reconcile(3_000).unwrap();
    let next = from_backup.add("After backup restore").unwrap();
    assert_eq!(next.key, cadet_core::TaskKey::new("P", 13));
}

#[cfg(unix)]
#[test]
fn returning_unreadable_or_placeholder_path_restarts_pending_deletion_grace() {
    use std::os::unix::fs::PermissionsExt;

    #[derive(Clone, Copy)]
    enum ReturnKind {
        Unreadable,
        #[cfg(target_os = "macos")]
        Placeholder,
    }

    let kinds: &[ReturnKind] = &[
        ReturnKind::Unreadable,
        #[cfg(target_os = "macos")]
        ReturnKind::Placeholder,
    ];

    for &kind in kinds {
        let f = fixture();
        let _keep = f.app.add("Keep").unwrap();
        let flaky = f.app.add("Flaky").unwrap();
        f.app.reconcile(0).unwrap();

        let flaky_path = f.vault_path.join("flaky.md");
        let flaky_bytes = std::fs::read(&flaky_path).unwrap();
        #[cfg(target_os = "macos")]
        let sidecar = f.vault_path.join(".flaky.md.icloud");

        std::fs::remove_file(&flaky_path).unwrap();
        let r1 = f.app.reconcile(1_000).unwrap();
        assert_eq!(r1.pending_deletion, 1);
        assert_eq!(r1.deleted, 0);

        std::fs::write(&flaky_path, &flaky_bytes).unwrap();
        match kind {
            ReturnKind::Unreadable => {
                std::fs::set_permissions(&flaky_path, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
            #[cfg(target_os = "macos")]
            ReturnKind::Placeholder => {
                std::fs::write(&sidecar, "").unwrap();
            }
        }
        let r2 = f.app.reconcile(30_000).unwrap();
        assert_eq!(r2.scan_rejected, None);
        assert!(r2.incomplete_scan);
        assert_eq!(r2.pending_deletion, 0);
        assert_eq!(r2.deleted, 0);
        assert!(
            f.app
                .list(true)
                .unwrap()
                .iter()
                .any(|t| t.uid == flaky.uid.as_str())
        );

        match kind {
            ReturnKind::Unreadable => {
                std::fs::set_permissions(&flaky_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                std::fs::remove_file(&flaky_path).unwrap();
            }
            #[cfg(target_os = "macos")]
            ReturnKind::Placeholder => {
                std::fs::remove_file(&sidecar).unwrap();
                std::fs::remove_file(&flaky_path).unwrap();
            }
        }

        // Past the original grace (1_000 + 60_000), the second absence must start a fresh grace.
        let r3 = f.app.reconcile(70_000).unwrap();
        assert_eq!(r3.scan_rejected, None);
        assert_eq!(r3.pending_deletion, 1);
        assert_eq!(r3.deleted, 0);
        assert!(
            f.app
                .list(true)
                .unwrap()
                .iter()
                .any(|t| t.uid == flaky.uid.as_str())
        );

        let r4 = f.app.reconcile(130_001).unwrap();
        assert_eq!(r4.deleted, 1);
        assert!(
            !f.app
                .list(true)
                .unwrap()
                .iter()
                .any(|t| t.uid == flaky.uid.as_str())
        );
    }
}

#[cfg(unix)]
#[test]
fn moved_task_with_reused_old_path_keeps_identity_under_ordinary_and_forced_adoption() {
    use std::os::unix::fs::PermissionsExt;

    for make_bravo_unreadable in [false, true] {
        for use_adopt_pending in [false, true] {
            let f = fixture();
            let alpha = f.app.add("Alpha").unwrap();
            let bravo = f.app.add("Bravo").unwrap();
            let charlie = f.app.add("Charlie").unwrap();
            f.app.reconcile(0).unwrap();

            let alpha_path = f.vault_path.join("alpha.md");
            let bravo_path = f.vault_path.join("bravo.md");
            let charlie_path = f.vault_path.join("charlie.md");
            let moved_path = f.vault_path.join("moved.md");
            let alpha_bytes = std::fs::read(&alpha_path).unwrap();

            std::fs::rename(&alpha_path, &moved_path).unwrap();
            std::fs::rename(&charlie_path, &alpha_path).unwrap();
            if make_bravo_unreadable {
                std::fs::set_permissions(&bravo_path, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            }

            let report = if use_adopt_pending {
                f.app.adopt_pending(1_000).unwrap()
            } else {
                f.app.reconcile(1_000).unwrap()
            };
            let warnings = f.app.drain_warnings();

            if make_bravo_unreadable {
                std::fs::set_permissions(&bravo_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
            }

            assert_eq!(report.scan_rejected, None);
            assert_eq!(report.incomplete_scan, make_bravo_unreadable);
            assert_eq!(report.renamed, 2);
            assert_eq!(report.copies, 0);
            assert_eq!(report.pending_adoption, 0);
            assert!(
                !warnings.iter().any(|w| w.contains("is a copy of")),
                "moved.md must not be warned as a copy: {warnings:?}"
            );
            assert_eq!(
                std::fs::read(&moved_path).unwrap(),
                alpha_bytes,
                "original Alpha file must remain unchanged on disk"
            );

            let listed = f.app.list(true).unwrap();
            assert_eq!(listed.len(), 3);
            let alpha_row = listed
                .iter()
                .find(|t| t.uid == alpha.uid.as_str())
                .expect("Alpha must stay indexed under its original UID");
            assert_eq!(alpha_row.key, alpha.key);
            assert_eq!(alpha_row.title, "Alpha");
            assert!(listed.iter().any(|t| t.uid == bravo.uid.as_str()));
            assert!(listed.iter().any(|t| t.uid == charlie.uid.as_str()));
            let alpha_live = f.app.get_by_key(&alpha.key).unwrap();
            assert_eq!(alpha_live.uid, alpha.uid);
            assert_eq!(alpha_live.possible_duplicate_of, None);
        }
    }
}

#[test]
fn copied_note_with_duplicate_possible_duplicate_of_lines_is_held_and_recovers_after_fix() {
    let other_uid = cadet_core::TaskUid::generate();

    for order in ["source-then-other", "other-then-source", "equal"] {
        let f = fixture();
        let orig = f.app.add("Original").unwrap();
        f.app.reconcile(0).unwrap();

        let (first, second) = match order {
            "source-then-other" => (orig.uid.as_str(), other_uid.as_str()),
            "other-then-source" => (other_uid.as_str(), orig.uid.as_str()),
            _ => (orig.uid.as_str(), orig.uid.as_str()),
        };
        let orig_text = std::fs::read_to_string(f.vault_path.join("original.md")).unwrap();
        let copy_path = f.vault_path.join("copy.md");
        let bad_copy = orig_text.replacen(
            "\n---\n",
            &format!("\npossible_duplicate_of: {first}\npossible_duplicate_of: {second}\n---\n"),
            1,
        );
        std::fs::write(&copy_path, &bad_copy).unwrap();

        let r0 = f.app.reconcile(0).unwrap();
        assert_eq!(r0.pending_adoption, 1, "{order}");
        assert_eq!(f.app.earliest_pending_since_ms().unwrap(), Some(0));

        let r1 = f.app.reconcile(60_001).unwrap();
        let warnings = f.app.drain_warnings();
        assert_eq!(r1.copies, 0, "{order}");
        assert_eq!(r1.held_adoptions, 1, "{order}");
        assert_eq!(r1.held_write_adoptions, 1, "{order}");
        assert_eq!(r1.held_writes.len(), 1, "{order}");
        assert_eq!(r1.held_writes[0].path, "copy.md", "{order}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("copy.md") && w.contains("possible_duplicate_of")),
            "{order}: expected duplicate possible_duplicate_of warning: {warnings:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&copy_path).unwrap(),
            bad_copy,
            "{order}: held copy must remain byte-for-byte untouched"
        );
        assert_eq!(
            f.app.earliest_pending_since_ms().unwrap(),
            Some(0),
            "{order}: pending row must stay"
        );

        std::fs::write(&copy_path, &orig_text).unwrap();
        let r2 = f.app.reconcile(70_000).unwrap();
        assert_eq!(
            r2.copies, 1,
            "{order}: preserved pending row retries immediately"
        );
        assert_eq!(r2.held_adoptions, 0, "{order}");
        assert!(r2.held_writes.is_empty(), "{order}");
        assert_eq!(f.app.earliest_pending_since_ms().unwrap(), None, "{order}");

        let listed = f.app.list(true).unwrap();
        assert_eq!(listed.len(), 2, "{order}");
        let copy_row = listed
            .iter()
            .find(|t| t.uid != orig.uid.as_str())
            .expect("repaired copy must adopt");
        assert_eq!(
            copy_row.key,
            cadet_core::TaskKey::new("P", 2),
            "{order}: failed attempt must not burn a key number"
        );
        let copy_task = f.app.get_by_key(&copy_row.key).unwrap();
        assert_eq!(
            copy_task.possible_duplicate_of,
            Some(orig.uid.clone()),
            "{order}"
        );
    }
}

#[cfg(unix)]
#[test]
fn ordinary_reads_do_not_rewrite_synced_high_water_and_succeed_on_read_only_vault() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let f = fixture();
    let hw_path = f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE);
    let t1 = f.app.add("One").unwrap();
    let t2 = f.app.add("Two").unwrap();
    let ino_before = std::fs::metadata(&hw_path).unwrap().ino();
    let t1_before = std::fs::read(f.vault_path.join("one.md")).unwrap();

    f.app.reconcile(1_000).unwrap();
    assert_eq!(f.app.list(true).unwrap().len(), 2);
    assert_eq!(f.app.get_by_key(&t1.key).unwrap().key, t1.key);
    assert_eq!(f.app.get_by_key(&t2.key).unwrap().key, t2.key);
    assert_eq!(std::fs::metadata(&hw_path).unwrap().ino(), ino_before);
    assert_eq!(
        std::fs::read(f.vault_path.join("one.md")).unwrap(),
        t1_before
    );

    std::fs::remove_file(&hw_path).unwrap();
    let idx_dir = tempfile::tempdir().unwrap();
    let ro_index = idx_dir.path().join("ro-index.db");
    let ro_app = App::new(
        Box::new(MarkdownBackend::new(f.vault_path.clone())),
        SqliteIndex::open(&ro_index).unwrap(),
        None,
        "p".into(),
    );
    std::fs::set_permissions(&f.vault_path, std::fs::Permissions::from_mode(0o555)).unwrap();
    let res = ro_app.reconcile(2_000);
    let list_len = ro_app.list(true).unwrap().len();
    let ro_warnings = ro_app.drain_warnings();
    std::fs::set_permissions(&f.vault_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    res.unwrap();
    assert_eq!(list_len, 2);
    assert!(ro_warnings.is_empty(), "{ro_warnings:?}");

    let high_index = SqliteIndex::open(&ro_index).unwrap();
    high_index.bump_high_water("p", 9).unwrap();
    let ro_high_app = App::new(
        Box::new(MarkdownBackend::new(f.vault_path.clone())),
        high_index,
        None,
        "p".into(),
    );
    std::fs::set_permissions(&f.vault_path, std::fs::Permissions::from_mode(0o555)).unwrap();
    let res_high = ro_high_app.reconcile(3_000);
    let high_warnings = ro_high_app.drain_warnings();
    let add_err = ro_high_app.add("Blocked").unwrap_err();
    let del_err = ro_high_app.delete(&t2.key).unwrap_err();
    std::fs::set_permissions(&f.vault_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    res_high.unwrap();
    assert!(
        high_warnings.iter().any(|w| w.contains("high-water.toml")),
        "{high_warnings:?}"
    );
    assert!(add_err.to_string().contains("high-water.toml"), "{add_err}");
    assert!(del_err.to_string().contains("high-water.toml"), "{del_err}");
    assert!(f.vault_path.join("two.md").exists());
}

#[test]
fn accept_missing_and_server_reserve_key_persist_high_water_across_rebuild() {
    let f = fixture();
    let idx_dir = tempfile::tempdir().unwrap();
    let index_path = idx_dir.path().join("server-index.db");
    let hw_path = f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE);
    let open = || {
        App::new(
            Box::new(MarkdownBackend::new(f.vault_path.clone())),
            SqliteIndex::open(&index_path).unwrap(),
            None,
            "p".into(),
        )
    };

    let app = open();
    assert_eq!(app.reserve_key("P").unwrap(), 1);
    assert_eq!(app.reserve_key("P").unwrap(), 2);
    drop(app);
    std::fs::remove_file(&index_path).unwrap();

    let rebuilt = open();
    rebuilt.reconcile(0).unwrap();
    assert_eq!(rebuilt.reserve_key("P").unwrap(), 3);
    let mut created = Vec::new();
    for i in 0..8 {
        created.push(rebuilt.add(&format!("Task {i}")).unwrap());
    }
    assert_eq!(created[0].key, cadet_core::TaskKey::new("P", 4));
    assert_eq!(created[7].key, cadet_core::TaskKey::new("P", 11));
    for task in &created[2..] {
        let slug = format!("task-{}.md", task.key.number - 4);
        std::fs::remove_file(f.vault_path.join(slug)).unwrap();
    }
    std::fs::remove_file(&hw_path).unwrap();
    let accepted: std::collections::BTreeSet<_> =
        created[2..].iter().map(|t| t.uid.clone()).collect();
    let removed = rebuilt.accept_missing(&accepted, 1_000).unwrap();
    assert_eq!(removed.len(), 6);
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 11\n"
    );
    drop(rebuilt);

    std::fs::remove_file(&index_path).unwrap();
    let after = open();
    after.reconcile(2_000).unwrap();
    let fresh = after.add("Fresh after accept-missing").unwrap();
    assert_eq!(fresh.key, cadet_core::TaskKey::new("P", 12));
}

#[test]
fn concurrent_app_adds_across_separate_indexes_get_distinct_monotonic_keys() {
    let f = fixture();
    let vault = f.vault_path.clone();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|worker| {
            let idx_dir = tempfile::tempdir().unwrap();
            let index = SqliteIndex::open(&idx_dir.path().join("index.db")).unwrap();
            (worker, idx_dir, index)
        })
        .collect();
    let mut handles = Vec::new();
    for (worker, _idx_dir, index) in workers {
        let vault = vault.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let _keep_dir = _idx_dir;
            barrier.wait();
            let app = App::new(
                Box::new(MarkdownBackend::new(vault)),
                index,
                None,
                "p".into(),
            );
            let mut nums = Vec::new();
            for i in 0..5 {
                let task = app.add(&format!("Worker {worker} task {i}")).unwrap();
                nums.push(task.key.number);
            }
            nums
        }));
    }
    let mut nums: Vec<u32> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    nums.sort_unstable();
    let expected: Vec<u32> = (1..=20).collect();
    assert_eq!(nums, expected);

    let idx_dir = tempfile::tempdir().unwrap();
    let fresh_idx = idx_dir.path().join("fresh-concurrent.db");
    let rebuilt = App::new(
        Box::new(MarkdownBackend::new(f.vault_path.clone())),
        SqliteIndex::open(&fresh_idx).unwrap(),
        None,
        "p".into(),
    );
    rebuilt.reconcile(0).unwrap();
    let next = rebuilt.add("After concurrent").unwrap();
    assert_eq!(next.key, cadet_core::TaskKey::new("P", 21));
}

#[test]
fn concurrent_adopt_and_add_across_separate_indexes_get_distinct_keys() {
    let f = fixture();
    for i in 0..4 {
        std::fs::write(
            f.vault_path.join(format!("note-{i}.md")),
            format!("---\ntitle: Note {i}\nstate: todo\n---\n"),
        )
        .unwrap();
    }
    let vault = f.vault_path.clone();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let adopt_vault = vault.clone();
    let adopt_barrier = std::sync::Arc::clone(&barrier);
    let adopt_idx_dir = tempfile::tempdir().unwrap();
    let add_idx_dir = tempfile::tempdir().unwrap();
    let adopt_index = SqliteIndex::open(&adopt_idx_dir.path().join("index.db")).unwrap();
    let add_index = SqliteIndex::open(&add_idx_dir.path().join("index.db")).unwrap();

    let adopt_handle = std::thread::spawn(move || {
        let _keep_dir = adopt_idx_dir;
        adopt_barrier.wait();
        let app = App::new(
            Box::new(MarkdownBackend::new(adopt_vault)),
            adopt_index,
            None,
            "p".into(),
        );
        let report = app.adopt_pending(1_000).unwrap();
        assert_eq!(report.adopted, 4);
    });

    let add_handle = std::thread::spawn(move || {
        let _keep_dir = add_idx_dir;
        barrier.wait();
        let app = App::new(
            Box::new(MarkdownBackend::new(vault)),
            add_index,
            None,
            "p".into(),
        );
        for i in 0..4 {
            app.add(&format!("Added {i}")).unwrap();
        }
    });

    adopt_handle.join().unwrap();
    add_handle.join().unwrap();

    let check_idx = tempfile::tempdir().unwrap();
    let checker = App::new(
        Box::new(MarkdownBackend::new(f.vault_path.clone())),
        SqliteIndex::open(&check_idx.path().join("index.db")).unwrap(),
        None,
        "p".into(),
    );
    let report = checker.reconcile(2_000).unwrap();
    assert_eq!(report.pending_renumber, 0);
    assert_eq!(report.renumbered, 0);
    let mut nums: Vec<u32> = checker
        .list(true)
        .unwrap()
        .into_iter()
        .map(|t| t.key.number)
        .collect();
    nums.sort_unstable();
    assert_eq!(nums, (1..=8).collect::<Vec<u32>>());
    assert_eq!(
        std::fs::read_to_string(f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE))
            .unwrap(),
        "high_water = 8\n"
    );
}

#[cfg(unix)]
#[test]
fn two_homes_adopting_shared_note_preserve_winning_identity_and_intervening_edit() {
    let f = fixture();
    let note = f.vault_path.join("shared.md");
    std::fs::write(&note, "---\ntitle: Shared\nstate: todo\n---\ninitial\n").unwrap();

    let held = std::fs::File::open(&f.vault_path).unwrap();
    held.lock().unwrap();

    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let idx_dir = tempfile::tempdir().unwrap();
    let idx_path = idx_dir.path().join("index.db");
    let home_b_index = SqliteIndex::open(&idx_path).unwrap();
    let vault = f.vault_path.clone();
    let handle = std::thread::spawn(move || {
        let backend = MarkdownBackend::new(vault).with_high_water_lock_wait_hook(move || {
            let _ = waiting_tx.send(());
        });
        let app = App::new(Box::new(backend), home_b_index, None, "p".into());
        app.adopt_pending(1_000).unwrap();
        let listed = app.list(true).unwrap();
        let cached = app.get_cached_by_key(&listed[0].key).unwrap();
        (listed, cached)
    });

    waiting_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let winning_uid = cadet_core::TaskUid::generate();
    let winning_text = format!(
        "---\nuid: {}\nkey: P-1\ntitle: Shared edited while waiting\nstate: doing\ncreated: 2026-08-01T00:00:00Z\nupdated: 2026-08-01T00:00:00Z\n---\nedited body\n",
        winning_uid.as_str()
    );
    std::fs::write(&note, &winning_text).unwrap();
    std::fs::write(
        f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE),
        "high_water = 1\n",
    )
    .unwrap();
    drop(held);

    let (listed, cached) = handle.join().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].uid, winning_uid.as_str());
    assert_eq!(listed[0].key, cadet_core::TaskKey::new("P", 1));
    assert_eq!(listed[0].title, "Shared edited while waiting");
    assert_eq!(listed[0].state, "doing");
    assert_eq!(cached.uid, winning_uid);
    assert_eq!(cached.key, cadet_core::TaskKey::new("P", 1));
    assert_eq!(cached.title, "Shared edited while waiting");
    assert_eq!(cached.state, "doing");
    assert_eq!(cached.body.trim(), "edited body");
    assert_eq!(std::fs::read_to_string(&note).unwrap(), winning_text);
    assert_eq!(
        std::fs::read_to_string(f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE))
            .unwrap(),
        "high_water = 1\n"
    );

    let inspector = SqliteIndex::open(&idx_path).unwrap();
    assert_eq!(inspector.high_water("p").unwrap(), 1);
    let view = inspector.view("p").unwrap();
    assert_eq!(view.entries.len(), 1);
    assert_eq!(view.entries[0].uid, winning_uid);
}

#[cfg(unix)]
#[test]
fn app_adopt_preserves_intervening_edit_while_waiting_on_markdown_dir_lock() {
    let f = fixture();
    let note = f.vault_path.join("edited.md");
    std::fs::write(&note, "---\ntitle: Original\nstate: todo\n---\nold body\n").unwrap();

    let held = std::fs::File::open(&f.vault_path).unwrap();
    held.lock().unwrap();

    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let idx_dir = tempfile::tempdir().unwrap();
    let idx_path = idx_dir.path().join("index.db");
    let index = SqliteIndex::open(&idx_path).unwrap();
    let vault = f.vault_path.clone();
    let handle = std::thread::spawn(move || {
        let backend = MarkdownBackend::new(vault).with_high_water_lock_wait_hook(move || {
            let _ = waiting_tx.send(());
        });
        let app = App::new(Box::new(backend), index, None, "p".into());
        app.adopt_pending(1_000).unwrap();
        let listed = app.list(true).unwrap();
        let cached = app.get_cached_by_key(&listed[0].key).unwrap();
        (listed, cached)
    });

    waiting_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    std::fs::write(
        &note,
        "---\ntitle: Edited while waiting\nstate: doing\n---\nnew body\n",
    )
    .unwrap();
    drop(held);

    let (listed, cached) = handle.join().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key, cadet_core::TaskKey::new("P", 1));
    assert_eq!(listed[0].title, "Edited while waiting");
    assert_eq!(listed[0].state, "doing");
    assert_eq!(cached.key, cadet_core::TaskKey::new("P", 1));
    assert_eq!(cached.title, "Edited while waiting");
    assert_eq!(cached.state, "doing");
    assert_eq!(cached.body.trim(), "new body");
    let on_disk = std::fs::read_to_string(&note).unwrap();
    assert!(on_disk.contains("Edited while waiting"), "{on_disk}");
    assert!(on_disk.contains("state: doing"), "{on_disk}");
    assert!(on_disk.contains("new body"), "{on_disk}");
    assert!(on_disk.contains("key: P-1"), "{on_disk}");
    assert_eq!(
        std::fs::read_to_string(f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE))
            .unwrap(),
        "high_water = 1\n"
    );
}

#[cfg(unix)]
#[test]
fn app_adopt_holds_on_prefix_change_while_waiting_and_retries_with_new_prefix() {
    let f = fixture();
    let note = f.vault_path.join("migrated.md");
    let raw = "---\ntitle: Migrated prefix\nstate: todo\n---\nbody\n";
    std::fs::write(&note, raw).unwrap();

    let held = std::fs::File::open(&f.vault_path).unwrap();
    held.lock().unwrap();

    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let idx_dir = tempfile::tempdir().unwrap();
    let idx_path = idx_dir.path().join("index.db");
    let index = SqliteIndex::open(&idx_path).unwrap();
    let vault = f.vault_path.clone();
    let handle = std::thread::spawn(move || {
        let backend = MarkdownBackend::new(vault).with_high_water_lock_wait_hook(move || {
            let _ = waiting_tx.send(());
        });
        let app = App::new(Box::new(backend), index, None, "p".into());
        app.adopt_pending(1_000).unwrap()
    });

    waiting_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    std::fs::write(
        f.vault_path.join("project.toml"),
        CFG.replace("prefix = \"P\"", "prefix = \"Q\""),
    )
    .unwrap();
    drop(held);

    let first_report = handle.join().unwrap();
    assert_eq!(first_report.adopted, 0);
    assert_eq!(first_report.held_adoptions, 1);
    assert_eq!(first_report.held_write_adoptions, 1);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), raw);
    assert!(
        !f.vault_path
            .join(cadet_backend_markdown::HIGH_WATER_FILE)
            .exists()
    );
    assert_eq!(
        SqliteIndex::open(&idx_path)
            .unwrap()
            .high_water("p")
            .unwrap(),
        0
    );

    let retry_app = App::new(
        Box::new(MarkdownBackend::new(f.vault_path.clone())),
        SqliteIndex::open(&idx_path).unwrap(),
        None,
        "p".into(),
    );
    let retry_report = retry_app.adopt_pending(2_000).unwrap();
    assert_eq!(retry_report.adopted, 1);
    assert_eq!(retry_report.held_adoptions, 0);
    let listed = retry_app.list(true).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key, cadet_core::TaskKey::new("Q", 1));
    assert!(std::fs::read_to_string(&note).unwrap().contains("key: Q-1"));
    assert_eq!(
        std::fs::read_to_string(f.vault_path.join(cadet_backend_markdown::HIGH_WATER_FILE))
            .unwrap(),
        "high_water = 1\n"
    );
}

#[cfg(unix)]
#[test]
fn app_add_fails_with_project_busy_when_markdown_dir_lock_is_held() {
    let f = fixture();
    let held = std::fs::File::open(&f.vault_path).unwrap();
    held.lock().unwrap();

    let backend = MarkdownBackend::new(f.vault_path.clone())
        .with_high_water_lock_timeout(std::time::Duration::from_millis(80));
    let app = App::new(
        Box::new(backend),
        SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );

    let start = std::time::Instant::now();
    let err = app.add("Blocked").unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        matches!(
            err,
            AppError::Backend(cadet_core::BackendError::ProjectBusy)
        ),
        "{err:?}"
    );
    assert_eq!(err.to_string(), "the project is busy — try again");
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "expected bounded lock failure, waited {elapsed:?}"
    );
    assert!(!f.vault_path.join("blocked.md").exists());
    assert!(
        !f.vault_path
            .join(cadet_backend_markdown::HIGH_WATER_FILE)
            .exists()
    );

    drop(held);
    let created = app.add("Unblocked").unwrap();
    assert_eq!(created.key, cadet_core::TaskKey::new("P", 1));
}

#[test]
fn partial_refresh_preserves_cached_tasks_and_checkpoint_and_gates_readonly_writes() {
    use cadet_core::{
        Backend, BackendError, ChangeSet, Cursor, Observed, Priority, ProjectConfig, PutOptions,
        Revision, Snapshot, SourceCapabilities, Task, TaskKey, TaskUid, revision,
    };
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct ScriptedReadOnlyBackend {
        cfg: ProjectConfig,
        next_scan: Arc<Mutex<ChangeSet>>,
        seen_cursors: Arc<Mutex<Vec<Option<Cursor>>>>,
        write_calls: Arc<AtomicUsize>,
    }

    impl Backend for ScriptedReadOnlyBackend {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::read_only()
        }
        fn load_project(&self) -> Result<ProjectConfig, BackendError> {
            Ok(self.cfg.clone())
        }
        fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Unsupported {
                capability: "save project".into(),
            })
        }
        fn get(&self, _uid: TaskUid) -> Result<Option<Task>, BackendError> {
            Ok(None)
        }
        fn put(
            &self,
            _task: Task,
            _expected: Option<Revision>,
            _options: PutOptions,
        ) -> Result<Revision, BackendError> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Unsupported {
                capability: "write".into(),
            })
        }
        fn delete(&self, _uid: TaskUid, _expected: Option<Revision>) -> Result<(), BackendError> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Unsupported {
                capability: "delete".into(),
            })
        }
        fn adopt(
            &self,
            _path: String,
            _uid: TaskUid,
            _key: TaskKey,
            _now: jiff::Timestamp,
            _possible_duplicate_of: Option<TaskUid>,
        ) -> Result<Task, BackendError> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Unsupported {
                capability: "adopt".into(),
            })
        }
        fn adopt_reserving_key(
            &self,
            _path: String,
            _uid: TaskUid,
            _prefix: String,
            _floor: u32,
            _now: jiff::Timestamp,
            _possible_duplicate_of: Option<TaskUid>,
        ) -> Result<Option<Task>, BackendError> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Unsupported {
                capability: "adopt".into(),
            })
        }
        fn persist_high_water(&self, _min_value: u32) -> Result<(), BackendError> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Unsupported {
                capability: "persist high water".into(),
            })
        }
        fn reserve_next_key_number(&self, _floor: u32) -> Result<Option<u32>, BackendError> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Unsupported {
                capability: "reserve key number".into(),
            })
        }
        fn scan(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
            self.seen_cursors.lock().unwrap().push(since);
            Ok(self.next_scan.lock().unwrap().clone())
        }
        fn has_authoritative_snapshots(&self) -> bool {
            true
        }
        fn snapshots_are_complete_truth(&self) -> bool {
            true
        }
        fn is_remote(&self) -> bool {
            true
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cfg = ProjectConfig::parse(
        "[project]\nid = \"ro\"\nname = \"Read Only\"\nprefix = \"RO\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let make_task = |num: u32, title: &str| Task {
        uid: TaskUid::derived(&["ro", &num.to_string()]),
        key: TaskKey::new("RO", num),
        title: title.into(),
        state: "todo".into(),
        created: jiff::Timestamp::UNIX_EPOCH,
        updated: jiff::Timestamp::UNIX_EPOCH,
        due: None,
        priority: Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: BTreeMap::new(),
        body: String::new(),
    };
    let t1 = make_task(1, "First");
    let t2 = make_task(2, "Second");
    let initial = ChangeSet::Snapshot {
        snapshot: Snapshot {
            observed: vec![&t1, &t2]
                .into_iter()
                .map(|t| Observed {
                    path: t.uid.as_str().into(),
                    uid: Some(t.uid.clone()),
                    revision: revision(t),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                })
                .collect(),
            complete: true,
            unreadable: Vec::new(),
            non_tasks: Vec::new(),
            unmaterialised: Vec::new(),
            unreadable_keys: Vec::new(),
            unidentified_parents: Vec::new(),
            hidden_sub_task_uids: Default::default(),
            sub_tasks_incomplete: false,
            sub_task_projects: Vec::new(),
            path_filter: None,
        },
        tasks: [
            (t1.uid.as_str().to_string(), t1.clone()),
            (t2.uid.as_str().to_string(), t2.clone()),
        ]
        .into_iter()
        .collect(),
        cursor: Some(Cursor(b"cp-1".to_vec())),
    };

    let next_scan = Arc::new(Mutex::new(initial));
    let seen_cursors = Arc::new(Mutex::new(Vec::new()));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
    let app = App::new(
        Box::new(ScriptedReadOnlyBackend {
            cfg: cfg.clone(),
            next_scan: Arc::clone(&next_scan),
            seen_cursors: Arc::clone(&seen_cursors),
            write_calls: Arc::clone(&write_calls),
        }),
        index,
        None,
        "ro".into(),
    );

    let first_report = app.reconcile(1_000).unwrap();
    assert!(!first_report.incomplete_scan);
    assert_eq!(first_report.partial_reason, None);
    assert!(app.cache_refreshed());
    assert_eq!(app.cached_list().unwrap().synced_ms, Some(1_000));

    // Empty partial after a warm complete scan must not take the empty-delta shortcut.
    *next_scan.lock().unwrap() = ChangeSet::Partial {
        upserts: Vec::new(),
        deletes: Vec::new(),
        reason: Some("page 1 truncated".into()),
    };
    let empty_partial_report = app.reconcile(1_500).unwrap();
    assert!(empty_partial_report.incomplete_scan);
    assert_eq!(
        empty_partial_report.partial_reason.as_deref(),
        Some("page 1 truncated")
    );
    assert!(!app.cache_refreshed());
    let cached_after_empty = app.cached_list().unwrap();
    assert_eq!(cached_after_empty.synced_ms, Some(1_000));
    let titles_after_empty: Vec<_> = cached_after_empty
        .tasks
        .iter()
        .map(|t| t.title.as_str())
        .collect();
    assert_eq!(titles_after_empty, vec!["First", "Second"]);
    assert_eq!(
        SqliteIndex::open(&dir.path().join("index.db"))
            .unwrap()
            .cursor("ro")
            .unwrap(),
        Some(Cursor(b"cp-1".to_vec()))
    );
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);

    let t1_updated = make_task(1, "First updated");
    *next_scan.lock().unwrap() = ChangeSet::Partial {
        upserts: vec![t1_updated],
        deletes: Vec::new(),
        reason: Some("page 2 rate limited".into()),
    };
    let partial_report = app.reconcile(2_000).unwrap();
    assert!(partial_report.incomplete_scan);
    assert_eq!(
        partial_report.partial_reason.as_deref(),
        Some("page 2 rate limited")
    );
    assert!(!app.cache_refreshed());
    let cached = app.cached_list().unwrap();
    assert_eq!(cached.synced_ms, Some(1_000));
    let titles: Vec<_> = cached.tasks.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, vec!["First updated", "Second"]);
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);

    // Subsequent complete delta resumes from preserved `cp-1` and advances to `cp-2`.
    let t2_resumed = make_task(2, "Second resumed");
    *next_scan.lock().unwrap() = ChangeSet::Delta {
        upserts: vec![t2_resumed],
        deletes: Vec::new(),
        cursor: Cursor(b"cp-2".to_vec()),
    };
    let resumed_report = app.reconcile(3_000).unwrap();
    assert!(!resumed_report.incomplete_scan);
    assert_eq!(resumed_report.partial_reason, None);
    assert!(app.cache_refreshed());
    let cached_resumed = app.cached_list().unwrap();
    assert_eq!(cached_resumed.synced_ms, Some(3_000));
    let resumed_titles: Vec<_> = cached_resumed
        .tasks
        .iter()
        .map(|t| t.title.as_str())
        .collect();
    assert_eq!(resumed_titles, vec!["First updated", "Second resumed"]);

    // Subsequent empty complete delta takes the shortcut cleanly with `cp-2`.
    *next_scan.lock().unwrap() = ChangeSet::Delta {
        upserts: Vec::new(),
        deletes: Vec::new(),
        cursor: Cursor(b"cp-2".to_vec()),
    };
    let steady_report = app.reconcile(4_000).unwrap();
    assert!(!steady_report.incomplete_scan);
    assert_eq!(steady_report.partial_reason, None);
    assert!(app.cache_refreshed());
    assert_eq!(app.cached_list().unwrap().synced_ms, Some(4_000));
    {
        let cursors = seen_cursors.lock().unwrap();
        assert_eq!(cursors[0], Some(Cursor(b"0".to_vec())));
        assert_eq!(cursors[1], Some(Cursor(b"cp-1".to_vec())));
        assert_eq!(cursors[2], Some(Cursor(b"cp-1".to_vec())));
        assert_eq!(cursors[3], Some(Cursor(b"cp-1".to_vec())));
        assert_eq!(cursors[4], Some(Cursor(b"cp-2".to_vec())));
    }
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);

    let assert_unsupported =
        |res: Result<(), cadet_app::AppError>, expected: cadet_core::Capability| match res {
            Err(cadet_app::AppError::Backend(BackendError::Unsupported { capability })) => {
                assert_eq!(capability, expected.label());
            }
            other => panic!("expected Unsupported({}), got {other:?}", expected.label()),
        };
    assert_unsupported(app.add("Nope").map(|_| ()), cadet_core::Capability::Create);
    assert_unsupported(
        app.update_with_expected_revision(
            &t1.uid,
            &revision(&t1),
            cadet_app::TaskChanges {
                title: Some("Edited".into()),
                ..Default::default()
            },
        )
        .map(|_| ()),
        cadet_core::Capability::Edit,
    );
    assert_unsupported(
        app.edit_body(&t1.key, cadet_app::BodyEdit::Append("new body".into()))
            .map(|_| ()),
        cadet_core::Capability::Edit,
    );
    assert_unsupported(
        app.edit_text(&t1.key).map(|_| ()),
        cadet_core::Capability::EditRawText,
    );
    assert_unsupported(
        app.save_edit(
            &t1.key,
            cadet_core::TaskText {
                uid: t1.uid.clone(),
                path: t1.uid.as_str().into(),
                text: String::new(),
            },
            "edited".into(),
        )
        .map(|_| ()),
        cadet_core::Capability::EditRawText,
    );
    assert_unsupported(
        app.move_task(&t1.key, "done", true).map(|_| ()),
        cadet_core::Capability::ChangeState,
    );
    assert_unsupported(
        app.move_task_with_force(&t1.key, "done", true, true)
            .map(|_| ()),
        cadet_core::Capability::ChangeState,
    );
    assert_unsupported(
        app.move_tasks(std::slice::from_ref(&t1.key), "done")
            .map(|_| ()),
        cadet_core::Capability::ChangeState,
    );
    assert_unsupported(
        app.complete_tasks_with_force(std::slice::from_ref(&t1.key), true, false)
            .map(|_| ()),
        cadet_core::Capability::ChangeState,
    );
    assert_unsupported(
        app.complete_tasks_to_expected_with_force(
            &[(t1.key.clone(), t1.uid.clone())],
            "done",
            true,
            false,
        )
        .map(|_| ()),
        cadet_core::Capability::ChangeState,
    );
    assert_unsupported(
        app.complete_task_to_with_force(&t1.key, "done", true, false)
            .map(|_| ()),
        cadet_core::Capability::ChangeState,
    );
    assert_unsupported(
        app.change_priorities(
            std::slice::from_ref(&t1.key),
            &Priority::Normal,
            &Priority::High,
        )
        .map(|_| ()),
        cadet_core::Capability::Edit,
    );
    assert_unsupported(
        app.update_checked(
            &t1.key,
            cadet_app::TaskChanges::default(),
            Some((&t1.uid, "owner", None)),
        )
        .map(|_| ()),
        cadet_core::Capability::Claim,
    );
    assert_unsupported(
        app.delete(&t1.key).map(|_| ()),
        cadet_core::Capability::Delete,
    );
    assert_unsupported(
        app.set_parent(&t2.key, &t1.uid).map(|_| ()),
        cadet_core::Capability::ChangeParent,
    );
    assert_unsupported(
        app.remove_parent(&t2.key).map(|_| ()),
        cadet_core::Capability::ChangeParent,
    );
    assert_unsupported(
        app.change_parent_if(&t2.key, &t2.uid, None, Some(&t1.uid))
            .map(|_| ()),
        cadet_core::Capability::ChangeParent,
    );
    assert_unsupported(
        app.change_dependency(&t2.key, t1.uid.as_str(), true)
            .map(|_| ()),
        cadet_core::Capability::ChangeDependencies,
    );
    assert_unsupported(
        app.accept_missing(&Default::default(), 5_000).map(|_| ()),
        cadet_core::Capability::Delete,
    );
    assert_unsupported(
        app.reserve_key("RO").map(|_| ()),
        cadet_core::Capability::Create,
    );
    assert_unsupported(
        app.apply_client_write(cadet_app::ClientWrite {
            task: make_task(3, "Remote create"),
            expected: None,
            operation: Some(cadet_core::WriteOperation::Edit),
            command: None,
            normalize_due_spelling: false,
            set: Default::default(),
            transfer_from: None,
            priority_from_client_name: false,
            parent_aware: true,
            allow_open_sub_tasks: false,
        })
        .map(|_| ()),
        cadet_core::Capability::Create,
    );
    assert_unsupported(
        app.delete_for_client(&t1.uid, None, None, false, true, None),
        cadet_core::Capability::Delete,
    );
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn authoritative_post_write_supports_in_place_recurring_advance_and_multi_row_ancestor_restore() {
    use cadet_core::{
        Backend, BackendError, ChangeSet, Cursor, Observed, Priority, ProjectConfig, PutOptions,
        Revision, Snapshot, SourceCapabilities, Task, TaskKey, TaskUid, revision,
    };
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    struct AuthoritativeSideEffectBackend {
        cfg: ProjectConfig,
        tasks: Arc<Mutex<BTreeMap<TaskUid, Task>>>,
        recurring_uid: TaskUid,
        child_uid: TaskUid,
        parent_uid: TaskUid,
        seq: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Backend for AuthoritativeSideEffectBackend {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::full()
        }
        fn load_project(&self) -> Result<ProjectConfig, BackendError> {
            Ok(self.cfg.clone())
        }
        fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
            Ok(())
        }
        fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
            Ok(self.tasks.lock().unwrap().get(&uid).cloned())
        }
        fn put(
            &self,
            mut task: Task,
            _expected: Option<Revision>,
            _options: PutOptions,
        ) -> Result<Revision, BackendError> {
            let mut guard = self.tasks.lock().unwrap();
            if task.uid == self.recurring_uid && task.state == "done" {
                task.state = "todo".into();
                task.due = Some("2026-09-01".into());
            }
            let reopen_parent = task.uid == self.child_uid && task.state == "todo";
            let rev = revision(&task);
            guard.insert(task.uid.clone(), task);
            if reopen_parent && let Some(parent) = guard.get_mut(&self.parent_uid) {
                parent.state = "todo".into();
            }
            Ok(rev)
        }
        fn delete(&self, _uid: TaskUid, _expected: Option<Revision>) -> Result<(), BackendError> {
            Ok(())
        }
        fn adopt(
            &self,
            _path: String,
            _uid: TaskUid,
            _key: TaskKey,
            _now: jiff::Timestamp,
            _possible_duplicate_of: Option<TaskUid>,
        ) -> Result<Task, BackendError> {
            Err(BackendError::Unsupported {
                capability: "adopt".into(),
            })
        }
        fn scan(&self, _since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
            let guard = self.tasks.lock().unwrap();
            let observed = guard
                .values()
                .map(|t| Observed {
                    path: t.uid.as_str().into(),
                    uid: Some(t.uid.clone()),
                    revision: revision(t),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                })
                .collect();
            let tasks = guard
                .values()
                .map(|t| (t.uid.as_str().to_string(), t.clone()))
                .collect();
            let n = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Ok(ChangeSet::Snapshot {
                snapshot: Snapshot {
                    observed,
                    complete: true,
                    unreadable: Vec::new(),
                    non_tasks: Vec::new(),
                    unmaterialised: Vec::new(),
                    unreadable_keys: Vec::new(),
                    unidentified_parents: Vec::new(),
                    hidden_sub_task_uids: Default::default(),
                    sub_tasks_incomplete: false,
                    sub_task_projects: Vec::new(),
                    path_filter: None,
                },
                tasks,
                cursor: Some(Cursor(format!("cp-{n}").into_bytes())),
            })
        }
        fn has_authoritative_snapshots(&self) -> bool {
            true
        }
        fn snapshots_are_complete_truth(&self) -> bool {
            true
        }
        fn is_remote(&self) -> bool {
            true
        }
    }

    let cfg = ProjectConfig::parse(
        "[project]\nid = \"auth\"\nname = \"Auth\"\nprefix = \"AU\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let make = |num: u32,
                title: &str,
                state: &str,
                due: Option<&str>,
                parent: Option<TaskUid>,
                depends: Vec<String>| Task {
        uid: TaskUid::derived(&["auth", &num.to_string()]),
        key: TaskKey::new("AU", num),
        title: title.into(),
        state: state.into(),
        created: jiff::Timestamp::UNIX_EPOCH,
        updated: jiff::Timestamp::UNIX_EPOCH,
        due: due.map(str::to_string),
        priority: Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: depends,
        parent,
        fields: BTreeMap::new(),
        body: String::new(),
    };
    let recurring = make(1, "Recurring", "todo", Some("2026-08-01"), None, Vec::new());
    let dependent = make(
        2,
        "Dependent",
        "todo",
        None,
        None,
        vec![recurring.uid.as_str().to_string()],
    );
    let closed_parent = make(3, "Closed parent", "done", None, None, Vec::new());
    let closed_child = make(
        4,
        "Closed child",
        "done",
        None,
        Some(closed_parent.uid.clone()),
        Vec::new(),
    );

    let initial: BTreeMap<TaskUid, Task> = [
        recurring.clone(),
        dependent.clone(),
        closed_parent.clone(),
        closed_child.clone(),
    ]
    .into_iter()
    .map(|t| (t.uid.clone(), t))
    .collect();

    let dir = tempfile::tempdir().unwrap();
    let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
    let app = App::new(
        Box::new(AuthoritativeSideEffectBackend {
            cfg,
            tasks: Arc::new(Mutex::new(initial)),
            recurring_uid: recurring.uid.clone(),
            child_uid: closed_child.uid.clone(),
            parent_uid: closed_parent.uid.clone(),
            seq: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }),
        index,
        None,
        "auth".into(),
    );
    app.reconcile(1_000).unwrap();

    let report = app
        .complete_tasks(std::slice::from_ref(&recurring.key), true)
        .unwrap();
    assert!(app.cache_refreshed());
    assert_eq!(report.tasks.len(), 1);
    assert_eq!(report.tasks[0].state, "todo");
    assert_eq!(report.tasks[0].due.as_deref(), Some("2026-09-01"));
    assert_eq!(report.unblocked.as_deref(), Some(&[][..]));
    let cached_rec = app.get_cached_by_key(&recurring.key).unwrap();
    assert_eq!(cached_rec.state, "todo");
    assert_eq!(cached_rec.due.as_deref(), Some("2026-09-01"));

    let moved_child = app.move_task(&closed_child.key, "todo", false).unwrap();
    assert_eq!(moved_child.tasks[0].state, "todo");
    let cached_parent = app.get_cached_by_key(&closed_parent.key).unwrap();
    assert_eq!(cached_parent.state, "todo");
}

struct ConfigurableBackend {
    cfg: cadet_core::ProjectConfig,
    caps: cadet_core::SourceCapabilities,
    tasks: std::sync::Arc<
        std::sync::Mutex<std::collections::BTreeMap<cadet_core::TaskUid, cadet_core::Task>>,
    >,
    next_scan: std::sync::Arc<std::sync::Mutex<Option<cadet_core::ChangeSet>>>,
    write_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl cadet_core::Backend for ConfigurableBackend {
    fn capabilities(&self) -> cadet_core::SourceCapabilities {
        self.caps
    }
    fn load_project(&self) -> Result<cadet_core::ProjectConfig, cadet_core::BackendError> {
        Ok(self.cfg.clone())
    }
    fn save_project(
        &self,
        _cfg: cadet_core::ProjectConfig,
    ) -> Result<(), cadet_core::BackendError> {
        self.write_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(cadet_core::BackendError::Unsupported {
            capability: "save project".into(),
        })
    }
    fn get(
        &self,
        uid: cadet_core::TaskUid,
    ) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
        Ok(self.tasks.lock().unwrap().get(&uid).cloned())
    }
    fn put(
        &self,
        task: cadet_core::Task,
        _expected: Option<cadet_core::Revision>,
        _options: cadet_core::PutOptions,
    ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
        self.write_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let rev = cadet_core::revision(&task);
        self.tasks.lock().unwrap().insert(task.uid.clone(), task);
        Ok(rev)
    }
    fn delete(
        &self,
        _uid: cadet_core::TaskUid,
        _expected: Option<cadet_core::Revision>,
    ) -> Result<(), cadet_core::BackendError> {
        self.write_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(cadet_core::BackendError::Unsupported {
            capability: cadet_core::Capability::Delete.label().into(),
        })
    }
    fn adopt(
        &self,
        _path: String,
        _uid: cadet_core::TaskUid,
        _key: cadet_core::TaskKey,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<cadet_core::TaskUid>,
    ) -> Result<cadet_core::Task, cadet_core::BackendError> {
        self.write_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(cadet_core::BackendError::Unsupported {
            capability: cadet_core::Capability::Edit.label().into(),
        })
    }
    fn scan(
        &self,
        _since: Option<cadet_core::Cursor>,
    ) -> Result<cadet_core::ChangeSet, cadet_core::BackendError> {
        if let Some(custom) = self.next_scan.lock().unwrap().take() {
            return Ok(custom);
        }
        let guard = self.tasks.lock().unwrap();
        let observed = guard
            .values()
            .map(|t| cadet_core::Observed {
                path: t.uid.as_str().into(),
                uid: Some(t.uid.clone()),
                revision: cadet_core::revision(t),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            })
            .collect();
        let tasks = guard
            .values()
            .map(|t| (t.uid.as_str().to_string(), t.clone()))
            .collect();
        Ok(cadet_core::ChangeSet::Snapshot {
            snapshot: cadet_core::Snapshot {
                observed,
                complete: true,
                unreadable: Vec::new(),
                non_tasks: Vec::new(),
                unmaterialised: Vec::new(),
                unreadable_keys: Vec::new(),
                unidentified_parents: Vec::new(),
                hidden_sub_task_uids: Default::default(),
                sub_tasks_incomplete: false,
                sub_task_projects: Vec::new(),
                path_filter: None,
            },
            tasks,
            cursor: Some(cadet_core::Cursor(b"cp-snap".to_vec())),
        })
    }
    fn has_authoritative_snapshots(&self) -> bool {
        true
    }
    fn snapshots_are_complete_truth(&self) -> bool {
        true
    }
    fn is_remote(&self) -> bool {
        true
    }
}

struct ConfigurableFixture {
    _dir: tempfile::TempDir,
    index_path: std::path::PathBuf,
    app: App,
    task: cadet_core::Task,
    tasks: std::sync::Arc<
        std::sync::Mutex<std::collections::BTreeMap<cadet_core::TaskUid, cadet_core::Task>>,
    >,
    next_scan: std::sync::Arc<std::sync::Mutex<Option<cadet_core::ChangeSet>>>,
    write_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

fn make_configurable_task(num: u32, title: &str, created_s: i64) -> cadet_core::Task {
    cadet_core::Task {
        uid: cadet_core::TaskUid::generate(),
        key: cadet_core::TaskKey::new("PR", num),
        title: title.into(),
        state: "open".into(),
        created: jiff::Timestamp::from_second(created_s).unwrap(),
        updated: jiff::Timestamp::from_second(created_s).unwrap(),
        due: None,
        priority: cadet_core::Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: std::collections::BTreeMap::new(),
        body: String::new(),
    }
}

fn setup_configurable_fixture(caps: cadet_core::SourceCapabilities) -> ConfigurableFixture {
    setup_configurable_fixture_with_toml(caps, "")
}

fn setup_configurable_fixture_with_toml(
    caps: cadet_core::SourceCapabilities,
    extra_toml: &str,
) -> ConfigurableFixture {
    let cfg = cadet_core::ProjectConfig::parse(&format!(
        "[project]\nid = \"pr\"\nname = \"PR\"\nprefix = \"PR\"\n\
         [workflow]\nstates = [\"open\", \"doing\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]\n{extra_toml}"
    ))
    .unwrap();
    let task = make_configurable_task(1, "Original", 10);
    let tasks = std::sync::Arc::new(std::sync::Mutex::new(
        [(task.uid.clone(), task.clone())].into_iter().collect(),
    ));
    let next_scan = std::sync::Arc::new(std::sync::Mutex::new(None));
    let write_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dir = tempfile::tempdir().unwrap();
    let index_path = dir.path().join("index.db");
    let app = App::new(
        Box::new(ConfigurableBackend {
            cfg,
            caps,
            tasks: std::sync::Arc::clone(&tasks),
            next_scan: std::sync::Arc::clone(&next_scan),
            write_calls: std::sync::Arc::clone(&write_calls),
        }),
        SqliteIndex::open(&index_path).unwrap(),
        None,
        "pr".into(),
    );
    app.reconcile(1_000).unwrap();
    ConfigurableFixture {
        _dir: dir,
        index_path,
        app,
        task,
        tasks,
        next_scan,
        write_calls,
    }
}

#[test]
fn readonly_multi_terminal_completion_fails_closed_before_workflow_prompts() {
    use cadet_core::{BackendError, Capability, SourceCapabilities};
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture(SourceCapabilities::read_only());
    for res in [
        f.app
            .complete_tasks_with_force(std::slice::from_ref(&f.task.key), true, false)
            .map(|_| ()),
        f.app
            .complete_tasks_to_expected_with_force(
                &[(f.task.key.clone(), f.task.uid.clone())],
                "shipped",
                true,
                false,
            )
            .map(|_| ()),
        f.app
            .complete_task_to_with_force(&f.task.key, "shipped", true, false)
            .map(|_| ()),
    ] {
        assert!(matches!(
            res,
            Err(cadet_app::AppError::Backend(BackendError::Unsupported { ref capability }))
                if capability == Capability::ChangeState.label()
        ));
    }
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 0);
    let stored = f.tasks.lock().unwrap()[&f.task.uid].clone();
    assert_eq!(stored.state, "open");
    assert_eq!(stored.title, "Original");
    let cached = f.app.get_cached_by_key(&f.task.key).unwrap();
    assert_eq!(cached.state, "open");
    assert_eq!(cached.title, "Original");
}

#[test]
fn readonly_duplicate_key_holdback_preserves_cursor_in_delta() {
    use cadet_core::{ChangeSet, Cursor, SourceCapabilities};
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture(SourceCapabilities::read_only());
    let dup = make_configurable_task(1, "Duplicate", 20);
    *f.next_scan.lock().unwrap() = Some(ChangeSet::Delta {
        upserts: vec![dup],
        deletes: Vec::new(),
        cursor: Cursor(b"cp-dup".to_vec()),
    });
    let report = f.app.reconcile(2_000).unwrap();
    assert_eq!(report.held_from_list, 1);
    let warnings = f.app.drain_warnings();
    assert_eq!(
        warnings,
        vec![
            "`Duplicate` shares a task key on a read-only source and cannot be renumbered — it is held back from the list until resolved on the source"
        ]
    );
    let listed = f.app.cached_list().unwrap().tasks;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].uid, f.task.uid.as_str());
    assert_eq!(listed[0].title, "Original");
    assert_eq!(
        SqliteIndex::open(&f.index_path)
            .unwrap()
            .cursor("pr")
            .unwrap(),
        Some(Cursor(b"cp-snap".to_vec()))
    );
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn readonly_duplicate_key_holdback_warns_in_authoritative_snapshot() {
    use cadet_core::{ChangeSet, Cursor, Observed, Snapshot, SourceCapabilities, Task, revision};
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture(SourceCapabilities::read_only());
    let dup = make_configurable_task(1, "Duplicate", 20);
    let snap_tasks: BTreeMap<String, Task> = [
        (f.task.uid.as_str().to_string(), f.task.clone()),
        (dup.uid.as_str().to_string(), dup),
    ]
    .into_iter()
    .collect();
    let snap_observed = snap_tasks
        .values()
        .map(|t| Observed {
            path: t.uid.as_str().into(),
            uid: Some(t.uid.clone()),
            revision: revision(t),
            unsafe_dependency_target: false,
            unidentified_dependencies: Vec::new(),
        })
        .collect();
    *f.next_scan.lock().unwrap() = Some(ChangeSet::Snapshot {
        snapshot: Snapshot {
            observed: snap_observed,
            complete: true,
            unreadable: Vec::new(),
            non_tasks: Vec::new(),
            unmaterialised: Vec::new(),
            unreadable_keys: Vec::new(),
            unidentified_parents: Vec::new(),
            hidden_sub_task_uids: Default::default(),
            sub_tasks_incomplete: false,
            sub_task_projects: Vec::new(),
            path_filter: None,
        },
        tasks: snap_tasks,
        cursor: Some(Cursor(b"cp-snap-dup".to_vec())),
    });
    let report = f.app.reconcile(3_000).unwrap();
    assert_eq!(report.held_from_list, 1);
    let warnings = f.app.drain_warnings();
    assert_eq!(
        warnings,
        vec![
            "`Duplicate` shares a task key on a read-only source and cannot be renumbered — it is held back from the list until resolved on the source"
        ]
    );
    let listed = f.app.cached_list().unwrap().tasks;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].uid, f.task.uid.as_str());
    assert_eq!(listed[0].title, "Original");
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn state_only_backend_refuses_title_edits() {
    use cadet_core::{BackendError, Capability, SourceCapabilities, WriteOperation, revision};
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture(SourceCapabilities {
        change_state: true,
        ..SourceCapabilities::read_only()
    });
    assert!(matches!(
        f.app.update_with_expected_revision(
            &f.task.uid,
            &revision(&f.task),
            cadet_app::TaskChanges {
                title: Some("Blocked rename".into()),
                ..Default::default()
            },
        ),
        Err(cadet_app::AppError::Backend(BackendError::Unsupported { ref capability }))
            if capability == Capability::Edit.label()
    ));
    let mut client_rename = f.task.clone();
    client_rename.title = "Blocked client rename".into();
    assert!(matches!(
        f.app.apply_client_write(cadet_app::ClientWrite {
            task: client_rename,
            expected: Some(revision(&f.task)),
            operation: Some(WriteOperation::Edit),
            command: None,
            normalize_due_spelling: false,
            set: Default::default(),
            transfer_from: None,
            priority_from_client_name: false,
            parent_aware: true,
            allow_open_sub_tasks: false,
        }),
        Err(cadet_app::AppError::Backend(BackendError::Unsupported { ref capability }))
            if capability == Capability::Edit.label()
    ));
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 0);
    let stored = f.tasks.lock().unwrap()[&f.task.uid].clone();
    assert_eq!(stored.title, "Original");
    assert_eq!(stored.state, "open");
}

#[test]
fn state_only_backend_allows_completion() {
    use cadet_core::SourceCapabilities;
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture(SourceCapabilities {
        change_state: true,
        ..SourceCapabilities::read_only()
    });
    let completed = f
        .app
        .complete_task_to_with_force(&f.task.key, "shipped", true, false)
        .unwrap();
    assert_eq!(completed.tasks[0].state, "shipped");
    assert_eq!(completed.tasks[0].title, "Original");
    let stored = f.tasks.lock().unwrap()[&f.task.uid].clone();
    assert_eq!(stored.state, "shipped");
    assert_eq!(stored.title, "Original");
    let cached = f.app.get_cached_by_key(&f.task.key).unwrap();
    assert_eq!(cached.state, "shipped");
    assert_eq!(cached.title, "Original");
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn transfer_in_only_client_write_persists_transferred_task() {
    use cadet_core::{SourceCapabilities, WriteOperation, revision};
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture(SourceCapabilities {
        transfer_in: true,
        ..SourceCapabilities::read_only()
    });
    let mut updated_transfer = f.task.clone();
    updated_transfer.title = "Updated during transfer".into();
    updated_transfer.state = "shipped".into();
    let rev = f
        .app
        .apply_client_write(cadet_app::ClientWrite {
            task: updated_transfer,
            expected: Some(revision(&f.task)),
            operation: Some(WriteOperation::Edit),
            command: None,
            normalize_due_spelling: false,
            set: Default::default(),
            transfer_from: Some("src/SRC-1".into()),
            priority_from_client_name: false,
            parent_aware: true,
            allow_open_sub_tasks: false,
        })
        .unwrap();
    let stored = f.tasks.lock().unwrap()[&f.task.uid].clone();
    assert_eq!(stored.title, "Updated during transfer");
    assert_eq!(stored.state, "shipped");
    assert_eq!(rev, revision(&stored));
    let cached = f.app.get_cached_by_key(&f.task.key).unwrap();
    assert_eq!(cached.title, "Updated during transfer");
    assert_eq!(cached.state, "shipped");
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 1);
}

const OWNER_AND_NOTE_TOML: &str = "\
    [[fields]]\nname = \"owner\"\ntype = \"string\"\n\
    [[fields]]\nname = \"note\"\ntype = \"string\"\n";

fn claim_state_caps() -> cadet_core::SourceCapabilities {
    cadet_core::SourceCapabilities {
        claim: true,
        change_state: true,
        ..cadet_core::SourceCapabilities::read_only()
    }
}

fn assert_unsupported_cap<T>(
    res: Result<T, cadet_app::AppError>,
    expected: cadet_core::Capability,
) {
    assert!(matches!(
        res,
        Err(cadet_app::AppError::Backend(
            cadet_core::BackendError::Unsupported { ref capability }
        )) if capability == expected.label()
    ));
}

fn client_write_for(
    base: &cadet_core::Task,
    task: cadet_core::Task,
    operation: cadet_core::WriteOperation,
    set: &[&str],
) -> cadet_app::ClientWrite {
    cadet_app::ClientWrite {
        task,
        expected: Some(cadet_core::revision(base)),
        operation: Some(operation),
        command: None,
        normalize_due_spelling: false,
        set: set.iter().map(|s| (*s).to_string()).collect(),
        transfer_from: None,
        priority_from_client_name: false,
        parent_aware: true,
        allow_open_sub_tasks: false,
    }
}

#[test]
fn direct_claim_and_release_round_trip_without_edit_capability() {
    use cadet_core::FieldValue;
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture_with_toml(claim_state_caps(), OWNER_AND_NOTE_TOML);
    let claimed = f
        .app
        .update_checked(
            &f.task.key,
            cadet_app::TaskChanges {
                state: Some("doing".into()),
                fields: BTreeMap::from([("owner".into(), Some(FieldValue::Str("alice".into())))]),
                ..Default::default()
            },
            Some((&f.task.uid, "open", None)),
        )
        .unwrap();
    assert_eq!(claimed.state, "doing");
    assert_eq!(
        claimed.fields.get("owner"),
        Some(&FieldValue::Str("alice".into()))
    );
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 1);

    let released = f
        .app
        .update_checked(
            &f.task.key,
            cadet_app::TaskChanges {
                state: Some("open".into()),
                fields: BTreeMap::from([("owner".into(), None)]),
                ..Default::default()
            },
            Some((&f.task.uid, "doing", Some("alice"))),
        )
        .unwrap();
    assert_eq!(released.state, "open");
    assert_eq!(released.fields.get("owner"), None);
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn direct_claim_with_unrelated_edits_requires_edit_capability() {
    use cadet_core::{Capability, FieldValue};
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture_with_toml(claim_state_caps(), OWNER_AND_NOTE_TOML);
    assert_unsupported_cap(
        f.app.update_checked(
            &f.task.key,
            cadet_app::TaskChanges {
                title: Some("Changed".into()),
                state: Some("doing".into()),
                fields: BTreeMap::from([("owner".into(), Some(FieldValue::Str("alice".into())))]),
                ..Default::default()
            },
            Some((&f.task.uid, "open", None)),
        ),
        Capability::Edit,
    );
    assert_unsupported_cap(
        f.app.update_checked(
            &f.task.key,
            cadet_app::TaskChanges {
                state: Some("doing".into()),
                fields: BTreeMap::from([
                    ("owner".into(), Some(FieldValue::Str("alice".into()))),
                    ("note".into(), Some(FieldValue::Str("extra".into()))),
                ]),
                ..Default::default()
            },
            Some((&f.task.uid, "open", None)),
        ),
        Capability::Edit,
    );
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn direct_ordinary_owner_edits_require_edit_capability() {
    use cadet_core::{Capability, FieldValue};
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture_with_toml(claim_state_caps(), OWNER_AND_NOTE_TOML);
    assert_unsupported_cap(
        f.app.update(
            &f.task.key,
            cadet_app::TaskChanges {
                fields: BTreeMap::from([("owner".into(), Some(FieldValue::Str("alice".into())))]),
                ..Default::default()
            },
        ),
        Capability::Edit,
    );
    assert_unsupported_cap(
        f.app.update(
            &f.task.key,
            cadet_app::TaskChanges {
                state: Some("doing".into()),
                fields: BTreeMap::from([("owner".into(), Some(FieldValue::Str("alice".into())))]),
                ..Default::default()
            },
        ),
        Capability::Edit,
    );
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn direct_claim_requires_claim_and_change_state_capabilities() {
    use cadet_core::{Capability, FieldValue, SourceCapabilities};
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;

    let no_state_cap = setup_configurable_fixture_with_toml(
        SourceCapabilities {
            claim: true,
            ..SourceCapabilities::read_only()
        },
        OWNER_AND_NOTE_TOML,
    );
    assert_unsupported_cap(
        no_state_cap.app.update_checked(
            &no_state_cap.task.key,
            cadet_app::TaskChanges {
                state: Some("doing".into()),
                fields: BTreeMap::from([("owner".into(), Some(FieldValue::Str("alice".into())))]),
                ..Default::default()
            },
            Some((&no_state_cap.task.uid, "open", None)),
        ),
        Capability::ChangeState,
    );
    assert_eq!(no_state_cap.write_calls.load(Ordering::SeqCst), 0);

    let no_claim_cap = setup_configurable_fixture_with_toml(
        SourceCapabilities {
            change_state: true,
            ..SourceCapabilities::read_only()
        },
        OWNER_AND_NOTE_TOML,
    );
    assert_unsupported_cap(
        no_claim_cap.app.update_checked(
            &no_claim_cap.task.key,
            cadet_app::TaskChanges {
                state: Some("doing".into()),
                fields: BTreeMap::from([("owner".into(), Some(FieldValue::Str("alice".into())))]),
                ..Default::default()
            },
            Some((&no_claim_cap.task.uid, "open", None)),
        ),
        Capability::Claim,
    );
    assert_eq!(no_claim_cap.write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn direct_same_state_claim_and_release_are_rejected() {
    use cadet_core::{Capability, FieldValue, SourceCapabilities};
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;

    let partial = setup_configurable_fixture_with_toml(claim_state_caps(), OWNER_AND_NOTE_TOML);
    assert_unsupported_cap(
        partial.app.update_checked(
            &partial.task.key,
            cadet_app::TaskChanges {
                state: Some("open".into()),
                fields: BTreeMap::from([("owner".into(), Some(FieldValue::Str("alice".into())))]),
                ..Default::default()
            },
            Some((&partial.task.uid, "open", None)),
        ),
        Capability::Edit,
    );
    assert_eq!(partial.write_calls.load(Ordering::SeqCst), 0);

    let full =
        setup_configurable_fixture_with_toml(SourceCapabilities::full(), OWNER_AND_NOTE_TOML);
    for same_state in [None, Some("open".to_string())] {
        assert!(matches!(
            full.app.update_checked(
                &full.task.key,
                cadet_app::TaskChanges {
                    state: same_state,
                    fields: BTreeMap::from([(
                        "owner".into(),
                        Some(FieldValue::Str("alice".into()))
                    )]),
                    ..Default::default()
                },
                Some((&full.task.uid, "open", None)),
            ),
            Err(cadet_app::AppError::ClaimConflict)
        ));
    }
    assert_eq!(full.write_calls.load(Ordering::SeqCst), 0);

    full.app
        .update_checked(
            &full.task.key,
            cadet_app::TaskChanges {
                state: Some("doing".into()),
                fields: BTreeMap::from([("owner".into(), Some(FieldValue::Str("alice".into())))]),
                ..Default::default()
            },
            Some((&full.task.uid, "open", None)),
        )
        .unwrap();
    let writes_after_claim = full.write_calls.load(Ordering::SeqCst);
    for same_state in [None, Some("doing".to_string())] {
        assert!(matches!(
            full.app.update_checked(
                &full.task.key,
                cadet_app::TaskChanges {
                    state: same_state,
                    fields: BTreeMap::from([("owner".into(), None)]),
                    ..Default::default()
                },
                Some((&full.task.uid, "doing", Some("alice"))),
            ),
            Err(cadet_app::AppError::ClaimConflict)
        ));
    }
    assert_eq!(full.write_calls.load(Ordering::SeqCst), writes_after_claim);
}

#[test]
fn direct_claim_without_owner_field_config_is_refused() {
    use cadet_core::FieldValue;
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture(claim_state_caps());
    assert!(matches!(
        f.app.update_checked(
            &f.task.key,
            cadet_app::TaskChanges {
                state: Some("doing".into()),
                fields: BTreeMap::from([("owner".into(), Some(FieldValue::Str("alice".into())))]),
                ..Default::default()
            },
            Some((&f.task.uid, "open", None)),
        ),
        Err(cadet_app::AppError::Refused(ref msg)) if msg.contains("owner")
    ));
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn server_claim_and_release_round_trip_without_edit_capability() {
    use cadet_core::{FieldValue, WriteOperation, revision};
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture_with_toml(claim_state_caps(), OWNER_AND_NOTE_TOML);
    let mut claimed = f.task.clone();
    claimed.state = "doing".into();
    claimed
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    let rev = f
        .app
        .apply_client_write(client_write_for(
            &f.task,
            claimed,
            WriteOperation::Claim,
            &["state", "owner"],
        ))
        .unwrap();
    let stored = f.tasks.lock().unwrap()[&f.task.uid].clone();
    assert_eq!(rev, revision(&stored));
    assert_eq!(stored.state, "doing");
    assert_eq!(
        stored.fields.get("owner"),
        Some(&FieldValue::Str("alice".into()))
    );
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 1);

    let mut released = stored.clone();
    released.state = "open".into();
    released.fields.remove("owner");
    f.app
        .apply_client_write(client_write_for(
            &stored,
            released,
            WriteOperation::Release,
            &["state", "owner"],
        ))
        .unwrap();
    let stored = f.tasks.lock().unwrap()[&f.task.uid].clone();
    assert_eq!(stored.state, "open");
    assert_eq!(stored.fields.get("owner"), None);
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn server_claim_with_unrelated_edit_requires_edit_capability() {
    use cadet_core::{Capability, FieldValue, WriteOperation};
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture_with_toml(claim_state_caps(), OWNER_AND_NOTE_TOML);
    let mut with_note = f.task.clone();
    with_note.state = "doing".into();
    with_note
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    with_note
        .fields
        .insert("note".into(), FieldValue::Str("extra".into()));
    assert_unsupported_cap(
        f.app.apply_client_write(client_write_for(
            &f.task,
            with_note,
            WriteOperation::Claim,
            &["state", "owner", "note"],
        )),
        Capability::Edit,
    );
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn server_ordinary_owner_edit_requires_edit_capability() {
    use cadet_core::{Capability, FieldValue, WriteOperation};
    use std::sync::atomic::Ordering;

    let f = setup_configurable_fixture_with_toml(claim_state_caps(), OWNER_AND_NOTE_TOML);
    let mut edit_owner = f.task.clone();
    edit_owner.state = "doing".into();
    edit_owner
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    assert_unsupported_cap(
        f.app.apply_client_write(client_write_for(
            &f.task,
            edit_owner,
            WriteOperation::Edit,
            &["state", "owner"],
        )),
        Capability::Edit,
    );
    assert_eq!(f.write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn server_claim_requires_claim_and_change_state_capabilities() {
    use cadet_core::{Capability, FieldValue, SourceCapabilities, WriteOperation};
    use std::sync::atomic::Ordering;

    let no_state = setup_configurable_fixture_with_toml(
        SourceCapabilities {
            claim: true,
            ..SourceCapabilities::read_only()
        },
        OWNER_AND_NOTE_TOML,
    );
    let mut claim_task = no_state.task.clone();
    claim_task.state = "doing".into();
    claim_task
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    assert_unsupported_cap(
        no_state.app.apply_client_write(client_write_for(
            &no_state.task,
            claim_task,
            WriteOperation::Claim,
            &["state", "owner"],
        )),
        Capability::ChangeState,
    );
    assert_eq!(no_state.write_calls.load(Ordering::SeqCst), 0);

    let no_claim = setup_configurable_fixture_with_toml(
        SourceCapabilities {
            change_state: true,
            ..SourceCapabilities::read_only()
        },
        OWNER_AND_NOTE_TOML,
    );
    let mut claim_task = no_claim.task.clone();
    claim_task.state = "doing".into();
    claim_task
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    assert_unsupported_cap(
        no_claim.app.apply_client_write(client_write_for(
            &no_claim.task,
            claim_task,
            WriteOperation::Claim,
            &["state", "owner"],
        )),
        Capability::Claim,
    );
    assert_eq!(no_claim.write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn server_same_state_claim_and_release_are_rejected() {
    use cadet_core::{Capability, FieldValue, SourceCapabilities, WriteOperation};
    use std::sync::atomic::Ordering;

    let partial = setup_configurable_fixture_with_toml(claim_state_caps(), OWNER_AND_NOTE_TOML);
    let mut same_state = partial.task.clone();
    same_state
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    assert_unsupported_cap(
        partial.app.apply_client_write(client_write_for(
            &partial.task,
            same_state,
            WriteOperation::Claim,
            &["owner"],
        )),
        Capability::Edit,
    );
    assert_eq!(partial.write_calls.load(Ordering::SeqCst), 0);

    let full =
        setup_configurable_fixture_with_toml(SourceCapabilities::full(), OWNER_AND_NOTE_TOML);
    let mut full_same = full.task.clone();
    full_same
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    assert!(matches!(
        full.app.apply_client_write(client_write_for(
            &full.task,
            full_same,
            WriteOperation::Claim,
            &["owner"],
        )),
        Err(cadet_app::AppError::ClaimConflict)
    ));
    assert_eq!(full.write_calls.load(Ordering::SeqCst), 0);

    let mut claimed = full.task.clone();
    claimed.state = "doing".into();
    claimed
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    full.app
        .apply_client_write(client_write_for(
            &full.task,
            claimed,
            WriteOperation::Claim,
            &["state", "owner"],
        ))
        .unwrap();
    let stored = full.tasks.lock().unwrap()[&full.task.uid].clone();
    let writes_after_claim = full.write_calls.load(Ordering::SeqCst);
    let mut same_state_release = stored.clone();
    same_state_release.fields.remove("owner");
    assert!(matches!(
        full.app.apply_client_write(client_write_for(
            &stored,
            same_state_release,
            WriteOperation::Release,
            &["owner"],
        )),
        Err(cadet_app::AppError::ClaimConflict)
    ));
    assert_eq!(full.write_calls.load(Ordering::SeqCst), writes_after_claim);
}
