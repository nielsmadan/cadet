use cadet_app::App;
use cadet_backend_local_db::{LocalDbBackend, Place};
use cadet_core::{Backend, ChangeSet, Cursor, PutOptions, TaskKey, TaskUid, TransferRecord};
use cadet_store_sqlite::SqliteIndex;
use rusqlite::Connection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

struct Project {
    dir: tempfile::TempDir,
    place: Place,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let place = Place::new(root.join("work.db"), root.join("work.toml"));
        std::fs::write(
            &place.config,
            concat!(
                "[project]\nid = 'work'\nprefix = 'W'\n",
                "[workflow]\nstates = ['todo', 'done']\ninitial = 'todo'\nterminal = ['done']\n",
            ),
        )
        .unwrap();
        LocalDbBackend::initialize(&place).unwrap();
        Self { dir, place }
    }

    fn index_path(&self) -> PathBuf {
        self.dir.path().join("index.db")
    }

    fn open(&self) -> App {
        App::new(
            Box::new(LocalDbBackend::open_existing(&self.place).unwrap()),
            SqliteIndex::open(&self.index_path()).unwrap(),
            None,
            "work".into(),
        )
    }

    fn backup(&self, n: usize) -> PathBuf {
        let path = self.dir.path().join(format!("backup-{n}.db"));
        let conn = Connection::open(&self.place.store).unwrap();
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        path
    }

    fn restore(&self, backup: &Path) {
        let next = self.dir.path().join("restored.db");
        std::fs::copy(backup, &next).unwrap();
        std::fs::rename(next, &self.place.store).unwrap();
    }

    fn stored(&self) -> (i64, BTreeMap<u32, (String, String)>) {
        let conn = Connection::open(&self.place.store).unwrap();
        let sequence = conn
            .query_row(
                "SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'change_seq'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mut query = conn
            .prepare("SELECT key_num, title, state FROM tasks")
            .unwrap();
        let tasks = query
            .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        (sequence, tasks)
    }
}

#[test]
fn restored_history_with_the_same_sequence_replaces_the_index() {
    let project = Project::new();
    let a = project.open().add("a").unwrap();
    let b = project.open().add("b").unwrap();
    let before_done = project.backup(0);
    project.open().set_state(&a.key, "done").unwrap();
    let after_done = project.backup(1);

    project.restore(&before_done);
    let app = project.open();
    app.reconcile(0).unwrap();
    assert_eq!(app.list(true).unwrap()[0].state, "todo");
    let c = app.add("c").unwrap();
    assert_eq!(c.key.number, 3);
    drop(app);
    project.restore(&after_done);

    let app = project.open();
    let changes = app.reconcile(0).unwrap();
    assert_eq!(changes.deleted, 1);
    let mut listed: Vec<_> = app
        .reconciled_tasks()
        .unwrap()
        .into_iter()
        .map(|task| (task.key, task.state))
        .collect();
    listed.sort();
    assert_eq!(listed, [(a.key, "done".into()), (b.key, "todo".into())]);
    assert_eq!(app.add("next").unwrap().key.number, 4);
}

#[test]
fn unchanged_local_db_reconcile_reads_while_the_index_has_a_writer() {
    let project = Project::new();
    let task = project.open().add("already indexed").unwrap();
    let warm = project.open();
    warm.reconcile(0).unwrap();
    assert_eq!(warm.list(true).unwrap()[0].key, task.key);
    drop(warm);

    let writer = Connection::open(project.index_path()).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let reader = project.open();
    reader.reconcile(0).unwrap();
    let listed = reader.list(true).unwrap();
    assert_eq!(listed[0].title, "already indexed");
    writer.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn older_index_writes_invalidate_the_current_snapshot_cursor() {
    let project = Project::new();
    project.open().add("task in the project").unwrap();
    project.open().reconcile(0).unwrap();
    let backup = project.backup(0);
    let index = Connection::open(project.index_path()).unwrap();
    let cursor: Vec<u8> = index
        .query_row(
            "SELECT cursor FROM cursors WHERE project = 'work'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(Cursor(cursor).is_snapshot_digest());
    index
        .execute("DELETE FROM tasks WHERE project = 'work'", [])
        .unwrap();
    drop(index);
    project.restore(&backup);

    let app = project.open();
    app.reconcile(0).unwrap();
    let tasks = app.list(true).unwrap();
    assert_eq!(tasks[0].title, "task in the project");
}

#[test]
fn restored_tags_are_visible_when_the_task_rows_match() {
    let project = Project::new();
    let mut task = project.open().add("tagged").unwrap();
    let original = project.backup(0);
    task.tags = vec!["restored".into()];
    LocalDbBackend::open_existing(&project.place)
        .unwrap()
        .put(task.clone(), None, PutOptions::default())
        .unwrap();
    let restored = project.backup(1);

    project.restore(&original);
    task.tags = vec!["fork".into()];
    LocalDbBackend::open_existing(&project.place)
        .unwrap()
        .put(task, None, PutOptions::default())
        .unwrap();
    let app = project.open();
    app.reconcile(0).unwrap();
    assert_eq!(app.list(true).unwrap()[0].tags, ["fork"]);
    drop(app);

    project.restore(&restored);
    let app = project.open();
    app.reconcile(0).unwrap();
    assert_eq!(app.list(true).unwrap()[0].tags, ["restored"]);
}

#[test]
fn a_local_snapshot_keeps_a_resident_key_when_an_older_row_claims_it() {
    for full in [false, true] {
        let project = Project::new();
        let resident = project.open().add("resident").unwrap();
        project.open().reconcile(0).unwrap();
        if full {
            SqliteIndex::open(&project.index_path())
                .unwrap()
                .bump_high_water("work", u32::MAX)
                .unwrap();
        }
        let mut arrival = resident.clone();
        arrival.uid = TaskUid::parse("01ARZ3NDEKTSV4RRFFQ69G5FA4").unwrap();
        arrival.created = jiff::Timestamp::UNIX_EPOCH;
        arrival.title = "arrival".into();
        let raw = LocalDbBackend::open_existing(&project.place).unwrap();
        raw.put(arrival.clone(), None, PutOptions::default())
            .unwrap();

        let app = project.open();
        app.reconcile(0).unwrap();
        let actual: BTreeMap<_, _> = app
            .reconciled_tasks()
            .unwrap()
            .into_iter()
            .map(|task| (task.key.number, task.uid))
            .collect();
        let mut expected = BTreeMap::from([(1, resident.uid)]);
        if !full {
            expected.insert(2, arrival.uid);
        }
        assert_eq!(actual, expected);
    }
}

#[test]
fn a_restored_forwarding_key_stays_reserved_after_the_next_restore() {
    let project = Project::new();
    project.open().reconcile(0).unwrap();
    let before = project.backup(0);
    let db = LocalDbBackend::open_existing(&project.place).unwrap();
    db.record_transfer(TransferRecord {
        from_key: TaskKey::new("W", 6),
        uid: TaskUid::generate(),
        to_project: "other".into(),
        to_key: TaskKey::new("O", 2),
        transferred_at: jiff::Timestamp::UNIX_EPOCH,
    })
    .unwrap();
    drop(db);

    project.open().reconcile(0).unwrap();
    project.restore(&before);
    assert_eq!(project.open().add("after restore").unwrap().key.number, 7);
}

#[test]
fn numeric_readers_get_a_snapshot_after_new_reconciliation_prunes_deletions() {
    let project = Project::new();
    let task = project.open().add("removed").unwrap();
    project.open().reconcile(0).unwrap();
    let raw = LocalDbBackend::open_existing(&project.place).unwrap();
    raw.delete(task.uid, None).unwrap();
    project.open().reconcile(0).unwrap();

    let scan = raw.scan(Some(Cursor(b"1".to_vec()))).unwrap();
    let ChangeSet::Snapshot { tasks, cursor, .. } = scan else {
        panic!("a numeric reader below the prune floor needs a snapshot");
    };
    assert_eq!(tasks.len(), 0);
    assert_eq!(cursor, Some(Cursor(b"2".to_vec())));
}

#[test]
fn random_writes_backups_and_restores_keep_the_list_and_key_history() {
    let project = Project::new();
    let mut tasks = BTreeMap::<u32, (String, String)>::new();
    let mut issued = BTreeSet::new();
    let mut backups = Vec::new();
    let mut sequence = 0;
    let mut seed = 92u64;
    let mut saw_equal_history = false;
    let mut saw_ahead_history = false;
    for step in 0..180 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let sample = (seed >> 32) as usize;
        match sample % 10 {
            0 | 1 => backups.push((project.backup(step), tasks.clone(), sequence)),
            2 | 3 if !backups.is_empty() => {
                let (backup, saved, saved_seq) = &backups[(sample / 10) % backups.len()];
                saw_equal_history |= saved != &tasks && *saved_seq == sequence;
                saw_ahead_history |= saved != &tasks && *saved_seq > sequence;
                project.restore(backup);
                tasks = saved.clone();
                sequence = *saved_seq;
            }
            4 | 5 if !tasks.is_empty() => {
                let key = *tasks.keys().nth((sample / 10) % tasks.len()).unwrap();
                if sample % 10 == 4 {
                    let state = &mut tasks.get_mut(&key).unwrap().1;
                    *state = if state == "todo" { "done" } else { "todo" }.into();
                    project
                        .open()
                        .set_state(&TaskKey::new("W", key), state)
                        .unwrap();
                } else {
                    project.open().delete(&TaskKey::new("W", key)).unwrap();
                    tasks.remove(&key);
                }
                sequence += 1;
            }
            6 => {}
            _ => {
                let title = format!("task at step {step}");
                let task = project.open().add(&title).unwrap();
                assert!(
                    issued.insert(task.key.number),
                    "reused {} at step {step}",
                    task.key
                );
                tasks.insert(task.key.number, (title, "todo".into()));
                sequence += 1;
            }
        }
        let reader = project.open();
        reader.reconcile(0).unwrap();
        let listed: BTreeMap<_, _> = reader
            .list(true)
            .unwrap()
            .into_iter()
            .map(|task| (task.key.number, (task.title, task.state)))
            .collect();
        let (stored_sequence, stored) = project.stored();
        assert_eq!(stored_sequence, sequence, "change number at step {step}");
        assert_eq!(stored, tasks, "writes at step {step}");
        assert_eq!(listed, stored, "read at step {step}");
    }
    assert!(saw_equal_history && saw_ahead_history);
}

impl Project {
    fn remove_index(&self) {
        for suffix in ["", "-wal", "-shm"] {
            let path = self.dir.path().join(format!("index.db{suffix}"));
            if path.exists() {
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    fn meta_high_water(&self) -> Option<String> {
        let conn = Connection::open(&self.place.store).unwrap();
        conn.query_row("SELECT v FROM meta WHERE k = 'high_water'", [], |row| {
            row.get(0)
        })
        .ok()
    }
}

#[test]
fn deleting_highest_key_and_rebuilding_index_mints_fresh_key() {
    let project = Project::new();
    for title in ["one", "two", "three"] {
        project.open().add(title).unwrap();
    }
    project.open().delete(&TaskKey::new("W", 3)).unwrap();
    assert_eq!(project.meta_high_water().as_deref(), Some("3"));

    project.remove_index();
    let app = project.open();
    app.reconcile(0).unwrap();
    let keys: Vec<_> = app
        .list(true)
        .unwrap()
        .into_iter()
        .map(|t| t.key.to_string())
        .collect();
    assert_eq!(keys, ["W-1", "W-2"]);

    let next = app.add("four").unwrap();
    assert_eq!(next.key, TaskKey::new("W", 4));
    assert_eq!(project.meta_high_water().as_deref(), Some("4"));
}

#[test]
fn pre_fix_local_db_delete_and_high_index_mark_survive_rebuild() {
    let project = Project::new();
    for title in ["one", "two", "three"] {
        project.open().add(title).unwrap();
    }
    {
        let conn = Connection::open(&project.place.store).unwrap();
        conn.execute("DELETE FROM meta WHERE k = 'high_water'", [])
            .unwrap();
    }
    assert_eq!(project.meta_high_water(), None);

    project.open().delete(&TaskKey::new("W", 3)).unwrap();
    assert_eq!(project.meta_high_water().as_deref(), Some("3"));
    project.remove_index();
    assert_eq!(
        project.open().add("four").unwrap().key,
        TaskKey::new("W", 4)
    );

    project.open().reconcile(0).unwrap();
    {
        let conn = Connection::open(&project.place.store).unwrap();
        conn.execute("DELETE FROM meta WHERE k = 'high_water'", [])
            .unwrap();
    }
    SqliteIndex::open(&project.index_path())
        .unwrap()
        .bump_high_water("work", 42)
        .unwrap();
    project.open().reconcile(0).unwrap();
    assert_eq!(project.meta_high_water().as_deref(), Some("42"));

    project.remove_index();
    assert_eq!(
        project.open().add("after mark").unwrap().key,
        TaskKey::new("W", 43)
    );
}

#[test]
fn empty_local_db_and_steady_state_reads_do_not_write_high_water() {
    let project = Project::new();
    let observer = Connection::open(&project.place.store).unwrap();
    let v0: i64 = observer
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .unwrap();
    project.open().reconcile(0).unwrap();
    assert_eq!(project.meta_high_water(), None);
    let v1: i64 = observer
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(v1, v0);

    project.open().add("first").unwrap();
    project.open().reconcile(0).unwrap();
    let v2: i64 = observer
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .unwrap();
    let seq_before = project.stored().0;

    project.open().reconcile(0).unwrap();
    let v3: i64 = observer
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(v3, v2);
    assert_eq!(project.stored().0, seq_before);
}

#[test]
fn backup_restore_carries_index_high_water_into_restored_db_across_rebuild() {
    let project = Project::new();
    for title in ["one", "two", "three"] {
        project.open().add(title).unwrap();
    }
    let backup = project.backup(0);
    for title in ["four", "five"] {
        project.open().add(title).unwrap();
    }

    project.restore(&backup);
    assert_eq!(project.meta_high_water().as_deref(), Some("3"));
    project.open().reconcile(0).unwrap();
    assert_eq!(project.meta_high_water().as_deref(), Some("5"));

    project.remove_index();
    assert_eq!(project.open().add("six").unwrap().key, TaskKey::new("W", 6));
}

#[test]
fn renumbering_in_local_db_respects_persisted_high_water_after_rebuild() {
    let project = Project::new();
    let first = project.open().add("one").unwrap();
    project.open().add("two").unwrap();
    project.open().add("three").unwrap();
    project.open().delete(&TaskKey::new("W", 3)).unwrap();

    let mut collider = first.clone();
    collider.uid = TaskUid::generate();
    collider.title = "collider".into();
    collider.created = jiff::Timestamp::from_second(first.created.as_second() + 10).unwrap();
    LocalDbBackend::open_existing(&project.place)
        .unwrap()
        .put(collider.clone(), None, PutOptions::default())
        .unwrap();

    project.remove_index();
    let app = project.open();
    let report = app.reconcile(0).unwrap();
    assert_eq!(report.renumbered, 1);
    let reassigned = app.get_by_key(&TaskKey::new("W", 4)).unwrap();
    assert_eq!(reassigned.uid, collider.uid);
    assert_eq!(project.meta_high_water().as_deref(), Some("4"));
}

#[test]
fn concurrent_local_db_apps_with_separate_indexes_allocate_distinct_keys() {
    let project = Project::new();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|worker| {
            let backend = LocalDbBackend::open_existing(&project.place).unwrap();
            let index =
                SqliteIndex::open(&project.dir.path().join(format!("index-{worker}.db"))).unwrap();
            (worker, backend, index)
        })
        .collect();
    let mut handles = Vec::new();
    for (worker, backend, index) in workers {
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let app = App::new(Box::new(backend), index, None, "work".into());
            (0..5)
                .map(|i| app.add(&format!("w{worker}-{i}")).unwrap().key.number)
                .collect::<Vec<_>>()
        }));
    }

    let mut numbers: Vec<u32> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    numbers.sort();
    assert_eq!(numbers, (1..=20).collect::<Vec<_>>());
    assert_eq!(project.meta_high_water().as_deref(), Some("20"));
}
