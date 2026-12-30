use cadet_app::App;
use cadet_core::*;
use cadet_store_sqlite::SqliteIndex;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const TASKS: usize = 40;

// Every value it serves names the round it was read in.
struct Rounds(Arc<AtomicU64>);

impl Rounds {
    fn round(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl Backend for Rounds {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::full()
    }

    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        Ok(ProjectConfig::parse(&format!(
            "[project]\nid = \"p\"\nname = \"round {}\"\nprefix = \"P\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
            self.round()
        ))
        .unwrap())
    }

    fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
        unreachable!()
    }

    fn get(&self, _uid: TaskUid) -> Result<Option<Task>, BackendError> {
        unreachable!()
    }

    fn put(
        &self,
        _task: Task,
        _expected: Option<Revision>,
        _options: PutOptions,
    ) -> Result<Revision, BackendError> {
        unreachable!()
    }

    fn delete(&self, _uid: TaskUid, _expected: Option<Revision>) -> Result<(), BackendError> {
        unreachable!()
    }

    fn adopt(
        &self,
        _path: String,
        _uid: TaskUid,
        _key: TaskKey,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        unreachable!()
    }

    fn scan(&self, _since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        let round = format!("round {}", self.round());
        let tasks: BTreeMap<String, Task> = (1..=TASKS)
            .map(|n| {
                let uid = TaskUid::parse(&format!("01M0000000000000000000{n:04}")).unwrap();
                let task = Task {
                    uid: uid.clone(),
                    key: TaskKey::new("P", n as u32),
                    title: round.clone(),
                    state: "todo".into(),
                    created: jiff::Timestamp::UNIX_EPOCH,
                    updated: jiff::Timestamp::UNIX_EPOCH,
                    due: None,
                    priority: Priority::Normal,
                    tags: vec![round.clone()],
                    renumbered_from: None,
                    possible_duplicate_of: None,
                    depends_on: Vec::new(),
                    parent: None,
                    fields: BTreeMap::new(),
                    body: String::new(),
                };
                (uid.as_str().to_string(), task)
            })
            .collect();
        let observed = tasks
            .iter()
            .map(|(path, task)| Observed {
                uid: Some(task.uid.clone()),
                path: path.clone(),
                revision: revision(task),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            })
            .collect();
        Ok(ChangeSet::Snapshot {
            snapshot: Snapshot {
                observed,
                complete: true,
                ..Default::default()
            },
            tasks,
            cursor: Some(Cursor(b"1".to_vec())),
        })
    }

    fn has_authoritative_snapshots(&self) -> bool {
        true
    }
}

#[test]
fn a_cached_list_read_during_a_refresh_is_never_half_updated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.db");
    let round = Arc::new(AtomicU64::new(1));
    let refreshing = App::new(
        Box::new(Rounds(round.clone())),
        SqliteIndex::open(&path).unwrap(),
        None,
        "p".into(),
    );
    refreshing.reconcile(1).unwrap();

    let done = AtomicBool::new(false);
    let seen = std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let reading = App::only_cached(SqliteIndex::open(&path).unwrap(), "p".into());
            let mut seen = std::collections::BTreeSet::new();
            while !done.load(Ordering::SeqCst) {
                let list = reading.cached_list().unwrap();
                let name = list.config.name;
                assert_eq!(list.tasks.len(), TASKS);
                for task in &list.tasks {
                    assert_eq!((&task.title, &task.tags), (&name, &vec![name.clone()]));
                }
                seen.insert(name);
            }
            seen
        });
        for next in 2..=150 {
            round.store(next, Ordering::SeqCst);
            refreshing.reconcile(next as i64).unwrap();
        }
        done.store(true, Ordering::SeqCst);
        reader.join().unwrap()
    });
    assert!(
        seen.len() > 5,
        "the reads must overlap the refreshes: {seen:?}"
    );
}

#[test]
fn a_read_together_cache_query_during_a_refresh_is_never_half_updated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.db");
    let round = Arc::new(AtomicU64::new(1));
    let refreshing = App::new(
        Box::new(Rounds(round.clone())),
        SqliteIndex::open(&path).unwrap(),
        None,
        "p".into(),
    );
    refreshing.reconcile(1).unwrap();

    let done = AtomicBool::new(false);
    let seen = std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let reading = App::only_cached(SqliteIndex::open(&path).unwrap(), "p".into());
            let mut seen = std::collections::BTreeSet::new();
            let filter = TaskFilter::default();
            while !done.load(Ordering::SeqCst) {
                let (name, sync_ms, detail_title) = reading
                    .read_together(|| {
                        let cfg = reading.load_cached_project()?;
                        let mut rows = reading.list_cached_filtered(true, &filter)?;
                        let _deps = reading.cached_list_dependencies(&mut rows)?;
                        assert_eq!(rows.len(), TASKS);
                        for task in &rows {
                            assert_eq!(
                                (&task.title, &task.tags),
                                (&cfg.name, &vec![cfg.name.clone()])
                            );
                        }
                        let detail = reading.get_cached_by_key(&rows[0].key)?;
                        let _detail_deps = reading.cached_task_dependencies(&detail)?;
                        let sync_ms = reading.last_sync_ms()?;
                        Ok::<_, cadet_app::AppError>((cfg.name, sync_ms, detail.title))
                    })
                    .unwrap();
                assert_eq!(detail_title, name);
                let round_num: i64 = name.strip_prefix("round ").unwrap().parse().unwrap();
                assert!(
                    sync_ms.is_some_and(|ms| (1..=round_num).contains(&ms)),
                    "sync_ms={sync_ms:?}, round={round_num}"
                );
                seen.insert(name);
            }
            seen
        });
        for next in 2..=150 {
            round.store(next, Ordering::SeqCst);
            refreshing.reconcile(next as i64).unwrap();
        }
        done.store(true, Ordering::SeqCst);
        reader.join().unwrap()
    });
    assert!(
        seen.len() > 5,
        "the reads must overlap the refreshes: {seen:?}"
    );
}
