use cadet_backend_local_db::LocalDbBackend;
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, FieldValue, Priority, PutOptions, Task, TaskKey,
    TaskUid, conformance,
};
use std::collections::BTreeMap;
use std::path::Path;

const CONFIG: &str = r#"
[project]
id = "t"
name = "T"
prefix = "T"

[tasks]
match = "frontmatter"

[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[[fields]]
name = "estimate"
type = "int"
"#;

fn backend() -> (tempfile::TempDir, LocalDbBackend) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("t.toml");
    std::fs::write(&cfg, CONFIG).unwrap();
    let b = LocalDbBackend::open(&dir.path().join("t.db")).unwrap();
    (dir, b)
}

fn task(n: u32, title: &str) -> Task {
    let mut fields = BTreeMap::new();
    fields.insert("estimate".to_string(), FieldValue::Int(3));
    Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("T", n),
        title: title.into(),
        state: "todo".into(),
        created: "2026-08-02T00:00:00Z".parse().unwrap(),
        updated: "2026-08-02T00:00:00Z".parse().unwrap(),
        due: Some("2026-09-01".into()),
        priority: Priority::High,
        tags: vec!["home".into(), "urgent".into()],
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields,
        body: "some body\n".into(),
    }
}

fn assert_malformed_project_config(err: BackendError, config_path: &Path) {
    let message = err.to_string();
    match &err {
        BackendError::MalformedProjectConfig { path, .. } => {
            let path = Path::new(path);
            assert!(path.is_absolute(), "config path must be absolute: {path:?}");
            assert_eq!(path, config_path);
        }
        other => panic!("expected malformed project config, got {other:?}"),
    }
    assert!(message.contains("project config"), "{message}");
    assert!(!message.contains("task file"), "{message}");
}

#[test]
fn local_db_satisfies_the_conformance_suite() {
    let (_d, b) = backend();
    conformance::assert_scan_is_a_complete_snapshot(&b);
    conformance::assert_round_trip(&b, task(1, "round trip"));
    conformance::assert_stale_revision_is_rejected(&b, task(2, "stale"));
    conformance::assert_delete_removes_the_task(&b, task(3, "delete me"));
    conformance::assert_scan_detects_a_change(&b, task(4, "watch me"));
    conformance::assert_default_put_carries_the_task_forward(&b, task(5, "carried forward"));
    conformance::assert_prefix_rename(&b, task(6, "prefix rename"), "REN");
}

#[test]
fn adopt_is_unsupported_because_there_are_no_loose_rows() {
    let (_d, b) = backend();
    let err = b
        .adopt(
            "anything".into(),
            TaskUid::generate(),
            TaskKey::new("T", 9),
            "2026-08-02T00:00:00Z".parse().unwrap(),
            None,
        )
        .unwrap_err();
    assert!(
        matches!(err, BackendError::Unsupported { .. }),
        "adopt must report Unsupported, not a fake success: {err:?}"
    );
}

#[test]
fn the_project_config_comes_from_the_sibling_toml() {
    let (_d, b) = backend();
    let cfg = b.load_project().unwrap();
    assert_eq!(cfg.prefix, "T");
    assert_eq!(cfg.fields.len(), 1, "the declared field must be read");
}

#[test]
fn malformed_project_config_reports_config_path_for_load_and_snapshot_scan() {
    let (dir, _uid) = {
        let (dir, b) = backend();
        let t = task(1, "stored before config broke");
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        (dir, t.uid)
    };
    let config_path = dir.path().join("t.toml");
    std::fs::write(&config_path, "not [ valid toml").unwrap();

    let b = LocalDbBackend::open(&dir.path().join("t.db")).unwrap();
    assert_malformed_project_config(b.load_project().unwrap_err(), &config_path);
    assert_malformed_project_config(b.scan(None).unwrap_err(), &config_path);
}

#[test]
fn scan_rejects_malformed_project_config_for_an_empty_store() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("t.toml");
    std::fs::write(&config_path, "not [ valid toml").unwrap();
    let b = LocalDbBackend::open(&dir.path().join("t.db")).unwrap();

    assert_malformed_project_config(b.scan(None).unwrap_err(), &config_path);
}

#[test]
fn scan_rejects_malformed_project_config_for_an_empty_delta() {
    let (dir, cursor) = {
        let (dir, b) = backend();
        let ChangeSet::Snapshot {
            cursor: Some(cursor),
            ..
        } = b.scan(None).unwrap()
        else {
            panic!("scan(None) must return a snapshot cursor");
        };
        (dir, cursor)
    };
    let config_path = dir.path().join("t.toml");
    std::fs::write(&config_path, "not [ valid toml").unwrap();

    let b = LocalDbBackend::open(&dir.path().join("t.db")).unwrap();
    assert_malformed_project_config(b.scan(Some(cursor)).unwrap_err(), &config_path);
}

/// A from-scratch renderer would overwrite the sibling `.toml` wholesale —
/// comments, unmodelled keys, section ordering, all gone — the exact bug
/// `render_project_toml` in `crates/cli/src/project.rs` exists to prevent.
/// Nothing calls `save_project` today, so an honest "I don't do that" beats
/// a lossy implementation with no caller to catch the loss.
#[test]
fn save_project_is_unsupported_rather_than_lossy() {
    let (dir, b) = backend();
    let before = std::fs::read_to_string(dir.path().join("t.toml")).unwrap();

    let cfg = b.load_project().unwrap();
    let err = b.save_project(cfg).unwrap_err();
    assert!(
        matches!(err, BackendError::Unsupported { .. }),
        "save_project must report Unsupported, not silently overwrite: {err:?}"
    );

    let after = std::fs::read_to_string(dir.path().join("t.toml")).unwrap();
    assert_eq!(
        before, after,
        "an Unsupported save_project must not touch the file at all"
    );
}

/// A declared field's type can change — an ordinary edit to `project.toml`.
/// `MarkdownBackend` coerces every field it reads to its *currently*
/// declared type; local-db must do the same, or the stored `kind` from the
/// moment the field was written wins forever and later reads disagree with
/// what the project now says the field is.
#[test]
fn get_coerces_a_field_whose_declared_type_changed_since_it_was_written() {
    let (dir, uid) = {
        let (dir, b) = backend();
        let t = task(1, "typed");
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        (dir, t.uid)
    };

    std::fs::write(
        dir.path().join("t.toml"),
        CONFIG.replace("type = \"int\"", "type = \"str\""),
    )
    .unwrap();

    // A fresh backend instance, the way a fresh `cadet` invocation would
    // open one — the point is that a new process must see the new
    // declaration, not that any one instance is expected to notice a
    // concurrent edit.
    let b2 = LocalDbBackend::open(&dir.path().join("t.db")).unwrap();
    let got = b2.get(uid).unwrap().unwrap();
    assert_eq!(
        got.fields.get("estimate"),
        Some(&FieldValue::Str("3".into())),
        "a field must be coerced to its currently declared type, not the \
         type it happened to be written with"
    );
}

/// A declared field can be removed entirely — the shipped CLI template
/// invites exactly this with a commented-out `[[fields]]` block. Reporting
/// a field the project no longer declares is not just noise: `validate_task`
/// rejects unknown fields, so every future write to every task carrying the
/// stale field would fail, fixable only with `sqlite3`.
#[test]
fn get_drops_a_field_whose_declaration_was_removed() {
    let (dir, uid) = {
        let (dir, b) = backend();
        let t = task(1, "declared");
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        (dir, t.uid)
    };

    let no_fields = CONFIG.split("\n[[fields]]").next().unwrap();
    std::fs::write(dir.path().join("t.toml"), no_fields).unwrap();

    let b2 = LocalDbBackend::open(&dir.path().join("t.db")).unwrap();
    let got = b2.get(uid).unwrap().unwrap();
    assert!(
        got.fields.is_empty(),
        "a field whose declaration was removed must not still be reported: {:?}",
        got.fields
    );
}

/// A declared field can be removed and later restored — an ordinary pair of
/// edits to `project.toml`. `MarkdownBackend::put` only ever emits a
/// *removal* edit for a field that is currently declared, so an undeclared
/// key already sitting in the file is never touched by `splice` — the value
/// survives the declaration's absence, it is only hidden while the
/// declaration is gone. local-db must match that contract: an ordinary
/// read-modify-write of some other attribute, made while the declaration is
/// gone, must not delete the field's stored row.
#[test]
fn an_ordinary_edit_while_a_field_is_undeclared_does_not_delete_it() {
    let (dir, uid) = {
        let (dir, b) = backend();
        let t = task(1, "keeps its fields");
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        (dir, t.uid)
    };

    // The declaration goes away...
    let no_fields = CONFIG.split("\n[[fields]]").next().unwrap();
    std::fs::write(dir.path().join("t.toml"), no_fields).unwrap();

    // ...and an ordinary edit touches something unrelated — the exact
    // get/mutate/put shape `App::update` uses.
    {
        let b2 = LocalDbBackend::open(&dir.path().join("t.db")).unwrap();
        let mut t = b2.get(uid.clone()).unwrap().unwrap();
        assert!(
            t.fields.is_empty(),
            "the field must be hidden while undeclared, not gone yet: {:?}",
            t.fields
        );
        t.title = "renamed while undeclared".into();
        b2.put(t, None, PutOptions::default()).unwrap();
    }

    // ...then the declaration comes back.
    std::fs::write(dir.path().join("t.toml"), CONFIG).unwrap();
    let b3 = LocalDbBackend::open(&dir.path().join("t.db")).unwrap();
    let got = b3.get(uid).unwrap().unwrap();
    assert_eq!(
        got.fields.get("estimate"),
        Some(&FieldValue::Int(3)),
        "an ordinary edit made while a field was undeclared must not delete \
         it — markdown only ever hides an undeclared field, never deletes it"
    );
}

#[test]
fn local_db_deltas_reconstruct_the_snapshot() {
    let (_d, b) = backend();
    conformance::assert_deltas_reconstruct_the_snapshot(&b, task(1, "seed"), true);
}

#[test]
fn a_cursor_below_the_prune_floor_falls_back_to_a_full_snapshot() {
    let (_d, b) = backend();
    let t = task(1, "first");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    b.delete(t.uid.clone(), None).unwrap();

    // Presenting a current cursor prunes tombstones at or below it.
    let ChangeSet::Delta { cursor, .. } = b.scan(Some(Cursor(b"0".to_vec()))).unwrap() else {
        panic!("expected a delta");
    };
    let _ = b.scan(Some(cursor)).unwrap();

    // A cursor from before the prune can no longer be served incrementally.
    match b.scan(Some(Cursor(b"0".to_vec()))).unwrap() {
        ChangeSet::Snapshot { snapshot, .. } => assert!(snapshot.complete),
        ChangeSet::Delta { .. } | ChangeSet::Partial { .. } => {
            panic!("a cursor below the prune floor must fall back to a full snapshot")
        }
    }
}

#[test]
fn a_cursor_above_head_falls_back_without_poisoning_the_floor() {
    let (_d, b) = backend();
    let t = task(1, "first");
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    // Establish a real, legitimately-issued cursor.
    let legitimate = match b.scan(Some(Cursor(b"0".to_vec()))).unwrap() {
        ChangeSet::Delta { cursor, .. } => cursor,
        ChangeSet::Snapshot { .. } | ChangeSet::Partial { .. } => panic!("expected a delta"),
    };

    // A cursor greater than the current head — malformed input, a cursor
    // from a different project's DB, a corrupted `cursors` row — must fall
    // back to a full snapshot rather than being accepted as a valid,
    // if odd, request.
    match b.scan(Some(Cursor(b"999999".to_vec()))).unwrap() {
        ChangeSet::Snapshot { snapshot, .. } => assert!(snapshot.complete),
        ChangeSet::Delta { .. } | ChangeSet::Partial { .. } => {
            panic!("a cursor above the current head must fall back to a full snapshot")
        }
    }

    // Serving that bogus cursor must not have raised the prune floor: the
    // legitimate cursor issued earlier must still be servable as a delta.
    match b.scan(Some(legitimate)).unwrap() {
        ChangeSet::Delta { .. } => {}
        ChangeSet::Snapshot { .. } | ChangeSet::Partial { .. } => panic!(
            "a cursor above head must not poison the prune floor — a \
             legitimately-issued cursor from before it must still work"
        ),
    }
}

#[test]
fn scan_reports_the_uid_as_the_locator() {
    let (_d, b) = backend();
    let t = task(1, "locatable");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    match b.scan(None).unwrap() {
        cadet_core::ChangeSet::Snapshot {
            snapshot, tasks, ..
        } => {
            let o = snapshot
                .observed
                .iter()
                .find(|o| o.uid.as_ref() == Some(&t.uid));
            let o = o.expect("the task must be observed");
            assert_eq!(
                o.path,
                t.uid.as_str(),
                "a DB has no paths; the uid is the locator"
            );
            assert!(tasks.contains_key(t.uid.as_str()));
        }
        cadet_core::ChangeSet::Delta { .. } | cadet_core::ChangeSet::Partial { .. } => {
            panic!("scan(None) must return a Snapshot")
        }
    }
}

#[test]
fn custom_priority_side_table_survives_older_title_edit_and_yields_to_older_priority_edit() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("t.toml");
    std::fs::write(
        &cfg,
        format!(
            "{CONFIG}\n[priorities]\nvalues = [\"max\", \"high\", \"normal\", \"low\"]\ndefault = \"normal\"\n"
        ),
    )
    .unwrap();
    let db_path = dir.path().join("t.db");
    let b = LocalDbBackend::open(&db_path).unwrap();

    let mut t = task(1, "Urgent item");
    t.priority = Priority::from("max");
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let legacy_int: i64 = conn
        .query_row(
            "SELECT priority FROM tasks WHERE uid = ?1",
            [t.uid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        legacy_int, 0,
        "max above high must project to legacy high (0)"
    );

    // Simulate an older Cadet editing title without knowing task_priorities.
    conn.execute(
        "UPDATE tasks SET title = 'Edited by old client', seq = seq + 1 WHERE uid = ?1",
        [t.uid.as_str()],
    )
    .unwrap();
    let after_title = b.get(t.uid.clone()).unwrap().unwrap();
    assert_eq!(after_title.title, "Edited by old client");
    assert_eq!(after_title.priority.as_str(), "max");

    // Simulate an older Cadet changing tasks.priority directly to low (2).
    conn.execute(
        "UPDATE tasks SET priority = 2, seq = seq + 1 WHERE uid = ?1",
        [t.uid.as_str()],
    )
    .unwrap();
    let after_prio = b.get(t.uid.clone()).unwrap().unwrap();
    assert_eq!(after_prio.priority, Priority::Low);
}

#[test]
fn task_parents_round_trip_cleans_up_on_delete_and_survives_older_build_edits() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("t.toml");
    std::fs::write(&cfg, CONFIG).unwrap();
    let db_path = dir.path().join("t.db");
    let b = LocalDbBackend::open(&db_path).unwrap();

    let parent = task(1, "Parent");
    b.put(parent.clone(), None, PutOptions::default()).unwrap();
    let mut child = task(2, "Child");
    child.parent = Some(parent.uid.clone());
    b.put(child.clone(), None, PutOptions::default()).unwrap();

    let loaded = b.get(child.uid.clone()).unwrap().unwrap();
    assert_eq!(loaded.parent, Some(parent.uid.clone()));

    // Simulate an older Cadet editing `tasks` directly without knowing `task_parents`.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE tasks SET title = 'Edited by older build', seq = seq + 1 WHERE uid = ?1",
            [child.uid.as_str()],
        )
        .unwrap();
    }
    let after_old_edit = b.get(child.uid.clone()).unwrap().unwrap();
    assert_eq!(after_old_edit.title, "Edited by older build");
    assert_eq!(after_old_edit.parent, Some(parent.uid.clone()));

    // Clearing parent removes the `task_parents` row.
    let mut unlinked = after_old_edit.clone();
    unlinked.parent = None;
    b.put(
        unlinked,
        Some(cadet_core::revision(&after_old_edit)),
        PutOptions::default(),
    )
    .unwrap();
    assert_eq!(b.get(child.uid.clone()).unwrap().unwrap().parent, None);

    // Setting again then deleting removes the `task_parents` row too.
    let mut relinked = b.get(child.uid.clone()).unwrap().unwrap();
    relinked.parent = Some(parent.uid.clone());
    b.put(relinked.clone(), None, PutOptions::default())
        .unwrap();
    b.delete(child.uid.clone(), None).unwrap();
    drop(b);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM task_parents WHERE uid = ?1",
            [child.uid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);

    // Pre-`task_parents` database opens read-only cleanly with parent = None.
    conn.execute("DROP TABLE task_parents", []).unwrap();
    conn.execute_batch("PRAGMA journal_mode = DELETE;").unwrap();
    drop(conn);
    let place = cadet_backend_local_db::Place::new(
        std::fs::canonicalize(&db_path).unwrap(),
        std::fs::canonicalize(&cfg).unwrap(),
    );
    let ro = LocalDbBackend::open_read_only(&place).unwrap();
    let got_parent = ro.get(parent.uid.clone()).unwrap().unwrap();
    assert_eq!(got_parent.parent, None);
}

#[test]
fn high_water_persists_monotonically_and_rejects_malformed_meta_row() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let place = cadet_backend_local_db::Place::new(root.join("t.db"), root.join("t.toml"));
    std::fs::write(&place.config, CONFIG).unwrap();
    let b = LocalDbBackend::initialize(&place).unwrap();

    assert_eq!(b.persisted_high_water().unwrap(), None);
    b.persist_high_water(0).unwrap();
    assert_eq!(b.persisted_high_water().unwrap(), None);

    b.persist_high_water(5).unwrap();
    assert_eq!(b.persisted_high_water().unwrap(), Some(5));
    b.persist_high_water(3).unwrap();
    assert_eq!(b.persisted_high_water().unwrap(), Some(5));
    b.persist_high_water(8).unwrap();
    assert_eq!(b.persisted_high_water().unwrap(), Some(8));

    let foreign = Task {
        key: TaskKey::new("OTHER", 99),
        ..task(99, "Foreign")
    };
    b.put(foreign.clone(), None, PutOptions::default()).unwrap();
    b.delete(foreign.uid, None).unwrap();
    assert_eq!(b.persisted_high_water().unwrap(), Some(8));

    let own = task(12, "Own");
    b.put(own.clone(), None, PutOptions::default()).unwrap();
    b.delete(own.uid, None).unwrap();
    assert_eq!(b.persisted_high_water().unwrap(), Some(8));

    let conn = rusqlite::Connection::open(&place.store).unwrap();
    conn.execute("UPDATE meta SET v = 'corrupt' WHERE k = 'high_water'", [])
        .unwrap();
    let db_str = place.store.display().to_string();
    assert!(matches!(
        b.persisted_high_water(),
        Err(BackendError::MalformedHighWater { ref path, .. }) if path == &db_str
    ));
    assert!(matches!(
        b.persist_high_water(0),
        Err(BackendError::MalformedHighWater { ref path, .. }) if path == &db_str
    ));
    assert!(matches!(
        b.reserve_next_key_number(0),
        Err(BackendError::MalformedHighWater { ref path, .. }) if path == &db_str
    ));

    conn.execute("UPDATE meta SET v = X'00FF' WHERE k = 'high_water'", [])
        .unwrap();
    assert!(matches!(
        b.persisted_high_water(),
        Err(BackendError::MalformedHighWater { ref path, .. }) if path == &db_str
    ));
}

#[test]
fn read_only_local_db_reads_high_water_and_refuses_mutating_persist() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let place = cadet_backend_local_db::Place::new(root.join("t.db"), root.join("t.toml"));
    std::fs::write(&place.config, CONFIG).unwrap();
    let rw = LocalDbBackend::initialize(&place).unwrap();
    rw.persist_high_water(4).unwrap();
    drop(rw);

    let ro = LocalDbBackend::open_read_only(&place).unwrap();
    assert_eq!(ro.persisted_high_water().unwrap(), Some(4));
    ro.persist_high_water(0).unwrap();
    ro.persist_high_water(4).unwrap();
    let db_str = place.store.display().to_string();
    assert!(matches!(
        ro.persist_high_water(5),
        Err(BackendError::Io(ref msg)) if msg.contains(&db_str)
    ));
    assert!(matches!(
        ro.reserve_next_key_number(0),
        Err(BackendError::Io(ref msg)) if msg.contains(&db_str)
    ));
}

#[test]
fn reserve_next_key_number_accounts_for_existing_tasks_transfers_and_exhaustion() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let place = cadet_backend_local_db::Place::new(root.join("t.db"), root.join("t.toml"));
    std::fs::write(&place.config, CONFIG).unwrap();
    let b = LocalDbBackend::initialize(&place).unwrap();

    b.put(task(7, "Existing"), None, PutOptions::default())
        .unwrap();
    b.record_transfer(cadet_core::TransferRecord {
        from_key: TaskKey::new("T", 9),
        uid: TaskUid::generate(),
        to_project: "other".into(),
        to_key: TaskKey::new("O", 1),
        transferred_at: jiff::Timestamp::UNIX_EPOCH,
    })
    .unwrap();
    assert_eq!(b.persisted_high_water().unwrap(), None);

    assert_eq!(b.reserve_next_key_number(0).unwrap(), Some(10));
    assert_eq!(b.persisted_high_water().unwrap(), Some(10));
    assert_eq!(b.reserve_next_key_number(15).unwrap(), Some(16));
    assert_eq!(b.persisted_high_water().unwrap(), Some(16));
    assert!(matches!(
        b.reserve_next_key_number(u32::MAX),
        Err(BackendError::KeySpaceExhausted)
    ));
    assert_eq!(b.persisted_high_water().unwrap(), Some(16));
}

#[test]
fn concurrent_reserve_next_key_number_across_handles_is_strictly_unique() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let place = cadet_backend_local_db::Place::new(root.join("t.db"), root.join("t.toml"));
    std::fs::write(&place.config, CONFIG).unwrap();
    drop(LocalDbBackend::initialize(&place).unwrap());

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
    let backends: Vec<_> = (0..6)
        .map(|_| LocalDbBackend::open_existing(&place).unwrap())
        .collect();
    let mut handles = Vec::new();
    for b in backends {
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            (0..5)
                .map(|_| b.reserve_next_key_number(0).unwrap().unwrap())
                .collect::<Vec<_>>()
        }));
    }

    let mut all: Vec<u32> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    all.sort();
    assert_eq!(all, (1..=30).collect::<Vec<_>>());
    let b = LocalDbBackend::open_existing(&place).unwrap();
    assert_eq!(b.persisted_high_water().unwrap(), Some(30));
}
