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
fn active_targets_seed_from_legacy_capabilities_track_identity_switches_and_clear_by_source() {
    let home = tempfile::tempdir().unwrap();
    let base = OutboxProject::new("source", "https://example.test", "work").unwrap();
    let alice =
        OutboxProject::for_identity("source", "https://example.test", Some("alice"), "work")
            .unwrap();
    let bob =
        OutboxProject::for_identity("source", "https://example.test", Some("bob"), "work").unwrap();
    let other_source =
        OutboxProject::for_identity("other", "https://example.test", Some("alice"), "work")
            .unwrap();
    let external = OutboxProject::for_binding(
        "ext",
        "fixture",
        "https://example.test",
        Some("acct"),
        "work",
    )
    .unwrap();

    let queue = Outbox::open(home.path()).unwrap();
    queue.record_queued_write_support(&base, true).unwrap();
    queue.record_queued_write_support(&alice, true).unwrap();
    queue.record_queued_write_support(&external, true).unwrap();
    queue.db.execute("DROP TABLE active_targets", []).unwrap();
    drop(queue);

    let queue = Outbox::open(home.path()).unwrap();
    assert_eq!(
        queue.project_target_state(&base).unwrap(),
        Some((base.clone(), true))
    );
    assert_eq!(queue.project_target_state(&external).unwrap(), None);
    assert_eq!(queue.queued_writes_supported(&alice).unwrap(), Some(true));
    assert_eq!(
        queue.queued_writes_supported(&external).unwrap(),
        Some(true)
    );
    queue.record_project_target(&external, true).unwrap();
    assert_eq!(
        queue.project_target_state(&external).unwrap(),
        Some((external, true))
    );

    queue.record_project_target(&alice, true).unwrap();
    queue.record_project_target(&other_source, true).unwrap();
    assert_eq!(
        queue.project_target_state(&base).unwrap(),
        Some((alice.clone(), true))
    );
    drop(queue);

    let queue = Outbox::open(home.path()).unwrap();
    assert_eq!(
        queue.project_target_state(&base).unwrap(),
        Some((alice.clone(), true))
    );
    queue.record_project_target(&bob, false).unwrap();
    assert_eq!(
        queue.project_target_state(&base).unwrap(),
        Some((bob, false))
    );
    assert_eq!(queue.queued_writes_supported(&alice).unwrap(), Some(true));

    queue.clear_active_targets_for_source("source").unwrap();
    assert_eq!(queue.project_target_state(&base).unwrap(), None);
    let other_base = OutboxProject::new("other", "https://example.test", "work").unwrap();
    assert_eq!(
        queue.project_target_state(&other_base).unwrap(),
        Some((other_source, true))
    );
}

#[test]
fn enqueue_for_active_target_commits_only_when_active_target_matches_and_is_supported() {
    let home = tempfile::tempdir().unwrap();
    let base = OutboxProject::new("source", "https://example.test", "work").unwrap();
    let other_base = OutboxProject::new("source", "https://example.test", "other").unwrap();
    let alice =
        OutboxProject::for_identity("source", "https://example.test", Some("alice"), "work")
            .unwrap();
    let alice_other =
        OutboxProject::for_identity("source", "https://example.test", Some("alice"), "other")
            .unwrap();
    let bob =
        OutboxProject::for_identity("source", "https://example.test", Some("bob"), "work").unwrap();

    let queue = Outbox::open(home.path()).unwrap();
    assert_eq!(
        queue
            .enqueue_for_active_target(&base, &alice, change())
            .unwrap(),
        None
    );
    assert!(queue.waiting_changes().unwrap().is_empty());

    queue.record_project_target(&bob, true).unwrap();
    assert_eq!(
        queue
            .enqueue_for_active_target(&base, &alice, change())
            .unwrap(),
        None
    );
    assert!(queue.waiting_changes().unwrap().is_empty());

    queue.record_project_target(&alice, false).unwrap();
    assert_eq!(
        queue
            .enqueue_for_active_target(&base, &alice, change())
            .unwrap(),
        None
    );
    assert!(queue.waiting_changes().unwrap().is_empty());

    queue.record_project_target(&alice, true).unwrap();
    queue.record_project_target(&alice_other, true).unwrap();
    let saved = queue
        .enqueue_for_active_target(&base, &alice, change())
        .unwrap()
        .expect("matching supported target should enqueue");
    let waiting = queue.waiting_changes().unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].id, saved);
    assert_eq!(waiting[0].project, alice);

    queue
        .clear_active_target_for_project("source", "work")
        .unwrap();
    assert_eq!(queue.project_target_state(&base).unwrap(), None);
    assert_eq!(
        queue.project_target_state(&other_base).unwrap(),
        Some((alice_other, true))
    );
    assert_eq!(
        queue
            .enqueue_for_active_target(&base, &alice, change())
            .unwrap(),
        None
    );
}

#[test]
fn active_target_state_rejects_malformed_and_mismatched_endpoints() {
    let home = tempfile::tempdir().unwrap();
    let base = OutboxProject::new("source", "https://example.test", "work").unwrap();
    let external = OutboxProject::for_binding(
        "ext",
        "fixture",
        "https://example.test",
        Some("acct"),
        "work",
    )
    .unwrap();
    let addr = base.address_endpoint().to_string();
    let cases = [
        ("pre_v1_empty_suffix", &base, format!("{addr}:")),
        ("unprefixed_suffix", &base, format!("{addr}:deadbeef")),
        ("v1_empty_suffix", &base, format!("v1:{addr}:")),
        ("v1_missing_suffix", &base, format!("v1:{addr}")),
        ("v1_extra_colon", &base, format!("v1:{addr}:a:b")),
        ("v1_wrong_address", &base, "v1:0000:deadbeef".to_string()),
        (
            "external_double_prefixed",
            &external,
            format!("v1:{}:bogus", external.endpoint()),
        ),
    ];

    let queue = Outbox::open(home.path()).unwrap();
    for (name, target_base, bad_endpoint) in cases {
        queue
            .db
            .execute(
                "INSERT INTO active_targets (source, address_endpoint, project, endpoint)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (source, address_endpoint, project) DO UPDATE SET endpoint = excluded.endpoint",
                params![
                    target_base.source(),
                    target_base.address_endpoint(),
                    target_base.project(),
                    bad_endpoint,
                ],
            )
            .unwrap();
        assert!(
            matches!(
                queue.project_target_state(target_base),
                Err(OutboxError::Change(_))
            ),
            "{name} should fail validation"
        );
    }
}

#[test]
fn opening_legacy_v1_outbox_missing_both_capability_and_target_tables_migrates_atomically() {
    let home = tempfile::tempdir().unwrap();
    let base = OutboxProject::new("source", "https://example.test", "work").unwrap();
    let queue = Outbox::open(home.path()).unwrap();
    queue.db.execute("DROP TABLE active_targets", []).unwrap();
    queue
        .db
        .execute("DROP TABLE project_capabilities", [])
        .unwrap();
    drop(queue);

    let queue = Outbox::open(home.path()).unwrap();
    assert_eq!(queue.project_target_state(&base).unwrap(), None);
    queue.record_project_target(&base, true).unwrap();
    assert_eq!(
        queue.project_target_state(&base).unwrap(),
        Some((base, true))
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

#[test]
fn outbox_project_for_binding_isolates_accounts_providers_and_canonicalizes_http() {
    let legacy = OutboxProject::new("studio", "https://Example.Test:443/", "work").unwrap();
    let cadet_default =
        OutboxProject::for_binding("studio", "cadet", "https://example.test", None, "work")
            .unwrap();
    assert_eq!(cadet_default, legacy);
    assert!(cadet_default.is_legacy_endpoint());

    let acct_a = OutboxProject::for_binding(
        "studio",
        "fixture",
        "HTTPS://Example.Test:443/",
        Some("acct-a"),
        "work",
    )
    .unwrap();
    let acct_a_lower = OutboxProject::for_binding(
        "studio",
        "fixture",
        "https://example.test",
        Some("acct-a"),
        "work",
    )
    .unwrap();
    let acct_b = OutboxProject::for_binding(
        "studio",
        "fixture",
        "https://example.test",
        Some("acct-b"),
        "work",
    )
    .unwrap();
    let other_provider = OutboxProject::for_binding(
        "studio",
        "cadet",
        "https://example.test",
        Some("acct-a"),
        "work",
    )
    .unwrap();
    assert!(!acct_a.is_legacy_endpoint());
    assert_eq!(acct_a, acct_a_lower);
    assert_ne!(acct_a, acct_b);
    assert_ne!(acct_a, other_provider);
    assert_ne!(acct_a, legacy);

    assert!(OutboxProject::for_binding("s", " ", "https://example.test", None, "work").is_err());
    assert!(OutboxProject::for_binding("s", "fixture", " ", Some("a"), "work").is_err());
    assert!(
        OutboxProject::for_binding("s", "fixture", "https://example.test", Some(" "), "work")
            .is_err()
    );
    assert!(
        OutboxProject::for_binding("s", "fixture", " https://example.test ", Some("a"), "work")
            .is_err()
    );
}

struct OutboxStubBackend {
    cfg: cadet_core::ProjectConfig,
    caps: cadet_core::SourceCapabilities,
    rechecks_claims: bool,
    task: std::sync::Arc<std::sync::Mutex<Task>>,
    put_result: std::sync::Arc<std::sync::Mutex<Option<cadet_core::BackendError>>>,
    next_scan: std::sync::Arc<std::sync::Mutex<Option<cadet_core::ChangeSet>>>,
    write_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl cadet_core::Backend for OutboxStubBackend {
    fn capabilities(&self) -> cadet_core::SourceCapabilities {
        self.caps
    }
    fn rechecks_claims(&self) -> bool {
        self.rechecks_claims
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
        Ok(())
    }
    fn get(&self, uid: TaskUid) -> Result<Option<Task>, cadet_core::BackendError> {
        let guard = self.task.lock().unwrap();
        Ok((guard.uid == uid).then(|| guard.clone()))
    }
    fn put(
        &self,
        task: Task,
        _expected: Option<cadet_core::Revision>,
        _options: cadet_core::PutOptions,
    ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
        self.write_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(err) = self.put_result.lock().unwrap().take() {
            return Err(err);
        }
        let rev = cadet_core::revision(&task);
        *self.task.lock().unwrap() = task;
        Ok(rev)
    }
    fn delete(
        &self,
        _uid: TaskUid,
        _expected: Option<cadet_core::Revision>,
    ) -> Result<(), cadet_core::BackendError> {
        self.write_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn adopt(
        &self,
        _path: String,
        _uid: TaskUid,
        _key: TaskKey,
        _now: Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, cadet_core::BackendError> {
        Err(cadet_core::BackendError::Unsupported {
            capability: "adopt".into(),
        })
    }
    fn scan(
        &self,
        _since: Option<cadet_core::Cursor>,
    ) -> Result<cadet_core::ChangeSet, cadet_core::BackendError> {
        if let Some(custom) = self.next_scan.lock().unwrap().take() {
            return Ok(custom);
        }
        let t = self.task.lock().unwrap().clone();
        let rev = cadet_core::revision(&t);
        Ok(cadet_core::ChangeSet::Snapshot {
            snapshot: cadet_core::Snapshot {
                observed: vec![cadet_core::Observed {
                    path: t.uid.as_str().into(),
                    uid: Some(t.uid.clone()),
                    revision: rev,
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                }],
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
            tasks: [(t.uid.as_str().to_string(), t)].into_iter().collect(),
            cursor: Some(cadet_core::Cursor(b"cp-1".to_vec())),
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

struct OutboxTestFixture {
    cfg: cadet_core::ProjectConfig,
    base: Task,
    complete_edit: TaskChange,
    task: std::sync::Arc<std::sync::Mutex<Task>>,
}

impl OutboxTestFixture {
    fn new() -> Self {
        Self::with_extra_toml("")
    }

    fn with_owner_field() -> Self {
        Self::with_extra_toml(
            "[[fields]]\nname = \"owner\"\ntype = \"string\"\n\
             [[fields]]\nname = \"note\"\ntype = \"string\"\n",
        )
    }

    fn with_extra_toml(extra_toml: &str) -> Self {
        let cfg = cadet_core::ProjectConfig::parse(&format!(
            "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"TASK\"\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"shipped\"]\ninitial = \"todo\"\nterminal = [\"shipped\"]\n{extra_toml}"
        ))
        .unwrap();
        let mut base = change().task().clone();
        base.key = TaskKey::new("TASK", 1);
        let mut shipped = base.clone();
        shipped.state = "shipped".into();
        let complete_edit = TaskChange::edit(
            base.clone(),
            shipped,
            crate::outbox::EditOptions {
                require_terminal: true,
                ..Default::default()
            },
        );
        let task = std::sync::Arc::new(std::sync::Mutex::new(base.clone()));
        Self {
            cfg,
            base,
            complete_edit,
            task,
        }
    }

    fn backend(&self, caps: cadet_core::SourceCapabilities) -> OutboxStubBackend {
        OutboxStubBackend {
            cfg: self.cfg.clone(),
            caps,
            rechecks_claims: true,
            task: std::sync::Arc::clone(&self.task),
            put_result: std::sync::Arc::new(std::sync::Mutex::new(None)),
            next_scan: std::sync::Arc::new(std::sync::Mutex::new(None)),
            write_calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
}

#[test]
fn supports_queued_writes_enforces_prerequisites() {
    use crate::App;
    use cadet_core::SourceCapabilities;
    use cadet_store_sqlite::SqliteIndex;

    let f = OutboxTestFixture::new();
    let app_for = |backend: OutboxStubBackend| {
        App::new(
            Box::new(backend),
            SqliteIndex::open_in_memory().unwrap(),
            None,
            "p".into(),
        )
    };
    assert!(
        !app_for(OutboxStubBackend {
            rechecks_claims: false,
            ..f.backend(SourceCapabilities::full())
        })
        .supports_queued_writes()
    );
    assert!(
        !app_for(f.backend(SourceCapabilities {
            outbox: false,
            ..SourceCapabilities::full()
        }))
        .supports_queued_writes()
    );
    assert!(
        !app_for(f.backend(SourceCapabilities {
            outbox: true,
            ..SourceCapabilities::read_only()
        }))
        .supports_queued_writes()
    );
    assert!(app_for(f.backend(SourceCapabilities::full())).supports_queued_writes());
}

#[test]
fn task_change_required_capabilities_maps_each_mutation_kind() {
    use crate::outbox::EditOptions;
    use cadet_core::Capability;

    let f = OutboxTestFixture::new();
    let mut created = f.base.clone();
    created.parent = Some(TaskUid::generate());
    created.depends_on = vec![TaskUid::generate().as_str().to_string()];
    assert_eq!(
        TaskChange::create(created).required_capabilities(),
        vec![
            Capability::Outbox,
            Capability::Create,
            Capability::ChangeParent,
            Capability::ChangeDependencies,
        ]
    );
    let mut state_edit = f.base.clone();
    state_edit.state = "shipped".into();
    assert_eq!(
        TaskChange::edit(f.base.clone(), state_edit, EditOptions::default())
            .required_capabilities(),
        vec![Capability::Outbox, Capability::ChangeState]
    );
    assert_eq!(
        TaskChange::delete(f.base.clone()).required_capabilities(),
        vec![Capability::Outbox, Capability::Delete]
    );
}

fn assert_outbox_prepare_refused(
    caps: cadet_core::SourceCapabilities,
    expected: cadet_core::Capability,
) {
    use crate::outbox::SyncStep;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let f = OutboxTestFixture::new();
    let home = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(home.path()).unwrap();
    let proj = project();
    outbox.enqueue(&proj, f.complete_edit.clone()).unwrap();
    let writes = Arc::new(AtomicUsize::new(0));
    let step = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(2_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    write_calls: Arc::clone(&writes),
                    ..f.backend(caps)
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    assert_eq!(step, SyncStep::Progress);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert_eq!(f.task.lock().unwrap().state, "todo");
    let entries = project_entries(&outbox.db, &proj).unwrap();
    assert!(matches!(
        &entries[0].phase,
        Phase::Problem(issue) if issue.kind == ProblemKind::Refusal
            && issue.reason.contains(expected.label())
    ));
}

#[test]
fn outbox_prepare_fails_closed_without_outbox_capability() {
    assert_outbox_prepare_refused(
        cadet_core::SourceCapabilities::read_only(),
        cadet_core::Capability::Outbox,
    );
}

#[test]
fn outbox_prepare_fails_closed_without_change_state_capability() {
    assert_outbox_prepare_refused(
        cadet_core::SourceCapabilities {
            outbox: true,
            edit: true,
            change_state: false,
            ..cadet_core::SourceCapabilities::read_only()
        },
        cadet_core::Capability::ChangeState,
    );
}

#[test]
fn outbox_rate_limited_send_defers_project_with_retry_after_floor() {
    use crate::outbox::SyncStep;
    use cadet_core::{BackendError, SourceCapabilities};
    use std::sync::{Arc, Mutex};

    let f = OutboxTestFixture::new();
    let home = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(home.path()).unwrap();
    let proj = project();
    outbox.enqueue(&proj, f.complete_edit.clone()).unwrap();
    let put_err = Arc::new(Mutex::new(Some(BackendError::RateLimited {
        reason: "too many requests".into(),
        retry_after_ms: Some(12_000),
    })));
    let step = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(2_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    put_result: Arc::clone(&put_err),
                    ..f.backend(SourceCapabilities::full())
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    assert!(matches!(
        step,
        SyncStep::Blocked { retry_at, .. } if retry_at >= 14_000
    ));
    let entries = project_entries(&outbox.db, &proj).unwrap();
    assert!(matches!(entries[0].phase, Phase::Sending(_)));
    assert_eq!(f.task.lock().unwrap().state, "todo");
}

#[test]
fn outbox_recover_fails_closed_on_sending_entry_when_capability_lost() {
    use crate::outbox::SyncStep;
    use cadet_core::{BackendError, Capability, SourceCapabilities};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let f = OutboxTestFixture::new();
    let home = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(home.path()).unwrap();
    let proj = project();
    let entry_id = outbox.enqueue(&proj, f.complete_edit.clone()).unwrap();
    let put_err = Arc::new(Mutex::new(Some(BackendError::RateLimited {
        reason: "too many requests".into(),
        retry_after_ms: Some(12_000),
    })));
    let _ = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(2_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    put_result: Arc::clone(&put_err),
                    ..f.backend(SourceCapabilities::full())
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    assert!(matches!(
        project_entries(&outbox.db, &proj).unwrap()[0].phase,
        Phase::Sending(_)
    ));

    let recover_writes = Arc::new(AtomicUsize::new(0));
    let rec_step = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(20_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    write_calls: Arc::clone(&recover_writes),
                    ..f.backend(SourceCapabilities {
                        outbox: true,
                        edit: true,
                        change_state: false,
                        ..SourceCapabilities::read_only()
                    })
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    assert_eq!(rec_step, SyncStep::Progress);
    assert_eq!(recover_writes.load(Ordering::SeqCst), 0);
    assert_eq!(f.task.lock().unwrap().state, "todo");
    let after_recover = project_entries(&outbox.db, &proj).unwrap();
    assert_eq!(after_recover[0].id, entry_id);
    assert!(matches!(
        &after_recover[0].phase,
        Phase::Problem(issue) if issue.kind == ProblemKind::Refusal
            && issue.reason.contains(Capability::ChangeState.label())
    ));
}

#[test]
fn outbox_partial_cache_refresh_defers_without_advancing_sync_state() {
    use crate::App;
    use crate::outbox::SyncStep;
    use cadet_core::{BackendError, ChangeSet, SourceCapabilities};
    use cadet_store_sqlite::SqliteIndex;
    use std::sync::{Arc, Mutex};

    let f = OutboxTestFixture::new();
    let home = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(home.path()).unwrap();
    let proj = project();
    let index_path = home.path().join("index.db");
    let next_scan = Arc::new(Mutex::new(None));
    let warm_app = App::new(
        Box::new(OutboxStubBackend {
            next_scan: Arc::clone(&next_scan),
            ..f.backend(SourceCapabilities::full())
        }),
        SqliteIndex::open(&index_path).unwrap(),
        None,
        "p".into(),
    );
    warm_app.reconcile(1_000).unwrap();
    assert_eq!(warm_app.cached_list().unwrap().synced_ms, Some(1_000));

    *next_scan.lock().unwrap() = Some(ChangeSet::Partial {
        upserts: Vec::new(),
        deletes: Vec::new(),
        reason: Some("truncated page".into()),
    });
    outbox.enqueue(&proj, f.complete_edit.clone()).unwrap();
    let partial_step = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(3_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    next_scan: Arc::clone(&next_scan),
                    ..f.backend(SourceCapabilities::full())
                })
            },
            |backend| {
                let app = App::new(
                    Box::new(OutboxStubBackend {
                        cfg: backend.cfg.clone(),
                        caps: backend.caps,
                        rechecks_claims: backend.rechecks_claims,
                        task: Arc::clone(&backend.task),
                        put_result: Arc::clone(&backend.put_result),
                        next_scan: Arc::clone(&backend.next_scan),
                        write_calls: Arc::clone(&backend.write_calls),
                    }),
                    SqliteIndex::open(&index_path).unwrap(),
                    None,
                    "p".into(),
                );
                app.refresh_outbox_cache(3_000).map_err(|err| match err {
                    crate::AppError::Backend(b) => b,
                    other => BackendError::Io(other.to_string()),
                })
            },
            &|_| {},
        )
        .unwrap();
    assert!(matches!(partial_step, SyncStep::RetryAt(_)));
    assert_eq!(warm_app.cached_list().unwrap().synced_ms, Some(1_000));
    let retained = project_entries(&outbox.db, &proj).unwrap();
    assert_eq!(retained.len(), 1);
    assert!(matches!(retained[0].phase, Phase::Refresh(None)));
}

fn outbox_claim_caps() -> cadet_core::SourceCapabilities {
    cadet_core::SourceCapabilities {
        outbox: true,
        claim: true,
        change_state: true,
        ..cadet_core::SourceCapabilities::read_only()
    }
}

fn claim_change(base: &Task, next_state: &str, owner: &str) -> TaskChange {
    use crate::outbox::{EditOperation, EditOptions};
    use cadet_core::FieldValue;

    let mut after = base.clone();
    after.state = next_state.into();
    after
        .fields
        .insert("owner".into(), FieldValue::Str(owner.into()));
    TaskChange::edit(
        base.clone(),
        after,
        EditOptions {
            operation: EditOperation::Claim,
            ..Default::default()
        },
    )
}

fn release_change(base: &Task, next_state: &str) -> TaskChange {
    use crate::outbox::{EditOperation, EditOptions};

    let mut after = base.clone();
    after.state = next_state.into();
    after.fields.remove("owner");
    TaskChange::edit(
        base.clone(),
        after,
        EditOptions {
            operation: EditOperation::Release,
            ..Default::default()
        },
    )
}

fn assert_outbox_sync_problem(
    f: &OutboxTestFixture,
    change: TaskChange,
    caps: cadet_core::SourceCapabilities,
    expected_kind: ProblemKind,
    needle: &str,
) {
    use crate::outbox::SyncStep;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let home = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(home.path()).unwrap();
    let proj = project();
    let writes = Arc::new(AtomicUsize::new(0));
    outbox.enqueue(&proj, change).unwrap();
    let step = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(4_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    write_calls: Arc::clone(&writes),
                    ..f.backend(caps)
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    assert_eq!(step, SyncStep::Progress);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let entries = project_entries(&outbox.db, &proj).unwrap();
    assert!(
        matches!(
            &entries[0].phase,
            Phase::Problem(issue) if issue.kind == expected_kind && issue.reason.contains(needle)
        ),
        "expected {expected_kind:?} containing `{needle}`, got {:?}",
        entries[0].phase
    );
}

#[test]
fn task_change_required_capabilities_handles_claim_release_and_owner_edits() {
    use crate::outbox::{EditOperation, EditOptions};
    use cadet_core::{Capability, FieldValue};

    let f = OutboxTestFixture::with_owner_field();
    let claim = claim_change(&f.base, "doing", "alice");
    let claimed = claim.after().unwrap().clone();
    assert_eq!(
        claim.required_capabilities(),
        vec![
            Capability::Outbox,
            Capability::Claim,
            Capability::ChangeState,
        ]
    );
    assert_eq!(
        release_change(&claimed, "todo").required_capabilities(),
        vec![
            Capability::Outbox,
            Capability::Claim,
            Capability::ChangeState,
        ]
    );

    let mut claim_with_note = claimed.clone();
    claim_with_note
        .fields
        .insert("note".into(), FieldValue::Str("extra".into()));
    assert_eq!(
        TaskChange::edit(
            f.base.clone(),
            claim_with_note,
            EditOptions {
                operation: EditOperation::Claim,
                ..Default::default()
            },
        )
        .required_capabilities(),
        vec![
            Capability::Outbox,
            Capability::Claim,
            Capability::ChangeState,
            Capability::Edit,
        ]
    );

    assert_eq!(
        claim_change(&f.base, "todo", "alice").required_capabilities(),
        vec![
            Capability::Outbox,
            Capability::Claim,
            Capability::ChangeState,
            Capability::Edit,
        ]
    );
    assert_eq!(
        release_change(&claimed, "doing").required_capabilities(),
        vec![
            Capability::Outbox,
            Capability::Claim,
            Capability::ChangeState,
            Capability::Edit,
        ]
    );

    let mut same_state_owner = f.base.clone();
    same_state_owner
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    assert_eq!(
        TaskChange::edit(f.base.clone(), same_state_owner, EditOptions::default())
            .required_capabilities(),
        vec![Capability::Outbox, Capability::Edit]
    );
    assert_eq!(
        TaskChange::edit(f.base.clone(), claimed, EditOptions::default()).required_capabilities(),
        vec![
            Capability::Outbox,
            Capability::ChangeState,
            Capability::Edit,
        ]
    );
}

#[test]
fn outbox_sync_delivers_owner_only_claim_and_release_without_edit_capability() {
    use crate::outbox::SyncStep;
    use cadet_core::FieldValue;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let f = OutboxTestFixture::with_owner_field();
    let home = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(home.path()).unwrap();
    let proj = project();
    let writes = Arc::new(AtomicUsize::new(0));
    let sync = |at_ms: i64| {
        outbox
            .sync_project(
                &proj,
                Timestamp::from_millisecond(at_ms).unwrap(),
                |_| {
                    Ok(OutboxStubBackend {
                        write_calls: Arc::clone(&writes),
                        ..f.backend(outbox_claim_caps())
                    })
                },
                |_| Ok(()),
                &|_| {},
            )
            .unwrap()
    };

    outbox
        .enqueue(&proj, claim_change(&f.base, "doing", "alice"))
        .unwrap();
    assert_eq!(sync(2_000), SyncStep::Progress);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    assert_eq!(f.task.lock().unwrap().state, "doing");
    assert_eq!(
        f.task.lock().unwrap().fields.get("owner"),
        Some(&FieldValue::Str("alice".into()))
    );

    let after_claim = f.task.lock().unwrap().clone();
    outbox
        .enqueue(&proj, release_change(&after_claim, "todo"))
        .unwrap();
    assert_eq!(sync(3_000), SyncStep::Progress);
    assert_eq!(writes.load(Ordering::SeqCst), 2);
    assert_eq!(f.task.lock().unwrap().state, "todo");
    assert_eq!(f.task.lock().unwrap().fields.get("owner"), None);
}

#[test]
fn outbox_sync_refuses_claim_with_unrelated_edit_without_edit_capability() {
    use crate::outbox::{EditOperation, EditOptions};
    use cadet_core::{Capability, FieldValue};

    let f = OutboxTestFixture::with_owner_field();
    let mut with_note = f.base.clone();
    with_note.state = "doing".into();
    with_note
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    with_note
        .fields
        .insert("note".into(), FieldValue::Str("extra".into()));
    assert_outbox_sync_problem(
        &f,
        TaskChange::edit(
            f.base.clone(),
            with_note,
            EditOptions {
                operation: EditOperation::Claim,
                ..Default::default()
            },
        ),
        outbox_claim_caps(),
        ProblemKind::Refusal,
        Capability::Edit.label(),
    );
}

#[test]
fn outbox_sync_refuses_ordinary_owner_edit_without_edit_capability() {
    use crate::outbox::EditOptions;
    use cadet_core::{Capability, FieldValue};

    let f = OutboxTestFixture::with_owner_field();
    let mut owner_edit = f.base.clone();
    owner_edit.state = "doing".into();
    owner_edit
        .fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    assert_outbox_sync_problem(
        &f,
        TaskChange::edit(f.base.clone(), owner_edit, EditOptions::default()),
        outbox_claim_caps(),
        ProblemKind::Refusal,
        Capability::Edit.label(),
    );
}

#[test]
fn outbox_sync_refuses_claim_missing_claim_or_change_state_capability() {
    use cadet_core::{Capability, SourceCapabilities};

    let f = OutboxTestFixture::with_owner_field();
    let claim = claim_change(&f.base, "doing", "alice");
    assert_outbox_sync_problem(
        &f,
        claim.clone(),
        SourceCapabilities {
            outbox: true,
            claim: true,
            ..SourceCapabilities::read_only()
        },
        ProblemKind::Refusal,
        Capability::ChangeState.label(),
    );
    assert_outbox_sync_problem(
        &f,
        claim,
        SourceCapabilities {
            outbox: true,
            change_state: true,
            ..SourceCapabilities::read_only()
        },
        ProblemKind::Refusal,
        Capability::Claim.label(),
    );
}

#[test]
fn outbox_sync_refuses_same_state_claim_and_release() {
    use cadet_core::{Capability, FieldValue, SourceCapabilities};

    let f = OutboxTestFixture::with_owner_field();
    let same_claim = claim_change(&f.base, "todo", "alice");
    assert_outbox_sync_problem(
        &f,
        same_claim.clone(),
        outbox_claim_caps(),
        ProblemKind::Refusal,
        Capability::Edit.label(),
    );
    assert_outbox_sync_problem(
        &f,
        same_claim,
        SourceCapabilities::full(),
        ProblemKind::Refusal,
        "must change the task state",
    );

    let mut held = f.base.clone();
    held.state = "doing".into();
    held.fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    *f.task.lock().unwrap() = held.clone();
    let same_release = release_change(&held, "doing");
    assert_outbox_sync_problem(
        &f,
        same_release.clone(),
        outbox_claim_caps(),
        ProblemKind::Refusal,
        Capability::Edit.label(),
    );
    assert_outbox_sync_problem(
        &f,
        same_release,
        SourceCapabilities::full(),
        ProblemKind::Refusal,
        "must change the task state",
    );
}

#[test]
fn outbox_sync_refuses_malformed_ownership_request() {
    use cadet_core::SourceCapabilities;

    let f = OutboxTestFixture::with_owner_field();
    assert_outbox_sync_problem(
        &f,
        claim_change(&f.base, "doing", "   "),
        SourceCapabilities::full(),
        ProblemKind::Refusal,
        "expected identity, state, or owner",
    );
}

#[test]
fn outbox_sync_refuses_claim_without_owner_field_config() {
    use cadet_core::SourceCapabilities;

    let no_owner = OutboxTestFixture::new();
    assert_outbox_sync_problem(
        &no_owner,
        claim_change(&no_owner.base, "doing", "alice"),
        SourceCapabilities::full(),
        ProblemKind::Refusal,
        "owner",
    );
}

#[test]
fn outbox_sync_marks_server_diverged_ownership_change_as_conflict() {
    use cadet_core::SourceCapabilities;

    let f = OutboxTestFixture::with_owner_field();
    let valid_claim = claim_change(&f.base, "doing", "alice");
    let mut diverged = f.base.clone();
    diverged.state = "doing".into();
    *f.task.lock().unwrap() = diverged;
    assert_outbox_sync_problem(
        &f,
        valid_claim,
        SourceCapabilities::full(),
        ProblemKind::Conflict,
        "changed on the server before ownership could change",
    );
}

#[test]
fn outbox_recover_refuses_unchanged_base_claim_when_owner_config_removed() {
    use crate::outbox::SyncStep;
    use cadet_core::{BackendError, SourceCapabilities};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let f = OutboxTestFixture::with_owner_field();
    let home = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(home.path()).unwrap();
    let proj = project();
    outbox
        .enqueue(&proj, claim_change(&f.base, "doing", "alice"))
        .unwrap();
    let put_err = Arc::new(Mutex::new(Some(BackendError::RateLimited {
        reason: "slow down".into(),
        retry_after_ms: Some(1_000),
    })));
    let _ = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(2_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    put_result: Arc::clone(&put_err),
                    ..f.backend(outbox_claim_caps())
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    assert!(matches!(
        project_entries(&outbox.db, &proj).unwrap()[0].phase,
        Phase::Sending(_)
    ));

    let without_owner_cfg = OutboxTestFixture::new().cfg;
    let recover_writes = Arc::new(AtomicUsize::new(0));
    let step = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(10_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    cfg: without_owner_cfg.clone(),
                    write_calls: Arc::clone(&recover_writes),
                    ..f.backend(SourceCapabilities::full())
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    assert_eq!(step, SyncStep::Progress);
    assert_eq!(recover_writes.load(Ordering::SeqCst), 0);
    let entries = project_entries(&outbox.db, &proj).unwrap();
    assert!(matches!(
        &entries[0].phase,
        Phase::Problem(issue) if issue.kind == ProblemKind::Refusal && issue.reason.contains("owner")
    ));
}

#[test]
fn outbox_recover_preserves_exact_sent_attempt_on_valid_claim_resend() {
    use crate::outbox::SyncStep;
    use cadet_core::{BackendError, FieldValue};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let f = OutboxTestFixture::with_owner_field();
    let home = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(home.path()).unwrap();
    let proj = project();
    outbox
        .enqueue(&proj, claim_change(&f.base, "doing", "alice"))
        .unwrap();
    let put_err = Arc::new(Mutex::new(Some(BackendError::RateLimited {
        reason: "slow down".into(),
        retry_after_ms: Some(1_000),
    })));
    let _ = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(2_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    put_result: Arc::clone(&put_err),
                    ..f.backend(outbox_claim_caps())
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    let first_sent = match &project_entries(&outbox.db, &proj).unwrap()[0].phase {
        Phase::Sending(attempt) => attempt.sent.after().unwrap().clone(),
        other => panic!("expected Sending, got {other:?}"),
    };

    let resend_writes = Arc::new(AtomicUsize::new(0));
    let resend_step = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(10_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    write_calls: Arc::clone(&resend_writes),
                    ..f.backend(outbox_claim_caps())
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    assert_eq!(resend_step, SyncStep::Progress);
    assert_eq!(resend_writes.load(Ordering::SeqCst), 1);
    assert_eq!(project_entries(&outbox.db, &proj).unwrap().len(), 0);
    let stored = f.task.lock().unwrap().clone();
    assert_eq!(stored.updated, first_sent.updated);
    assert_eq!(stored.state, "doing");
    assert_eq!(
        stored.fields.get("owner"),
        Some(&FieldValue::Str("alice".into()))
    );
}

#[test]
fn outbox_recover_completes_already_applied_claim_without_resending() {
    use crate::outbox::SyncStep;
    use cadet_core::BackendError;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let f = OutboxTestFixture::with_owner_field();
    let home = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(home.path()).unwrap();
    let proj = project();
    outbox
        .enqueue(&proj, claim_change(&f.base, "doing", "alice"))
        .unwrap();
    let lost_err = Arc::new(Mutex::new(Some(BackendError::WriteUncertain(
        "dropped reply".into(),
    ))));
    let _ = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(2_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    put_result: Arc::clone(&lost_err),
                    ..f.backend(outbox_claim_caps())
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    let sent_task = match &project_entries(&outbox.db, &proj).unwrap()[0].phase {
        Phase::Sending(attempt) => attempt.sent.after().unwrap().clone(),
        other => panic!("expected Sending, got {other:?}"),
    };
    *f.task.lock().unwrap() = sent_task;

    let without_owner_cfg = OutboxTestFixture::new().cfg;
    let applied_writes = Arc::new(AtomicUsize::new(0));
    let applied_step = outbox
        .sync_project(
            &proj,
            Timestamp::from_millisecond(10_000).unwrap(),
            |_| {
                Ok(OutboxStubBackend {
                    cfg: without_owner_cfg.clone(),
                    write_calls: Arc::clone(&applied_writes),
                    ..f.backend(outbox_claim_caps())
                })
            },
            |_| Ok(()),
            &|_| {},
        )
        .unwrap();
    assert_eq!(applied_step, SyncStep::Progress);
    assert_eq!(applied_writes.load(Ordering::SeqCst), 0);
    assert_eq!(project_entries(&outbox.db, &proj).unwrap().len(), 0);
}

#[test]
fn pending_for_project_tracks_waiting_and_problems_per_target() {
    let home = tempfile::tempdir().unwrap();
    let queue = Outbox::open(home.path()).unwrap();
    let alice_work =
        OutboxProject::for_identity("team", "https://example.test", Some("alice"), "work").unwrap();
    let bob_work =
        OutboxProject::for_identity("team", "https://example.test", Some("bob"), "work").unwrap();
    let alice_other =
        OutboxProject::for_identity("team", "https://example.test", Some("alice"), "other")
            .unwrap();

    assert_eq!(
        queue.pending_for_project(&alice_work).unwrap(),
        PendingProjectChanges::default()
    );
    assert!(queue.pending_for_project(&alice_work).unwrap().is_empty());

    let wait_id = queue.enqueue(&alice_work, change()).unwrap();
    assert_eq!(
        queue.pending_for_project(&alice_work).unwrap(),
        PendingProjectChanges {
            waiting: true,
            problems: false,
        }
    );
    assert_eq!(
        queue.pending_for_project(&bob_work).unwrap(),
        PendingProjectChanges::default()
    );
    assert_eq!(
        queue.pending_for_project(&alice_other).unwrap(),
        PendingProjectChanges::default()
    );

    let problem_change = change();
    let problem_id = queue.enqueue(&alice_work, problem_change.clone()).unwrap();
    save_phase(
        &queue.db,
        &problem_id,
        &Phase::Problem(Box::new(Problem {
            change: problem_change,
            reason: "conflict".into(),
            kind: ProblemKind::Conflict,
            attempt: None,
        })),
    )
    .unwrap();
    assert_eq!(
        queue.pending_for_project(&alice_work).unwrap(),
        PendingProjectChanges {
            waiting: true,
            problems: true,
        }
    );
    assert_eq!(
        queue.pending_for_project(&bob_work).unwrap(),
        PendingProjectChanges::default()
    );
    assert_eq!(
        queue.pending_for_project(&alice_other).unwrap(),
        PendingProjectChanges::default()
    );

    queue.take_back(&wait_id).unwrap();
    assert_eq!(
        queue.pending_for_project(&alice_work).unwrap(),
        PendingProjectChanges {
            waiting: false,
            problems: true,
        }
    );

    queue.resolve(&problem_id, ProblemResolution::Drop).unwrap();
    assert_eq!(
        queue.pending_for_project(&alice_work).unwrap(),
        PendingProjectChanges::default()
    );
}
