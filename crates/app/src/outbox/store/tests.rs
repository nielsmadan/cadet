use super::*;
use cadet_core::{Priority, Task};
use jiff::Timestamp;
use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

fn project() -> OutboxProject {
    OutboxProject::new("source", "https://example.test", "work").unwrap()
}

#[cfg(unix)]
#[test]
fn a_forked_child_cannot_keep_a_finished_sender_locked() {
    let home = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(home.path()).unwrap();
    let project = project();
    let lock = outbox.lock_project(&project).unwrap().unwrap();
    let inherited = lock.0.try_clone().unwrap();
    assert!(outbox.lock_project(&project).unwrap().is_none());
    drop(lock);
    assert!(outbox.lock_project(&project).unwrap().is_some());
    drop(inherited);
}

fn change() -> TaskChange {
    TaskChange::create(Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("TASK", 0),
        title: "a saved draft".into(),
        state: "todo".into(),
        created: Timestamp::UNIX_EPOCH,
        updated: Timestamp::UNIX_EPOCH,
        due: None,
        priority: Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: BTreeMap::new(),
        body: String::new(),
    })
}

#[test]
fn withdrawing_a_change_prevents_a_sender_with_an_earlier_snapshot_from_sending() {
    let home = tempfile::tempdir().unwrap();
    let queue = Outbox::open(home.path()).unwrap();
    let worker = Outbox::open(home.path()).unwrap();
    let project = project();
    let id = queue.enqueue(&project, change()).unwrap();
    let first = project_entries(&worker.db, &project).unwrap().remove(0);
    let attempt = Attempt {
        sent: first.change.clone(),
        expected: None,
        set: BTreeSet::new(),
        normalize_due_spelling: false,
        conflict: None,
        unsent_force: None,
    };
    assert!(queue.waiting_changes().unwrap()[0].can_take_back);
    queue.take_back(&id).unwrap();
    assert!(!worker.begin_send(&first, &attempt).unwrap());

    let next = queue.enqueue(&project, change()).unwrap();
    let next_entry = project_entries(&worker.db, &project).unwrap().remove(0);
    let attempt = Attempt {
        sent: next_entry.change.clone(),
        ..attempt
    };
    assert!(worker.begin_send(&next_entry, &attempt).unwrap());
    assert!(!queue.waiting_changes().unwrap()[0].can_take_back);
    assert_eq!(
        queue.take_back(&next).unwrap_err().to_string(),
        "this change may already have reached the server"
    );
    assert_eq!(queue.waiting_changes().unwrap()[0].id, next);
}

#[test]
fn try_now_ends_only_the_selected_projects_pauses() {
    let home = tempfile::tempdir().unwrap();
    let queue = Outbox::open(home.path()).unwrap();
    let work = project();
    let other = OutboxProject::new("source", "https://example.test", "other").unwrap();
    for project in [&work, &other] {
        queue.enqueue(project, change()).unwrap();
        let entry = project_entries(&queue.db, project).unwrap().remove(0);
        queue.retry(&entry, 0).unwrap();
        queue.retry_project(project, 0).unwrap();
    }

    queue.try_now(&work).unwrap();
    assert_eq!(queue.project_retry_at(&work).unwrap(), Some(0));
    assert_eq!(project_entries(&queue.db, &work).unwrap()[0].retry_ms, None);
    assert_eq!(queue.project_retry_at(&other).unwrap(), Some(1000));
    assert_eq!(
        project_entries(&queue.db, &other).unwrap()[0].retry_ms,
        Some(1000)
    );
}

#[test]
fn queued_write_support_survives_reopening_a_version_one_outbox() {
    let home = tempfile::tempdir().unwrap();
    let project = project();
    let queue = Outbox::open(home.path()).unwrap();
    queue
        .db
        .execute("DROP TABLE project_capabilities", [])
        .unwrap();
    let saved = queue.enqueue(&project, change()).unwrap();
    drop(queue);

    let queue = Outbox::open(home.path()).unwrap();
    assert_eq!(queue.queued_writes_supported(&project).unwrap(), None);
    queue.record_queued_write_support(&project, false).unwrap();
    queue.record_queued_write_support(&project, true).unwrap();
    drop(queue);

    let queue = Outbox::open(home.path()).unwrap();
    assert_eq!(queue.queued_writes_supported(&project).unwrap(), Some(true));
    assert_eq!(queue.waiting_changes().unwrap()[0].id, saved);
    assert_eq!(
        queue
            .db
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn outbox_transaction_child() {
    let Some(home) = std::env::var_os("CADET_OUTBOX_TRANSACTION_HOME") else {
        return;
    };
    let home = Path::new(&home);
    let outbox = Outbox::open(home).unwrap();
    let (id, uncommitted) = if std::env::var_os("CADET_OUTBOX_TRANSACTION_COMMIT").is_some() {
        (outbox.enqueue(&project(), change()).unwrap(), None)
    } else {
        let tx = transaction(&outbox.db).unwrap();
        let id = insert(&tx, &project(), &change(), false).unwrap();
        (id, Some(tx))
    };
    fs::write(home.join(id.as_str()), b"ready").unwrap();
    let (parent, stopped) = mpsc::channel::<()>();
    let _ = stopped.recv_timeout(Duration::from_secs(8));
    drop((parent, uncommitted));
}

#[test]
fn only_a_committed_save_survives_killing_the_writer() {
    for committed in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "outbox::store::tests::outbox_transaction_child",
                "--test-threads=4",
            ])
            .env("CADET_OUTBOX_TRANSACTION_HOME", home.path())
            .env_remove("CADET_OUTBOX_TRANSACTION_COMMIT")
            .stdin(Stdio::null());
        if committed {
            command.env("CADET_OUTBOX_TRANSACTION_COMMIT", "1");
        }
        let mut child = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        let ready = loop {
            let marker = fs::read_dir(home.path())
                .unwrap()
                .filter_map(Result::ok)
                .find_map(|file| TaskUid::parse(&file.file_name().to_string_lossy()));
            if marker.is_some() || Instant::now() >= deadline {
                break marker;
            }
            thread::park_timeout(Duration::from_millis(5));
        };
        let killed = child.kill();
        let status = child.wait().unwrap();
        killed.unwrap();
        assert!(!status.success());
        let id = ChangeId(ready.expect("writer reached the transaction boundary"));
        let outbox = Outbox::open(home.path()).unwrap();
        let results = project_entries(&outbox.db, &project()).unwrap();
        let saved: Vec<_> = results
            .iter()
            .map(|entry| (&entry.id, entry.change.task().title.as_str()))
            .collect();
        let expected = if committed {
            vec![(&id, "a saved draft")]
        } else {
            Vec::new()
        };
        assert_eq!(saved, expected);
    }
}

#[test]
fn an_unreadable_or_newer_outbox_is_preserved() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("outbox/changes.sqlite3");
    let outbox = Outbox::open(home.path()).unwrap();
    outbox.enqueue(&project(), change()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(db.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        for file in [db.clone(), db.with_file_name("changes.sqlite3-wal")] {
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    outbox.db.pragma_update(None, "user_version", 17).unwrap();
    drop(outbox);
    assert!(matches!(
        Outbox::open(home.path()),
        Err(OutboxError::Version { version: 17, .. })
    ));
    let conn = Connection::open(&db).unwrap();
    let changes: u32 = conn
        .query_row("SELECT COUNT(*) FROM changes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(changes, 1);
    drop(conn);

    let corrupt = b"contents of a damaged database";
    fs::write(&db, corrupt).unwrap();
    assert!(matches!(
        Outbox::open(home.path()),
        Err(OutboxError::Located { path, source }) if path == db && matches!(*source, OutboxError::Sqlite(_))
    ));
    assert_eq!(fs::read(db).unwrap(), corrupt);
}

#[test]
fn edit_options_defaults_require_terminal_and_preserves_it_only_for_state_changes() {
    let legacy: crate::outbox::EditOptions =
        serde_json::from_str(r#"{"operation":"edit","allow_open_sub_tasks":false}"#).unwrap();
    assert!(!legacy.require_terminal);

    let mut base = change().task().clone();
    base.key = TaskKey::new("TASK", 1);
    let mut completed = base.clone();
    completed.state = "shipped".into();
    completed.title = "renamed".into();
    let edit = TaskChange::edit(
        base.clone(),
        completed,
        crate::outbox::EditOptions {
            require_terminal: true,
            ..Default::default()
        },
    );
    let only_title = edit.restrict(&BTreeSet::from([TaskField::Title]));
    assert!(!only_title.options.require_terminal);
    let with_state = edit.restrict(&BTreeSet::from([TaskField::State]));
    assert!(with_state.options.require_terminal);

    let mut later_after = base.clone();
    later_after.state = "wontfix".into();
    let superseded = edit.after_superseding_edit(&TaskChange::edit(
        base,
        later_after,
        crate::outbox::EditOptions::default(),
    ));
    assert!(!superseded.options.require_terminal);
}
