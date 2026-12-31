use cadet_core::{FieldValue, Priority, Task, TaskKey, TaskUid, revision};
use cadet_server::storage::sqlite::SqliteStorage;
use cadet_server::storage::{ScanResult, Storage, StorageError, WriteIntent};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

fn config_with_fields(id: &str, prefix: &str, states: &[&str], fields: &str) -> String {
    let states_toml = states
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let initial = states[0];
    let terminal = states[states.len() - 1];
    format!(
        "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n\
         [tasks]\nmatch = \"frontmatter\"\n\n\
         [workflow]\nstates = [{states_toml}]\ninitial = \"{initial}\"\nterminal = [\"{terminal}\"]\n\n\
         {fields}"
    )
}

fn base_config(id: &str) -> String {
    config_with_fields(
        id,
        "WRK",
        &["todo", "doing", "done"],
        "[[fields]]\nname = \"count\"\ntype = \"int\"\n\n\
         [[fields]]\nname = \"score\"\ntype = \"float\"\n\n\
         [[fields]]\nname = \"flag\"\ntype = \"bool\"\n\n\
         [[fields]]\nname = \"when\"\ntype = \"date\"\n\n\
         [[fields]]\nname = \"label\"\ntype = \"string\"\n\n\
         [[fields]]\nname = \"items\"\ntype = \"list<string>\"\n",
    )
}

fn sample_task(key_num: u32, title: &str) -> Task {
    Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("WRK", key_num),
        title: title.into(),
        state: "todo".into(),
        created: "2026-01-02T03:04:05.123456Z".parse().unwrap(),
        updated: "2026-01-03T04:05:06.654321Z".parse().unwrap(),
        due: Some("2026-8-10".into()),
        priority: Priority::High,
        tags: vec!["a,b".into(), " quoted ".into(), "#hash".into()],
        renumbered_from: Some(TaskKey::new("OLD", key_num + 10)),
        possible_duplicate_of: Some(TaskUid::generate()),
        depends_on: vec![TaskUid::generate().as_str().into(), "legacy-ref".into()],
        parent: None,
        fields: BTreeMap::new(),
        body: "---\ntitle: fake\n---\nbody\tline\n".into(),
    }
}

async fn assert_contract_health_check(s: &dyn Storage) {
    s.health_check().await.unwrap();
}

async fn assert_contract_projects_and_config_cas(s: &dyn Storage) {
    assert!(s.list_projects().await.unwrap().is_empty());
    assert!(s.get_project("missing").await.unwrap().is_none());

    let bad_id = s
        .create_project("../bad".into(), base_config("../bad"))
        .await
        .unwrap_err();
    assert!(matches!(bad_id, StorageError::BadRequest(_)), "{bad_id:?}");

    let bad_toml = s
        .create_project("work".into(), "not toml {{{".into())
        .await
        .unwrap_err();
    assert!(
        matches!(bad_toml, StorageError::BadRequest(_)),
        "{bad_toml:?}"
    );

    let mismatch = s
        .create_project("work".into(), base_config("other"))
        .await
        .unwrap_err();
    assert!(
        matches!(mismatch, StorageError::BadRequest(_)),
        "{mismatch:?}"
    );

    let p_b = s
        .create_project("beta".into(), base_config("beta"))
        .await
        .unwrap();
    let p_a = s
        .create_project("alpha".into(), base_config("alpha"))
        .await
        .unwrap();
    assert_eq!(p_a.config_version, 1);
    assert_eq!(p_a.change_seq, 0);

    let dup = s
        .create_project("alpha".into(), base_config("alpha"))
        .await
        .unwrap_err();
    assert!(matches!(dup, StorageError::Conflict(_)), "{dup:?}");

    let list = s.list_projects().await.unwrap();
    assert_eq!(list, vec![p_a.clone(), p_b]);
    assert_eq!(s.get_project("alpha").await.unwrap(), Some(p_a));

    let mut t = sample_task(1, "active");
    t.state = "doing".into();
    t.fields.insert("count".into(), FieldValue::Int(42));
    s.put_task("alpha", t.clone(), None, WriteIntent::default())
        .await
        .unwrap();

    let ScanResult::Snapshot {
        cursor: old_cursor, ..
    } = s.scan("alpha", None).await.unwrap()
    else {
        panic!("expected snapshot");
    };

    let stale = s
        .save_project_config("alpha", base_config("alpha"), Some(99))
        .await
        .unwrap_err();
    assert!(matches!(stale, StorageError::RevisionMismatch), "{stale:?}");

    let drop_state = s
        .save_project_config(
            "alpha",
            config_with_fields("alpha", "WRK", &["todo", "done"], ""),
            Some(1),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(drop_state, StorageError::Conflict(_)),
        "{drop_state:?}"
    );

    let coerced_cfg = config_with_fields(
        "alpha",
        "WRK",
        &["todo", "doing", "done"],
        "[[fields]]\nname = \"count\"\ntype = \"string\"\n",
    );
    let updated_proj = s
        .save_project_config("alpha", coerced_cfg.clone(), Some(1))
        .await
        .unwrap();
    assert_eq!(updated_proj.config_version, 2);
    assert_eq!(updated_proj.change_seq, 2);
    assert_eq!(updated_proj.config_toml, coerced_cfg);

    let ScanResult::Snapshot { tasks, cursor, .. } =
        s.scan("alpha", Some(&old_cursor)).await.unwrap()
    else {
        panic!("config edit must raise prune_floor and force a snapshot");
    };
    assert_ne!(cursor, old_cursor);
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].fields.get("count"),
        Some(&FieldValue::Str("42".into()))
    );

    let missing_save = s
        .save_project_config("missing", base_config("missing"), None)
        .await
        .unwrap_err();
    assert!(
        matches!(missing_save, StorageError::ProjectNotFound(_)),
        "{missing_save:?}"
    );

    let bad_save_toml = s
        .save_project_config("alpha", "not toml {{{".into(), Some(2))
        .await
        .unwrap_err();
    assert!(
        matches!(bad_save_toml, StorageError::BadRequest(_)),
        "{bad_save_toml:?}"
    );

    let bad_save_id = s
        .save_project_config("alpha", base_config("beta"), Some(2))
        .await
        .unwrap_err();
    assert!(
        matches!(bad_save_id, StorageError::BadRequest(_)),
        "{bad_save_id:?}"
    );

    let drop_unused_state_cfg = config_with_fields("alpha", "WRK", &["doing", "done"], "");
    let unconditional = s
        .save_project_config("alpha", drop_unused_state_cfg.clone(), None)
        .await
        .unwrap();
    assert_eq!(unconditional.config_version, 3);
    assert_eq!(unconditional.config_toml, drop_unused_state_cfg);
}

async fn assert_contract_task_crud_and_undeclared_fields(s: &dyn Storage) {
    s.create_project("crud".into(), base_config("crud"))
        .await
        .unwrap();

    let mut task = sample_task(1, r#"- "Ship: v2" #1 -- [now]"#);
    task.fields.insert("count".into(), FieldValue::Int(-7));
    task.fields.insert("score".into(), FieldValue::Float(3.5));
    task.fields.insert("flag".into(), FieldValue::Bool(true));
    task.fields
        .insert("when".into(), FieldValue::Date("2026-12-22".into()));
    task.fields
        .insert("label".into(), FieldValue::Str("a\nb".into()));
    task.fields.insert(
        "items".into(),
        FieldValue::List(vec!["".into(), "x,y".into()]),
    );

    let (rev, seq1) = s
        .put_task("crud", task.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    assert_eq!(seq1.seq, 1);
    assert_eq!(rev, revision(&task));
    assert_eq!(
        s.get_task("crud", task.uid.clone()).await.unwrap(),
        Some(task.clone())
    );

    let mut empty_list_task = sample_task(1, "same key allowed");
    empty_list_task
        .fields
        .insert("items".into(), FieldValue::List(vec![]));
    s.put_task(
        "crud",
        empty_list_task.clone(),
        None,
        WriteIntent::default(),
    )
    .await
    .unwrap();
    let got_empty = s
        .get_task("crud", empty_list_task.uid.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got_empty.fields.get("items"),
        Some(&FieldValue::List(vec![]))
    );

    let reduced_cfg = config_with_fields(
        "crud",
        "WRK",
        &["todo", "doing", "done"],
        "[[fields]]\nname = \"label\"\ntype = \"string\"\n",
    );
    s.save_project_config("crud", reduced_cfg, Some(1))
        .await
        .unwrap();

    let mut hidden_view = s.get_task("crud", task.uid.clone()).await.unwrap().unwrap();
    assert_eq!(hidden_view.fields.get("count"), None);
    let expected_hidden_rev = revision(&hidden_view);
    hidden_view.title = "updated while count undeclared".into();
    let (rev2, _) = s
        .put_task(
            "crud",
            hidden_view.clone(),
            Some(expected_hidden_rev),
            WriteIntent::default(),
        )
        .await
        .unwrap();
    assert_eq!(rev2, revision(&hidden_view));

    s.save_project_config("crud", base_config("crud"), Some(2))
        .await
        .unwrap();
    let restored = s.get_task("crud", task.uid.clone()).await.unwrap().unwrap();
    assert_eq!(restored.title, "updated while count undeclared");
    assert_eq!(restored.fields.get("count"), Some(&FieldValue::Int(-7)));
    assert_eq!(
        restored.fields.get("items"),
        Some(&FieldValue::List(vec!["".into(), "x,y".into()]))
    );

    let mut minimal_normal = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("WRK", 2),
        title: "normal priority minimal".into(),
        state: "todo".into(),
        created: "2026-01-02T03:04:05Z".parse().unwrap(),
        updated: "2026-01-02T03:04:05Z".parse().unwrap(),
        due: None,
        priority: Priority::Normal,
        tags: vec![],
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: vec![],
        parent: None,
        fields: BTreeMap::new(),
        body: String::new(),
    };
    s.put_task("crud", minimal_normal.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    assert_eq!(
        s.get_task("crud", minimal_normal.uid.clone())
            .await
            .unwrap(),
        Some(minimal_normal.clone())
    );

    minimal_normal.uid = TaskUid::generate();
    minimal_normal.key = TaskKey::new("WRK", 3);
    minimal_normal.priority = Priority::Low;
    s.put_task("crud", minimal_normal.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    assert_eq!(
        s.get_task("crud", minimal_normal.uid.clone())
            .await
            .unwrap(),
        Some(minimal_normal)
    );

    let mut shrunk = restored.clone();
    shrunk.fields.remove("label");
    shrunk.tags = vec!["only-tag".into()];
    shrunk.depends_on.clear();
    s.put_task("crud", shrunk.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    let got_shrunk = s
        .get_task("crud", shrunk.uid.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got_shrunk, shrunk);

    let hide_count_cfg = config_with_fields(
        "crud",
        "WRK",
        &["todo", "doing", "done"],
        "[[fields]]\nname = \"label\"\ntype = \"string\"\n",
    );
    s.save_project_config("crud", hide_count_cfg, None)
        .await
        .unwrap();
    s.delete_task("crud", shrunk.uid.clone(), None, None)
        .await
        .unwrap();

    let revived_empty = Task {
        uid: shrunk.uid.clone(),
        key: TaskKey::new("WRK", 9),
        title: "revived without children".into(),
        state: "todo".into(),
        created: "2026-01-04T00:00:00Z".parse().unwrap(),
        updated: "2026-01-04T00:00:00Z".parse().unwrap(),
        due: None,
        priority: Priority::Normal,
        tags: vec![],
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: vec![],
        parent: None,
        fields: BTreeMap::new(),
        body: String::new(),
    };
    s.put_task("crud", revived_empty.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    s.save_project_config("crud", base_config("crud"), None)
        .await
        .unwrap();
    let after_redeclare = s
        .get_task("crud", revived_empty.uid.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_redeclare, revived_empty);
}

async fn assert_contract_conditional_writes_and_missing_targets(s: &dyn Storage) {
    let missing_uid = TaskUid::generate();
    assert!(matches!(
        s.get_task("nope", missing_uid.clone()).await.unwrap_err(),
        StorageError::ProjectNotFound(_)
    ));
    assert!(matches!(
        s.put_task("nope", sample_task(1, "x"), None, WriteIntent::default())
            .await
            .unwrap_err(),
        StorageError::ProjectNotFound(_)
    ));
    assert!(matches!(
        s.delete_task("nope", missing_uid.clone(), None, None)
            .await
            .unwrap_err(),
        StorageError::ProjectNotFound(_)
    ));
    assert!(matches!(
        s.scan("nope", None).await.unwrap_err(),
        StorageError::ProjectNotFound(_)
    ));
    assert!(matches!(
        s.unowned_task_uids("nope").await.unwrap_err(),
        StorageError::ProjectNotFound(_)
    ));
    assert!(matches!(
        s.allocate_key_number("nope", "WRK").await.unwrap_err(),
        StorageError::ProjectNotFound(_)
    ));

    s.create_project("cas".into(), base_config("cas"))
        .await
        .unwrap();

    let mut task = sample_task(1, "v1");
    let bogus_rev = revision(&task);
    assert!(matches!(
        s.put_task("cas", task.clone(), Some(bogus_rev), WriteIntent::default())
            .await
            .unwrap_err(),
        StorageError::RevisionMismatch
    ));
    assert!(matches!(
        s.delete_task("cas", task.uid.clone(), None, None)
            .await
            .unwrap_err(),
        StorageError::NotFound(_)
    ));

    let (rev1, _) = s
        .put_task("cas", task.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    task.title = "v2".into();
    let (rev2, _) = s
        .put_task(
            "cas",
            task.clone(),
            Some(rev1.clone()),
            WriteIntent::default(),
        )
        .await
        .unwrap();
    assert!(matches!(
        s.put_task(
            "cas",
            task.clone(),
            Some(rev1.clone()),
            WriteIntent::default()
        )
        .await
        .unwrap_err(),
        StorageError::RevisionMismatch
    ));
    assert!(matches!(
        s.delete_task("cas", task.uid.clone(), Some(rev1), None)
            .await
            .unwrap_err(),
        StorageError::RevisionMismatch
    ));
    s.delete_task("cas", task.uid.clone(), Some(rev2), None)
        .await
        .unwrap();
    assert!(s.get_task("cas", task.uid).await.unwrap().is_none());
}

async fn assert_contract_unowned_task_uids(s: &dyn Storage) {
    s.create_project("no-owner".into(), base_config("no-owner"))
        .await
        .unwrap();
    assert!(matches!(
        s.unowned_task_uids("no-owner").await.unwrap_err(),
        StorageError::UnsafeOwnership(_)
    ));

    let required_owner_cfg = config_with_fields(
        "req-owner",
        "WRK",
        &["todo", "done"],
        "[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = true\n",
    );
    s.create_project("req-owner".into(), required_owner_cfg)
        .await
        .unwrap();
    assert!(matches!(
        s.unowned_task_uids("req-owner").await.unwrap_err(),
        StorageError::UnsafeOwnership(_)
    ));

    let int_owner_cfg = config_with_fields(
        "int-owner",
        "WRK",
        &["todo", "done"],
        "[[fields]]\nname = \"owner\"\ntype = \"int\"\n",
    );
    s.create_project("int-owner".into(), int_owner_cfg)
        .await
        .unwrap();
    assert!(matches!(
        s.unowned_task_uids("int-owner").await.unwrap_err(),
        StorageError::UnsafeOwnership(_)
    ));

    let owner_cfg = config_with_fields(
        "owned",
        "WRK",
        &["todo", "done"],
        "[[fields]]\nname = \"owner\"\ntype = \"string\"\n",
    );
    s.create_project("owned".into(), owner_cfg).await.unwrap();

    let mut owned = sample_task(1, "owned");
    owned
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    let unowned = sample_task(2, "unowned");
    s.put_task("owned", owned, None, WriteIntent::default())
        .await
        .unwrap();
    s.put_task("owned", unowned.clone(), None, WriteIntent::default())
        .await
        .unwrap();

    let uids = s.unowned_task_uids("owned").await.unwrap();
    assert_eq!(uids, vec![unowned.uid]);
}

async fn assert_contract_cross_project_isolation(s: &dyn Storage) {
    let cfg_a = config_with_fields(
        "iso-a",
        "WRK",
        &["todo", "done"],
        "[[fields]]\nname = \"owner\"\ntype = \"string\"\n\n\
         [[fields]]\nname = \"count\"\ntype = \"int\"\n",
    );
    let cfg_b = config_with_fields(
        "iso-b",
        "WRK",
        &["todo", "done"],
        "[[fields]]\nname = \"owner\"\ntype = \"string\"\n\n\
         [[fields]]\nname = \"count\"\ntype = \"int\"\n",
    );
    s.create_project("iso-a".into(), cfg_a).await.unwrap();
    s.create_project("iso-b".into(), cfg_b).await.unwrap();

    let shared_uid = TaskUid::generate();
    let mut task_a = sample_task(1, "project a");
    task_a.uid = shared_uid.clone();
    task_a.fields.insert("count".into(), FieldValue::Int(1));

    let mut task_b = sample_task(1, "project b");
    task_b.uid = shared_uid.clone();
    task_b.fields.insert("count".into(), FieldValue::Int(2));
    task_b
        .fields
        .insert("owner".into(), FieldValue::Str("bob".into()));

    s.put_task("iso-a", task_a.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    s.put_task("iso-b", task_b.clone(), None, WriteIntent::default())
        .await
        .unwrap();

    assert_eq!(
        s.unowned_task_uids("iso-a").await.unwrap(),
        vec![shared_uid.clone()]
    );
    assert_eq!(s.unowned_task_uids("iso-b").await.unwrap(), Vec::new());

    let coerced_a = config_with_fields(
        "iso-a",
        "WRK",
        &["todo", "done"],
        "[[fields]]\nname = \"owner\"\ntype = \"string\"\n\n\
         [[fields]]\nname = \"count\"\ntype = \"string\"\n",
    );
    s.save_project_config("iso-a", coerced_a, Some(1))
        .await
        .unwrap();
    assert_eq!(
        s.get_task("iso-b", shared_uid.clone()).await.unwrap(),
        Some(task_b.clone())
    );

    s.delete_task("iso-a", shared_uid.clone(), None, None)
        .await
        .unwrap();
    assert!(
        s.get_task("iso-a", shared_uid.clone())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        s.get_task("iso-b", shared_uid.clone()).await.unwrap(),
        Some(task_b)
    );
}

#[tokio::test]
async fn sqlite_storage_satisfies_contract_in_memory() {
    let storage = SqliteStorage::open_in_memory(2_592_000).unwrap();
    assert_contract_health_check(&storage).await;
    assert_contract_projects_and_config_cas(&storage).await;
    assert_contract_task_crud_and_undeclared_fields(&storage).await;
    assert_contract_conditional_writes_and_missing_targets(&storage).await;
    assert_contract_unowned_task_uids(&storage).await;
    assert_contract_cross_project_isolation(&storage).await;
}

#[tokio::test]
async fn allocate_key_number_is_monotonic_and_concurrent() {
    let dir = tempfile::tempdir().unwrap();
    let storage = SqliteStorage::open(&dir.path().join("cadet.db"), 2_592_000).unwrap();
    storage.health_check().await.unwrap();
    storage
        .create_project("keys".into(), base_config("keys"))
        .await
        .unwrap();

    let bad_prefix = storage
        .allocate_key_number("keys", "OTH")
        .await
        .unwrap_err();
    assert!(
        matches!(bad_prefix, StorageError::BadRequest(_)),
        "{bad_prefix:?}"
    );

    let mut handles = Vec::new();
    for _ in 0..24 {
        let s = storage.clone();
        handles.push(tokio::spawn(async move {
            s.allocate_key_number("keys", "WRK").await.unwrap()
        }));
    }
    let mut got = Vec::new();
    for h in handles {
        got.push(h.await.unwrap());
    }
    got.sort_unstable();
    let expected: Vec<u32> = (1..=24).collect();
    assert_eq!(got, expected);

    let jumped = sample_task(50, "jumped");
    storage
        .put_task("keys", jumped.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    assert_eq!(
        storage.allocate_key_number("keys", "WRK").await.unwrap(),
        51
    );

    storage
        .delete_task("keys", jumped.uid, None, None)
        .await
        .unwrap();
    assert_eq!(
        storage.allocate_key_number("keys", "WRK").await.unwrap(),
        52
    );

    let mut foreign_prefix = sample_task(500, "foreign prefix");
    foreign_prefix.key = TaskKey::new("OTH", 500);
    storage
        .put_task("keys", foreign_prefix, None, WriteIntent::default())
        .await
        .unwrap();
    assert_eq!(
        storage.allocate_key_number("keys", "WRK").await.unwrap(),
        53
    );

    let mut max_task = sample_task(1, "max key");
    max_task.key = TaskKey::new("WRK", u32::MAX);
    storage
        .put_task("keys", max_task, None, WriteIntent::default())
        .await
        .unwrap();
    let exhausted = storage
        .allocate_key_number("keys", "WRK")
        .await
        .unwrap_err();
    assert!(
        matches!(exhausted, StorageError::KeySpaceExhausted(_)),
        "{exhausted:?}"
    );
}

#[tokio::test]
async fn health_check_does_not_grow_wal_file() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("wal-check.db");
    let storage = SqliteStorage::open(&db_path, 60).unwrap();
    storage
        .create_project("p".into(), base_config("p"))
        .await
        .unwrap();
    drop(storage);

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn);

    let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
    let storage = SqliteStorage::open(&db_path, 60).unwrap();
    let before = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    for _ in 0..5 {
        storage.health_check().await.unwrap();
    }

    let after = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(after, before);
}

#[tokio::test]
async fn reopening_database_rotates_every_project_epoch_and_forces_snapshot_after_restore() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("cadet.db");
    let backup_path = dir.path().join("backup.db");

    let storage = SqliteStorage::open(&db_path, 60).unwrap();
    storage
        .create_project("alpha".into(), base_config("alpha"))
        .await
        .unwrap();
    storage
        .create_project("beta".into(), base_config("beta"))
        .await
        .unwrap();
    let t1 = sample_task(1, "before backup");
    storage
        .put_task("alpha", t1.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    let b1 = sample_task(1, "beta task");
    storage
        .put_task("beta", b1.clone(), None, WriteIntent::default())
        .await
        .unwrap();

    let ScanResult::Snapshot {
        cursor: alpha_cursor_before,
        ..
    } = storage.scan("alpha", None).await.unwrap()
    else {
        panic!("expected initial snapshot for alpha");
    };
    let ScanResult::Snapshot {
        cursor: beta_cursor_before,
        ..
    } = storage.scan("beta", None).await.unwrap()
    else {
        panic!("expected initial snapshot for beta");
    };
    let (alpha_epoch_before, _) = alpha_cursor_before.split_once(':').unwrap();
    let (beta_epoch_before, _) = beta_cursor_before.split_once(':').unwrap();

    let backup_conn = rusqlite::Connection::open(&db_path).unwrap();
    backup_conn
        .execute("VACUUM INTO ?1", [backup_path.to_str().unwrap()])
        .unwrap();
    drop(backup_conn);

    let mut edited = t1.clone();
    edited.state = "doing".into();
    storage
        .put_task("alpha", edited, None, WriteIntent::default())
        .await
        .unwrap();
    let t2 = sample_task(2, "only after backup");
    storage
        .put_task("alpha", t2, None, WriteIntent::default())
        .await
        .unwrap();
    let ScanResult::Delta {
        cursor: client_b_cursor,
        ..
    } = storage
        .scan("alpha", Some(&alpha_cursor_before))
        .await
        .unwrap()
    else {
        panic!("expected delta before restore");
    };
    assert_eq!(client_b_cursor, format!("{alpha_epoch_before}:3"));
    drop(storage);

    for suffix in ["", "-wal", "-shm"] {
        let p = std::path::PathBuf::from(format!("{}{suffix}", db_path.display()));
        if p.exists() {
            std::fs::remove_file(&p).unwrap();
        }
    }
    std::fs::copy(&backup_path, &db_path).unwrap();

    let restored = SqliteStorage::open(&db_path, 60).unwrap();
    for n in 2..=4 {
        let task = sample_task(n, &format!("after restore {n}"));
        restored
            .put_task("alpha", task, None, WriteIntent::default())
            .await
            .unwrap();
    }

    let ScanResult::Snapshot {
        tasks: alpha_tasks,
        cursor: alpha_cursor_after,
        ..
    } = restored
        .scan("alpha", Some(&client_b_cursor))
        .await
        .unwrap()
    else {
        panic!("stale epoch after restore must return a full snapshot");
    };
    let ScanResult::Snapshot {
        cursor: beta_cursor_after,
        ..
    } = restored
        .scan("beta", Some(&beta_cursor_before))
        .await
        .unwrap()
    else {
        panic!("beta must also rotate epoch on reopen");
    };

    let (alpha_epoch_after, alpha_seq_after) = alpha_cursor_after.split_once(':').unwrap();
    let (beta_epoch_after, _) = beta_cursor_after.split_once(':').unwrap();
    assert_ne!(alpha_epoch_after, alpha_epoch_before);
    assert_ne!(beta_epoch_after, beta_epoch_before);
    assert_ne!(alpha_epoch_after, beta_epoch_after);
    assert_eq!(alpha_seq_after, "4");

    let titles: BTreeMap<u32, (String, String)> = alpha_tasks
        .into_iter()
        .map(|t| (t.key.number, (t.title, t.state)))
        .collect();
    assert_eq!(
        titles,
        BTreeMap::from([
            (1, ("before backup".into(), "todo".into())),
            (2, ("after restore 2".into(), "todo".into())),
            (3, ("after restore 3".into(), "todo".into())),
            (4, ("after restore 4".into(), "todo".into())),
        ])
    );

    let ScanResult::Delta {
        upserts, deletes, ..
    } = restored
        .scan("alpha", Some(&alpha_cursor_after))
        .await
        .unwrap()
    else {
        panic!("scanning with the post-restore cursor should return a delta");
    };
    assert!(upserts.is_empty() && deletes.is_empty());
}

#[tokio::test]
async fn multi_client_cursors_tombstone_retention_and_epoch_fallback() {
    let storage = SqliteStorage::open_in_memory(60).unwrap();
    storage
        .create_project("sync".into(), base_config("sync"))
        .await
        .unwrap();

    let t1 = sample_task(1, "one");
    let t2 = sample_task(2, "two");
    storage
        .put_task("sync", t1.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    storage
        .put_task("sync", t2.clone(), None, WriteIntent::default())
        .await
        .unwrap();

    let ScanResult::Delta {
        upserts: legacy_upserts,
        cursor: cursor_after_puts,
        ..
    } = storage.scan("sync", Some("0")).await.unwrap()
    else {
        panic!("bare 0 cursor must be accepted while prune_floor < 0");
    };
    assert_eq!(legacy_upserts.len(), 2);

    let epoch = cursor_after_puts.split_once(':').unwrap().0.to_string();
    for bad_cursor in [
        "other-epoch:0".to_string(),
        "garbage".to_string(),
        format!("{epoch}:+1"),
        format!("{epoch}:-1"),
        format!("{epoch}:999"),
    ] {
        let res = storage.scan("sync", Some(&bad_cursor)).await.unwrap();
        assert!(
            matches!(res, ScanResult::Snapshot { .. }),
            "expected snapshot fallback for cursor `{bad_cursor}`"
        );
    }

    storage
        .delete_task("sync", t1.uid.clone(), None, None)
        .await
        .unwrap();

    let ScanResult::Delta {
        deletes: client_a_deletes,
        cursor: cursor_a,
        ..
    } = storage
        .scan("sync", Some(&cursor_after_puts))
        .await
        .unwrap()
    else {
        panic!("client A expected delta");
    };
    assert_eq!(client_a_deletes, vec![t1.uid.clone()]);

    let ScanResult::Delta {
        deletes: client_b_deletes,
        ..
    } = storage
        .scan("sync", Some(&cursor_after_puts))
        .await
        .unwrap()
    else {
        panic!("client A scan must not prune tombstones needed by client B");
    };
    assert_eq!(client_b_deletes, vec![t1.uid.clone()]);

    storage
        .put_task("sync", t1.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    let ScanResult::Delta {
        upserts: revived,
        deletes: revived_deletes,
        cursor: cursor_after_revive,
        ..
    } = storage.scan("sync", Some(&cursor_a)).await.unwrap()
    else {
        panic!("expected delta after revive");
    };
    assert_eq!(revived.len(), 1);
    assert_eq!(revived[0].uid, t1.uid);
    assert!(revived_deletes.is_empty());

    storage
        .delete_task("sync", t2.uid.clone(), None, None)
        .await
        .unwrap();
    let ScanResult::Delta {
        cursor: cursor_after_delete_t2,
        ..
    } = storage
        .scan("sync", Some(&cursor_after_revive))
        .await
        .unwrap()
    else {
        panic!("expected delta after deleting t2");
    };
    let now_secs = jiff::Timestamp::now().as_second();
    assert_eq!(
        storage
            .prune_tombstones_at("sync", now_secs + 30)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        storage
            .prune_tombstones_at("sync", now_secs + 61)
            .await
            .unwrap(),
        1
    );

    assert!(matches!(
        storage
            .scan("sync", Some(&cursor_after_puts))
            .await
            .unwrap(),
        ScanResult::Snapshot { .. }
    ));
    assert!(matches!(
        storage
            .scan("sync", Some(&cursor_after_revive))
            .await
            .unwrap(),
        ScanResult::Snapshot { .. }
    ));
    assert!(matches!(
        storage.scan("sync", Some("0")).await.unwrap(),
        ScanResult::Snapshot { .. }
    ));
    let ScanResult::Delta {
        upserts: fresh_upserts,
        deletes: fresh_deletes,
        ..
    } = storage
        .scan("sync", Some(&cursor_after_delete_t2))
        .await
        .unwrap()
    else {
        panic!("cursor at prune_floor must still receive a delta");
    };
    assert_eq!(fresh_upserts, Vec::new());
    assert_eq!(fresh_deletes, Vec::new());

    let forever = SqliteStorage::open_in_memory(0).unwrap();
    forever
        .create_project("keep".into(), base_config("keep"))
        .await
        .unwrap();
    let tk = sample_task(1, "kept tombstone");
    forever
        .put_task("keep", tk.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    let ScanResult::Snapshot { cursor: c0, .. } = forever.scan("keep", None).await.unwrap() else {
        panic!("expected snapshot");
    };
    forever
        .delete_task("keep", tk.uid.clone(), None, None)
        .await
        .unwrap();
    assert_eq!(
        forever
            .prune_tombstones_at("keep", now_secs + 1_000_000)
            .await
            .unwrap(),
        0
    );
    let ScanResult::Delta { deletes, .. } = forever.scan("keep", Some(&c0)).await.unwrap() else {
        panic!("retention 0 must retain tombstones forever");
    };
    assert_eq!(deletes, vec![tk.uid]);

    storage
        .create_project("sync-other".into(), base_config("sync-other"))
        .await
        .unwrap();
    let other_task = sample_task(1, "other");
    storage
        .put_task(
            "sync-other",
            other_task.clone(),
            None,
            WriteIntent::default(),
        )
        .await
        .unwrap();
    let ScanResult::Snapshot {
        cursor: other_cursor,
        ..
    } = storage.scan("sync-other", None).await.unwrap()
    else {
        panic!("expected snapshot");
    };
    storage
        .delete_task("sync-other", other_task.uid.clone(), None, None)
        .await
        .unwrap();
    let other_after_prune = storage
        .prune_tombstones_at("sync", now_secs + 1_000)
        .await
        .unwrap();
    assert_eq!(other_after_prune, 0);
    let ScanResult::Delta {
        deletes: other_deletes,
        ..
    } = storage
        .scan("sync-other", Some(&other_cursor))
        .await
        .unwrap()
    else {
        panic!("pruning one project must not affect another project's tombstones");
    };
    assert_eq!(other_deletes, vec![other_task.uid]);
}

#[tokio::test]
async fn delete_task_auto_prunes_expired_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("auto-prune.db");
    let storage = SqliteStorage::open(&db_path, 60).unwrap();
    storage
        .create_project("auto".into(), base_config("auto"))
        .await
        .unwrap();

    let t1 = sample_task(1, "first");
    let t2 = sample_task(2, "second");
    storage
        .put_task("auto", t1.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    storage
        .put_task("auto", t2.clone(), None, WriteIntent::default())
        .await
        .unwrap();

    let ScanResult::Snapshot {
        cursor: before_deletes,
        ..
    } = storage.scan("auto", None).await.unwrap()
    else {
        panic!("expected snapshot");
    };

    storage
        .delete_task("auto", t1.uid.clone(), None, None)
        .await
        .unwrap();

    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute(
        "UPDATE deleted SET deleted_at = deleted_at - 120 WHERE project_id = 'auto' AND uid = ?1",
        rusqlite::params![t1.uid.as_str()],
    )
    .unwrap();
    drop(raw);

    storage
        .delete_task("auto", t2.uid.clone(), None, None)
        .await
        .unwrap();

    assert!(matches!(
        storage.scan("auto", Some(&before_deletes)).await.unwrap(),
        ScanResult::Snapshot { .. }
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn health_check_fails_on_readonly_wal_database() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("readonly.db");
    let storage = SqliteStorage::open(&db_path, 60).unwrap();
    storage.health_check().await.unwrap();
    drop(storage);

    for suffix in ["", "-wal", "-shm"] {
        let path = std::path::PathBuf::from(format!("{}{suffix}", db_path.display()));
        if path.exists() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        }
    }

    let ro_storage = SqliteStorage::open(&db_path, 60).unwrap();
    let err = ro_storage.health_check().await.unwrap_err();
    assert!(matches!(err, StorageError::Internal(_)), "{err:?}");

    for suffix in ["", "-wal", "-shm"] {
        let path = std::path::PathBuf::from(format!("{}{suffix}", db_path.display()));
        if path.exists() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
}

fn assert_task_children_match_title(task: &Task) {
    let parts: Vec<&str> = task.title.split('-').collect();
    assert_eq!(parts.len(), 3, "unexpected title `{}`", task.title);
    let w: usize = parts[0].strip_prefix('w').unwrap().parse().unwrap();
    let i: usize = parts[1].strip_prefix('i').unwrap().parse().unwrap();
    let v: usize = parts[2].strip_prefix('v').unwrap().parse().unwrap();
    assert_eq!(
        task.tags,
        vec![
            format!("writer:{w}"),
            format!("item:{i}"),
            format!("rev:{v}")
        ]
    );
    assert_eq!(task.depends_on, vec![format!("dep-{w}-{i}-v{v}")]);
    assert_eq!(
        task.fields.get("count"),
        Some(&FieldValue::Int((w * 1000 + i * 10 + v) as i64))
    );
}

#[tokio::test]
async fn concurrent_wal_writers_and_readers_stay_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let storage = SqliteStorage::open(&dir.path().join("nested/cadet.db"), 2_592_000).unwrap();
    storage
        .create_project("wal".into(), base_config("wal"))
        .await
        .unwrap();

    let writer_count = 4usize;
    let per_writer = 15usize;
    let mut handles = Vec::new();
    let seqs = Arc::new(tokio::sync::Mutex::new(Vec::new()));

    for w in 0..writer_count {
        let s = storage.clone();
        let seqs = Arc::clone(&seqs);
        handles.push(tokio::spawn(async move {
            for i in 0..per_writer {
                let mut t = sample_task((w * 100 + i + 1) as u32, &format!("w{w}-i{i}-v1"));
                t.tags = vec![format!("writer:{w}"), format!("item:{i}"), "rev:1".into()];
                t.depends_on = vec![format!("dep-{w}-{i}-v1")];
                t.fields.insert(
                    "count".into(),
                    FieldValue::Int((w * 1000 + i * 10 + 1) as i64),
                );
                let (_, seq1) = s
                    .put_task("wal", t.clone(), None, WriteIntent::default())
                    .await
                    .unwrap();
                seqs.lock().await.push(seq1.seq);

                t.title = format!("w{w}-i{i}-v2");
                t.tags = vec![format!("writer:{w}"), format!("item:{i}"), "rev:2".into()];
                t.depends_on = vec![format!("dep-{w}-{i}-v2")];
                t.fields.insert(
                    "count".into(),
                    FieldValue::Int((w * 1000 + i * 10 + 2) as i64),
                );
                let (_, seq2) = s
                    .put_task("wal", t.clone(), None, WriteIntent::default())
                    .await
                    .unwrap();
                seqs.lock().await.push(seq2.seq);

                if i % 3 == 0 {
                    let seq3 = s.delete_task("wal", t.uid, None, None).await.unwrap();
                    seqs.lock().await.push(seq3.seq);
                }
            }
        }));
    }

    for _ in 0..4 {
        let s = storage.clone();
        handles.push(tokio::spawn(async move {
            let mut cursor: Option<String> = None;
            for _ in 0..20 {
                match s.scan("wal", cursor.as_deref()).await.unwrap() {
                    ScanResult::Snapshot {
                        tasks,
                        cursor: next,
                        ..
                    } => {
                        for task in tasks {
                            assert_task_children_match_title(&task);
                        }
                        cursor = Some(next);
                    }
                    ScanResult::Delta {
                        upserts,
                        cursor: next,
                        ..
                    } => {
                        for task in upserts {
                            assert_task_children_match_title(&task);
                        }
                        cursor = Some(next);
                    }
                }
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    let deletes_per_writer = (0..per_writer).filter(|i| i % 3 == 0).count();
    let expected_ops = writer_count * (per_writer * 2 + deletes_per_writer);
    let expected_remaining = writer_count * (per_writer - deletes_per_writer);

    let mut collected = seqs.lock().await.clone();
    collected.sort_unstable();
    let expected_seqs: Vec<i64> = (1..=expected_ops as i64).collect();
    assert_eq!(collected, expected_seqs);

    let ScanResult::Snapshot { tasks, .. } = storage.scan("wal", None).await.unwrap() else {
        panic!("expected snapshot");
    };
    for task in &tasks {
        assert_task_children_match_title(task);
    }
    let unique_uids: HashSet<_> = tasks.iter().map(|t| t.uid.clone()).collect();
    assert_eq!(unique_uids.len(), expected_remaining);
}

#[tokio::test]
async fn sqlite_storage_transfer_put_is_idempotent_reallocates_taken_key_and_rejects_edited_or_dup()
{
    let s = SqliteStorage::open_in_memory(60).unwrap();
    assert!(s.supports_transfer());
    s.create_project("work".into(), base_config("work"))
        .await
        .unwrap();
    s.create_project("other".into(), base_config("other"))
        .await
        .unwrap();

    // Existing task in `other` for duplicate UID check.
    let other_task = sample_task(1, "other task");
    s.put_task("other", other_task.clone(), None, WriteIntent::default())
        .await
        .unwrap();

    // Normal transfer into `work`.
    let n1 = s.allocate_key_number("work", "WRK").await.unwrap();
    assert_eq!(n1, 1);
    let mut t1 = sample_task(n1, "transferred in");
    t1.renumbered_from = None;
    t1.possible_duplicate_of = None;
    let intent = WriteIntent {
        transfer_from: Some("laptop/LAP-1".into()),
        ..Default::default()
    };
    let (rev1, _) = s
        .put_task("work", t1.clone(), None, intent.clone())
        .await
        .unwrap();
    // Idempotent retry returns same revision without error.
    let (rev1_again, _) = s
        .put_task("work", t1.clone(), None, intent.clone())
        .await
        .unwrap();
    assert_eq!(rev1_again, rev1);

    // If edited on server, retry with expected: None must fail with RevisionMismatch.
    let mut edited = t1.clone();
    edited.title = "edited on server".into();
    s.put_task("work", edited, Some(rev1), WriteIntent::default())
        .await
        .unwrap();
    let clobber = s
        .put_task("work", t1, None, intent.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(clobber, StorageError::RevisionMismatch),
        "{clobber:?}"
    );

    // Taken reserved key: another task already holds WRK-2 -> server stores transferred task as WRK-3.
    let squatter = sample_task(2, "squatter");
    s.put_task("work", squatter.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    let mut t2 = sample_task(2, "incoming colliding key");
    t2.renumbered_from = None;
    t2.possible_duplicate_of = None;
    let (rev2, _) = s
        .put_task("work", t2.clone(), None, intent.clone())
        .await
        .unwrap();
    let stored2 = s.get_task("work", t2.uid.clone()).await.unwrap().unwrap();
    assert_eq!(stored2.key, TaskKey::new("WRK", 3));
    let still_squatter = s
        .get_task("work", squatter.uid.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still_squatter.title, "squatter");
    // Retry of colliding PUT is still idempotent!
    let (rev2_again, _) = s.put_task("work", t2, None, intent.clone()).await.unwrap();
    assert_eq!(rev2_again, rev2);

    // Duplicate UID in another project is refused.
    let mut dup = sample_task(4, "dup");
    dup.uid = other_task.uid;
    let dup_err = s.put_task("work", dup, None, intent).await.unwrap_err();
    assert!(matches!(dup_err, StorageError::Conflict(_)), "{dup_err:?}");

    // delete_task_with_key refuses mismatched expected_key without deleting, succeeds when key matches.
    let wrong_key = s
        .delete_task_with_key(
            "work",
            stored2.uid.clone(),
            Some(rev2.clone()),
            Some(TaskKey::new("WRK", 99)),
            false,
            true,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(wrong_key, StorageError::Conflict(_)),
        "{wrong_key:?}"
    );
    assert!(
        s.get_task("work", stored2.uid.clone())
            .await
            .unwrap()
            .is_some()
    );
    s.delete_task_with_key(
        "work",
        stored2.uid.clone(),
        Some(rev2),
        Some(TaskKey::new("WRK", 3)),
        false,
        true,
        None,
    )
    .await
    .unwrap();
    assert!(s.get_task("work", stored2.uid).await.unwrap().is_none());

    // Blank, oversized, or control-char transfer_from is refused with BadRequest.
    for bad_from in ["", "   ", "bad\nfrom", &"x".repeat(257)] {
        let mut bad = sample_task(5, "bad from");
        bad.uid = TaskUid::generate();
        let bad_intent = WriteIntent {
            transfer_from: Some(bad_from.into()),
            ..WriteIntent::default()
        };
        let err = s.put_task("work", bad, None, bad_intent).await.unwrap_err();
        assert!(
            matches!(err, StorageError::BadRequest(_)),
            "expected BadRequest for {bad_from:?}, got {err:?}"
        );
    }

    // lookup_transfer returns None for existing project, ProjectNotFound for missing project.
    assert!(
        s.lookup_transfer("work", TaskKey::new("WRK", 1))
            .await
            .unwrap()
            .is_none()
    );
    let missing = s
        .lookup_transfer("nope", TaskKey::new("WRK", 1))
        .await
        .unwrap_err();
    assert!(matches!(missing, StorageError::ProjectNotFound(_)));
}

#[tokio::test]
async fn sqlite_rejects_malformed_due_defaults_and_coerces_bool_and_float_consistently() {
    let s = SqliteStorage::open_in_memory(3600).unwrap();
    for bad_due in ["10é", "7日", "+99999999w", "99999999999d"] {
        let cfg = format!("{}\n[defaults]\ndue = \"{bad_due}\"\n", base_config("bad"));
        let err = s.create_project("bad".into(), cfg).await.unwrap_err();
        assert!(
            matches!(err, StorageError::BadRequest(ref msg) if msg.contains("due")),
            "create_project({bad_due}): {err:?}"
        );
    }

    s.create_project(
        "work".into(),
        config_with_fields(
            "work",
            "WRK",
            &["todo", "doing", "done"],
            "[[fields]]\nname = \"flag\"\ntype = \"string\"\n\n\
             [[fields]]\nname = \"bad_bool\"\ntype = \"string\"\n\n\
             [[fields]]\nname = \"score\"\ntype = \"string\"\n",
        ),
    )
    .await
    .unwrap();

    for bad_due in ["10é", "7日", "+99999999w"] {
        let cfg = format!("{}\n[defaults]\ndue = \"{bad_due}\"\n", base_config("work"));
        let err = s
            .save_project_config("work", cfg, Some(1))
            .await
            .unwrap_err();
        assert!(
            matches!(err, StorageError::BadRequest(ref msg) if msg.contains("due")),
            "save_project_config({bad_due}): {err:?}"
        );
    }

    let mut t = sample_task(1, "typed later");
    t.fields
        .insert("flag".into(), FieldValue::Str("TRUE".into()));
    t.fields
        .insert("bad_bool".into(), FieldValue::Str("maybe".into()));
    t.fields
        .insert("score".into(), FieldValue::Str("NaN".into()));
    s.put_task("work", t.clone(), None, WriteIntent::default())
        .await
        .unwrap();

    s.save_project_config(
        "work",
        config_with_fields(
            "work",
            "WRK",
            &["todo", "doing", "done"],
            "[[fields]]\nname = \"flag\"\ntype = \"bool\"\n\n\
             [[fields]]\nname = \"bad_bool\"\ntype = \"bool\"\n\n\
             [[fields]]\nname = \"score\"\ntype = \"float\"\n",
        ),
        Some(1),
    )
    .await
    .unwrap();

    let got = s.get_task("work", t.uid).await.unwrap().unwrap();
    assert_eq!(got.fields.get("flag"), Some(&FieldValue::Bool(true)));
    assert_eq!(
        got.fields.get("bad_bool"),
        Some(&FieldValue::Str("maybe".into()))
    );
    assert_eq!(
        got.fields.get("score"),
        Some(&FieldValue::Str("NaN".into()))
    );
}

#[tokio::test]
async fn sqlite_storage_fills_field_defaults_only_for_new_tasks() {
    let s = SqliteStorage::open_in_memory(60).unwrap();
    let config = |fields: &str| config_with_fields("work", "WRK", &["todo", "done"], fields);
    s.create_project("work".into(), config("")).await.unwrap();
    let existing = sample_task(1, "existing");
    let (revision, _) = s
        .put_task("work", existing.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    s.save_project_config(
        "work",
        config(
            "[[fields]]\nname = \"size\"\ntype = \"enum\"\nvalues = [\"s\", \"m\"]\nrequired = true\ndefault = \"m\"\n",
        ),
        None,
    )
    .await
    .unwrap();

    let fresh = sample_task(2, "fresh");
    s.put_task("work", fresh.clone(), None, WriteIntent::default())
        .await
        .unwrap();
    let mut edited = existing.clone();
    edited.title = "edited".into();
    s.put_task("work", edited, Some(revision), WriteIntent::default())
        .await
        .unwrap();
    let transfer = WriteIntent {
        transfer_from: Some("laptop/LAP-1".into()),
        ..Default::default()
    };
    let refused = s
        .put_task("work", sample_task(3, "moved"), None, transfer)
        .await
        .unwrap_err();

    let ScanResult::Snapshot { tasks, .. } = s.scan("work", None).await.unwrap() else {
        panic!("expected snapshot");
    };
    let sizes: BTreeMap<_, _> = tasks
        .iter()
        .map(|t| (t.title.as_str(), t.fields.get("size").cloned()))
        .collect();
    assert_eq!(
        sizes,
        BTreeMap::from([
            ("edited", None),
            ("fresh", Some(FieldValue::Str("m".into()))),
        ])
    );
    assert!(
        matches!(&refused, StorageError::BadRequest(reason) if reason.contains("size")),
        "{refused:?}"
    );
}
