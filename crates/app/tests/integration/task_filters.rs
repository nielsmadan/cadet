use cadet_app::{App, AppError, GitError, GitNet};
use cadet_backend_markdown::MarkdownBackend;
use cadet_core::{BackendError, RejectReason, TaskFilter, TaskKey, TaskUid};
use cadet_store_sqlite::SqliteIndex;
use std::path::Path;

fn write_config(root: &Path, tasks_section: &str) {
    std::fs::write(
        root.join("project.toml"),
        format!(
            "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\n\
             {tasks_section}\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
        ),
    )
    .unwrap();
}

fn write_task(root: &Path, rel: &str, uid: &TaskUid, key_num: u32, title: &str) -> Vec<u8> {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let content = format!(
        "---\nuid: {}\nkey: P-{key_num}\ntitle: \"{title}\"\nstate: todo\n\
         created: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\nbody\n",
        uid.as_str()
    );
    std::fs::write(&path, &content).unwrap();
    content.into_bytes()
}

#[test]
fn excluding_many_tasks_hides_them_immediately_without_deletions_and_restores_stable_identities() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "");

    let mut archived_uids = Vec::new();
    let mut archived_bytes = Vec::new();
    for i in 1..=8u32 {
        let uid = TaskUid::generate();
        let rel = format!("archive/t{i}.md");
        let bytes = write_task(dir.path(), &rel, &uid, i, &format!("Archived {i}"));
        archived_uids.push((rel, uid, i));
        archived_bytes.push(bytes);
    }
    let u9 = TaskUid::generate();
    let u10 = TaskUid::generate();
    write_task(dir.path(), "tasks/t9.md", &u9, 9, "Keep 9");
    write_task(dir.path(), "tasks/t10.md", &u10, 10, "Keep 10");

    let db_path = dir.path().join(".index.db");
    let app = App::new(
        Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
        SqliteIndex::open(&db_path).unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();
    assert_eq!(app.list(true).unwrap().len(), 10);

    let unadopted_path = dir.path().join("archive/unadopted.md");
    let unadopted_bytes = b"---\nstate: todo\ntitle: Never adopt\n---\n".to_vec();
    std::fs::write(&unadopted_path, &unadopted_bytes).unwrap();
    write_config(dir.path(), "[tasks]\nexclude = [\"archive/**\"]\n");

    let report = app.reconcile(2_000).unwrap();
    assert_eq!(report.scan_rejected, None);
    assert_eq!(report.deleted, 0);
    assert_eq!(report.pending_deletion, 0);
    assert_eq!(report.filtered, 8);
    assert_eq!(report.pending_adoption, 0);

    let fresh: Vec<String> = app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|t| t.key.to_string())
        .collect();
    assert_eq!(fresh, vec!["P-9", "P-10"]);

    let cached_app = App::only_cached(SqliteIndex::open(&db_path).unwrap(), "p".into());
    let cached: Vec<String> = cached_app
        .cached_list()
        .unwrap()
        .tasks
        .into_iter()
        .map(|t| t.key.to_string())
        .collect();
    assert_eq!(cached, vec!["P-9", "P-10"]);

    let adopt_report = app.adopt_pending(120_000).unwrap();
    assert_eq!(adopt_report.adopted, 0);
    assert_eq!(adopt_report.pending_adoption, 0);
    assert!(app.inspect_missing().unwrap().missing.is_empty());

    for ((rel, _, _), expected) in archived_uids.iter().zip(&archived_bytes) {
        assert_eq!(std::fs::read(dir.path().join(rel)).unwrap(), *expected);
    }
    assert_eq!(std::fs::read(&unadopted_path).unwrap(), unadopted_bytes);

    std::fs::remove_file(&unadopted_path).unwrap();
    write_config(dir.path(), "");
    let restored_report = app.reconcile(125_000).unwrap();
    assert_eq!(restored_report.scan_rejected, None);
    assert_eq!(restored_report.adopted, 8);
    assert_eq!(restored_report.renumbered, 0);

    let listed = app.list(true).unwrap();
    assert_eq!(listed.len(), 10);
    for ((rel, uid, num), expected) in archived_uids.iter().zip(&archived_bytes) {
        let row = listed
            .iter()
            .find(|t| t.uid == uid.as_str())
            .expect("restored task must keep its original uid");
        assert_eq!(row.key, TaskKey::new("P", *num));
        assert_eq!(std::fs::read(dir.path().join(rel)).unwrap(), *expected);
    }
}

#[test]
fn high_key_allocation_and_rebuilds_preserve_filtered_identities() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "");

    let u1 = TaskUid::generate();
    let u5 = TaskUid::generate();
    write_task(dir.path(), "keep.md", &u1, 1, "Keep 1");
    let hidden_bytes = write_task(dir.path(), "archive/high.md", &u5, 5, "Hidden 5");

    let app = App::new(
        Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
        SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();

    write_config(dir.path(), "[tasks]\nexclude = [\"archive/**\"]\n");
    let r = app.reconcile(2_000).unwrap();
    assert_eq!(r.filtered, 1);
    assert_eq!(r.deleted, 0);

    let added = app.add("Fresh task").unwrap();
    assert_eq!(added.key, TaskKey::new("P", 6));

    app.clear_index().unwrap();
    app.reconcile(3_000).unwrap();
    let after_rebuild = app.add("After rebuild").unwrap();
    assert_eq!(after_rebuild.key, TaskKey::new("P", 7));

    write_config(dir.path(), "");
    let restored = app.reconcile(4_000).unwrap();
    assert_eq!(restored.renumbered, 0);
    let found = app.get_by_key(&TaskKey::new("P", 5)).unwrap();
    assert_eq!(found.uid, u5);
    assert_eq!(found.key, TaskKey::new("P", 5));
    assert_eq!(
        std::fs::read(dir.path().join("archive/high.md")).unwrap(),
        hidden_bytes
    );
}

#[test]
fn excluding_tasks_clears_pending_deletions_renumbers_and_shown_keys() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "");

    let u_keep = TaskUid::generate();
    let u_dup = TaskUid::generate();
    let u_gone = TaskUid::generate();
    write_task(dir.path(), "tasks/keep.md", &u_keep, 1, "Keep");
    write_task(dir.path(), "archive/dup.md", &u_dup, 1, "Dup");
    write_task(dir.path(), "archive/gone.md", &u_gone, 2, "Gone");

    let db_path = dir.path().join(".index.db");
    let app = App::new(
        Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
        SqliteIndex::open(&db_path).unwrap(),
        None,
        "p".into(),
    );
    let first = app.reconcile(1_000).unwrap();
    assert_eq!(first.pending_renumber, 1);

    std::fs::remove_file(dir.path().join("archive/gone.md")).unwrap();
    let second = app.reconcile(2_000).unwrap();
    assert_eq!(second.pending_deletion, 1);

    let index = SqliteIndex::open(&db_path).unwrap();
    assert_eq!(index.view("p").unwrap().pending_deletions.len(), 1);
    assert_eq!(index.pending_renumbers("p").unwrap().len(), 1);
    assert_eq!(index.shown_keys("p").unwrap().len(), 1);

    write_config(dir.path(), "[tasks]\nexclude = [\"archive/**\"]\n");
    let filtered = app.reconcile(3_000).unwrap();
    assert_eq!(filtered.filtered, 2);
    assert_eq!(filtered.deleted, 0);
    assert_eq!(filtered.pending_deletion, 0);
    assert_eq!(filtered.pending_renumber, 0);
    assert!(index.view("p").unwrap().pending_deletions.is_empty());
    assert!(index.pending_renumbers("p").unwrap().is_empty());
    assert!(index.shown_keys("p").unwrap().is_empty());
}

#[test]
fn inspect_missing_retains_unscanned_added_tasks_under_include_filter() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "[tasks]\ninclude = [\"*.md\"]\n");

    let app = App::new(
        Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
        SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    let keep = app.add("Keep").unwrap();
    app.reconcile(1_000).unwrap();
    let loose = dir.path().join("loose.md");
    std::fs::write(&loose, "---\ntitle: Loose\nstate: todo\n---\n").unwrap();
    let added = app.add("Unscanned").unwrap();
    std::fs::remove_file(&loose).unwrap();
    std::fs::remove_file(dir.path().join("unscanned.md")).unwrap();

    let inspection = app.inspect_missing().unwrap();
    assert_eq!(inspection.total, 2);
    assert_eq!(inspection.missing.len(), 1);
    assert_eq!(inspection.missing[0].uid, added.uid);
    assert_eq!(inspection.missing[0].path, "(not yet scanned)");
    assert_ne!(inspection.missing[0].uid, keep.uid);
}

#[cfg(unix)]
#[test]
fn filtered_tasks_drop_cleanly_even_during_incomplete_scans_and_clear_pending_rows() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "");

    let u_keep = TaskUid::generate();
    let u_hide = TaskUid::generate();
    write_task(dir.path(), "tasks/keep.md", &u_keep, 1, "Keep");
    write_task(dir.path(), "archive/hide.md", &u_hide, 2, "Hide");
    std::fs::write(
        dir.path().join("archive/draft.md"),
        "---\nstate: todo\ntitle: Draft\n---\n",
    )
    .unwrap();

    let app = App::new(
        Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
        SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    let first = app.reconcile(1_000).unwrap();
    assert_eq!(first.pending_adoption, 1);

    let unreadable = dir.path().join("tasks/locked.md");
    std::fs::write(&unreadable, "---\nstate: todo\ntitle: Locked\n---\n").unwrap();
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_to_string(&unreadable).is_ok() {
        let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644));
        return;
    }

    write_config(dir.path(), "[tasks]\nexclude = [\"archive/**\"]\n");
    let report = app.reconcile(2_000).unwrap();
    let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644));

    assert!(report.incomplete_scan);
    assert_ne!(report.scan_rejected, Some(RejectReason::Incomplete));
    assert_eq!(report.filtered, 1);
    assert_eq!(report.deleted, 0);
    assert_eq!(report.pending_deletion, 0);
    assert_eq!(app.earliest_pending_since_ms().unwrap(), None);

    let keys: Vec<String> = app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|t| t.key.to_string())
        .collect();
    assert_eq!(keys, vec!["P-1"]);
}

#[cfg(unix)]
#[test]
fn unreadable_known_task_stays_cached_while_newly_excluded_task_drops() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "");

    let u_keep = TaskUid::generate();
    let u_locked = TaskUid::generate();
    let u_hide = TaskUid::generate();
    write_task(dir.path(), "tasks/keep.md", &u_keep, 1, "Keep");
    write_task(dir.path(), "tasks/locked.md", &u_locked, 2, "Locked");
    write_task(dir.path(), "archive/hide.md", &u_hide, 3, "Hide");

    let app = App::new(
        Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
        SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();

    let locked = dir.path().join("tasks/locked.md");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_to_string(&locked).is_ok() {
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644));
        return;
    }

    write_config(dir.path(), "[tasks]\nexclude = [\"archive/**\"]\n");
    let report = app.reconcile(2_000).unwrap();
    let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644));

    assert!(report.incomplete_scan);
    assert_eq!(report.scan_rejected, None);
    assert_eq!(report.filtered, 1);

    let keys: Vec<String> = app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|t| t.key.to_string())
        .collect();
    assert_eq!(keys, vec!["P-1", "P-2"]);
}

#[test]
fn local_undo_refuses_ordinary_and_forced_when_operation_touches_excluded_file_and_preserves_history()
 {
    let dir = tempfile::tempdir().unwrap();
    let history_dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "");

    let app = App::new(
        Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
        SqliteIndex::open_in_memory().unwrap(),
        Some(GitNet::new(
            history_dir.path().join("repo"),
            dir.path().to_path_buf(),
        )),
        "p".into(),
    );

    let mine = app.add("mine").unwrap();
    let theirs = app.add("theirs").unwrap();
    let theirs_path = dir.path().join("theirs.md");
    let theirs_bytes = std::fs::read(&theirs_path).unwrap();
    let op_id = app.next_undo(false).unwrap().id;

    write_config(dir.path(), "[tasks]\nexclude = [\"theirs.md\"]\n");
    app.reconcile(1_000).unwrap();
    assert_eq!(
        app.list(true)
            .unwrap()
            .into_iter()
            .map(|t| t.key)
            .collect::<Vec<_>>(),
        vec![mine.key.clone()]
    );

    for err in [
        app.next_undo(false).unwrap_err(),
        app.next_undo(true).unwrap_err(),
        app.undo().unwrap_err(),
        app.undo_change(Some(&op_id), false).unwrap_err(),
        app.undo_change(Some(&op_id), true).unwrap_err(),
    ] {
        assert!(!err.yields_to_force(), "{err:?}");
        assert!(
            matches!(err, AppError::Git(GitError::ExcludedByFilter(_))),
            "{err:?}"
        );
    }
    assert_eq!(std::fs::read(&theirs_path).unwrap(), theirs_bytes);

    write_config(dir.path(), "");
    app.reconcile(2_000).unwrap();
    assert_eq!(app.next_undo(false).unwrap().id, op_id);
    let undone = app.undo_change(Some(&op_id), false).unwrap();
    assert_eq!(undone.keys, vec![theirs.key]);
    assert!(!theirs_path.exists());

    let theirs2 = app.add("theirs").unwrap();
    assert_eq!(
        app.move_tasks(&[mine.key.clone(), theirs2.key.clone()], "doing")
            .unwrap(),
        2
    );
    let mine_before = std::fs::read(dir.path().join("mine.md")).unwrap();
    let theirs2_before = std::fs::read(&theirs_path).unwrap();
    let batch_op = app.next_undo(false).unwrap().id;

    write_config(dir.path(), "[tasks]\nexclude = [\"theirs.md\"]\n");
    for force in [false, true] {
        let err = app.undo_change(Some(&batch_op), force).unwrap_err();
        assert!(
            matches!(err, AppError::Git(GitError::ExcludedByFilter(_))),
            "{err:?}"
        );
    }
    assert_eq!(
        std::fs::read(dir.path().join("mine.md")).unwrap(),
        mine_before
    );
    assert_eq!(std::fs::read(&theirs_path).unwrap(), theirs2_before);

    write_config(dir.path(), "");
    let batch_undone = app.undo_change(Some(&batch_op), false).unwrap();
    assert_eq!(batch_undone.keys, vec![mine.key, theirs2.key]);
}

#[test]
fn rejected_large_drop_scan_still_hides_excluded_rows_while_keeping_missing_rows_protected() {
    let dir = tempfile::tempdir().unwrap();
    let idx_dir = tempfile::tempdir().unwrap();
    let idx_path = idx_dir.path().join("index.db");
    write_config(dir.path(), "");

    let u_theirs = TaskUid::generate();
    write_task(dir.path(), "theirs.md", &u_theirs, 1, "Theirs");
    let mut others = Vec::new();
    for i in 2..=7u32 {
        let uid = TaskUid::generate();
        let rel = format!("keep-{i}.md");
        write_task(dir.path(), &rel, &uid, i, &format!("Keep {i}"));
        others.push((rel, uid, format!("P-{i}")));
    }

    let app = App::new(
        Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
        SqliteIndex::open(&idx_path).unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();

    let moved_dir = tempfile::tempdir().unwrap();
    for (rel, _, _) in &others {
        std::fs::rename(dir.path().join(rel), moved_dir.path().join(rel)).unwrap();
    }
    write_config(dir.path(), "[tasks]\nexclude = [\"theirs.md\"]\n");

    let report = app.reconcile(2_000).unwrap();
    assert_eq!(
        report.scan_rejected,
        Some(RejectReason::SuspectedIncompleteScan)
    );
    assert_eq!(report.known_tasks, 6);
    assert_eq!(report.missing_tasks.len(), 6);
    assert!(report.missing_tasks.iter().all(|m| m.uid != u_theirs));

    let expected_keys: Vec<String> = others.iter().map(|(_, _, k)| k.clone()).collect();
    let listed: Vec<String> = app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|t| t.key.to_string())
        .collect();
    assert_eq!(listed, expected_keys);

    let cached_filtered: Vec<String> = app
        .list_cached_filtered(true, &TaskFilter::default())
        .unwrap()
        .into_iter()
        .map(|t| t.key.to_string())
        .collect();
    assert_eq!(cached_filtered, expected_keys);

    let only_cached = App::only_cached(SqliteIndex::open(&idx_path).unwrap(), "p".into());
    let offline_keys: Vec<String> = only_cached
        .cached_list()
        .unwrap()
        .tasks
        .into_iter()
        .map(|t| t.key.to_string())
        .collect();
    assert_eq!(offline_keys, expected_keys);
    assert!(matches!(
        only_cached.cached_detail(&u_theirs).unwrap_err(),
        AppError::Backend(BackendError::NotFound)
    ));

    let second = app.reconcile(3_000).unwrap();
    assert_eq!(
        second.scan_rejected,
        Some(RejectReason::SuspectedIncompleteScan)
    );
    assert_eq!(second.known_tasks, 6);
    assert_eq!(second.missing_tasks.len(), 6);
}

#[cfg(unix)]
#[test]
fn rejected_incomplete_scan_hides_excluded_row_while_keeping_missing_included_row() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "");

    let u_theirs = TaskUid::generate();
    let u_mine = TaskUid::generate();
    write_task(dir.path(), "theirs.md", &u_theirs, 1, "Theirs");
    write_task(dir.path(), "mine.md", &u_mine, 2, "Mine");

    let app = App::new(
        Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
        SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    app.reconcile(1_000).unwrap();

    std::fs::remove_file(dir.path().join("mine.md")).unwrap();
    let locked = dir.path().join("locked.md");
    std::fs::write(&locked, "---\nstate: todo\ntitle: Locked\n---\n").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_to_string(&locked).is_ok() {
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644));
        return;
    }
    write_config(dir.path(), "[tasks]\nexclude = [\"theirs.md\"]\n");

    let report = app.reconcile(2_000).unwrap();
    let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644));

    assert_eq!(report.scan_rejected, Some(RejectReason::Incomplete));
    assert_eq!(
        app.list(true)
            .unwrap()
            .into_iter()
            .map(|t| t.key.to_string())
            .collect::<Vec<_>>(),
        vec!["P-2"]
    );
    assert_eq!(
        app.cached_list()
            .unwrap()
            .tasks
            .into_iter()
            .map(|t| t.key.to_string())
            .collect::<Vec<_>>(),
        vec!["P-2"]
    );
}

#[cfg(unix)]
#[test]
fn in_root_symlink_cannot_expose_or_mutate_excluded_task() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "");

    let app = App::new(
        Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
        SqliteIndex::open_in_memory().unwrap(),
        None,
        "p".into(),
    );
    let mine = app.add("mine").unwrap();
    let theirs = app.add("theirs").unwrap();
    let theirs_bytes = std::fs::read(dir.path().join("theirs.md")).unwrap();

    write_config(dir.path(), "[tasks]\nexclude = [\"theirs.md\"]\n");
    std::os::unix::fs::symlink(dir.path().join("theirs.md"), dir.path().join("alias.md")).unwrap();

    app.reconcile(1_000).unwrap();
    assert_eq!(
        app.list(true)
            .unwrap()
            .into_iter()
            .map(|t| t.key)
            .collect::<Vec<_>>(),
        vec![mine.key]
    );
    assert!(app.move_tasks(&[theirs.key], "doing").is_err());
    assert_eq!(
        std::fs::read(dir.path().join("theirs.md")).unwrap(),
        theirs_bytes
    );
}

#[test]
fn hidden_highest_key_survives_deleted_index_rebuild_and_unhides_without_collision() {
    let dir = tempfile::tempdir().unwrap();
    let idx_dir = tempfile::tempdir().unwrap();
    let index_path = idx_dir.path().join("index.db");
    let hw_path = dir.path().join(cadet_backend_markdown::HIGH_WATER_FILE);
    write_config(dir.path(), "");

    let u1 = TaskUid::generate();
    let u2 = TaskUid::generate();
    let u5 = TaskUid::generate();
    write_task(dir.path(), "active/one.md", &u1, 1, "One");
    write_task(dir.path(), "active/two.md", &u2, 2, "Two");
    let hidden_bytes = write_task(dir.path(), "archive/five.md", &u5, 5, "Highest hidden");

    let open = || {
        App::new(
            Box::new(MarkdownBackend::new(dir.path().to_path_buf())),
            SqliteIndex::open(&index_path).unwrap(),
            None,
            "p".into(),
        )
    };

    let app = open();
    app.reconcile(1_000).unwrap();
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 5\n"
    );

    std::fs::remove_file(&hw_path).unwrap();
    write_config(dir.path(), "[tasks]\nexclude = [\"archive/**\"]\n");
    let filtered = app.reconcile(2_000).unwrap();
    assert_eq!(filtered.filtered, 1);
    assert_eq!(filtered.deleted, 0);
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 5\n"
    );
    assert_eq!(
        std::fs::read(dir.path().join("archive/five.md")).unwrap(),
        hidden_bytes
    );
    drop(app);

    for suffix in ["", "-wal", "-shm"] {
        let p = idx_dir.path().join(format!("index.db{suffix}"));
        if p.exists() {
            std::fs::remove_file(p).unwrap();
        }
    }

    let rebuilt = open();
    rebuilt.reconcile(3_000).unwrap();
    let hidden_keys: Vec<_> = rebuilt
        .list(true)
        .unwrap()
        .into_iter()
        .map(|t| t.key.to_string())
        .collect();
    assert_eq!(hidden_keys, ["P-1", "P-2"]);

    let added = rebuilt.add("While hidden").unwrap();
    assert_eq!(added.key, TaskKey::new("P", 6));
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 6\n"
    );

    write_config(dir.path(), "");
    let unhidden = rebuilt.reconcile(4_000).unwrap();
    assert_eq!(unhidden.renumbered, 0);
    assert_eq!(unhidden.pending_renumber, 0);
    let restored = rebuilt.get_by_key(&TaskKey::new("P", 5)).unwrap();
    assert_eq!(restored.uid, u5);
    assert_eq!(restored.key, TaskKey::new("P", 5));
    assert_eq!(
        rebuilt.get_by_key(&TaskKey::new("P", 6)).unwrap().uid,
        added.uid
    );
    assert_eq!(
        std::fs::read(dir.path().join("archive/five.md")).unwrap(),
        hidden_bytes
    );
    assert_eq!(
        rebuilt.add("After unhide").unwrap().key,
        TaskKey::new("P", 7)
    );
}
