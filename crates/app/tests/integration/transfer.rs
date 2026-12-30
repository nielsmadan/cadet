use cadet_app::{
    App, AppError, ForeignProjectInfo, ForeignProjectReader, ForeignProjectSnapshot, GitNet,
    TaskChanges, TransferDestination, TransferOptions, TransferPlan, TransferRunner, TransferStage,
    TransferStopPoint, cancel_open_transfer, cancel_open_transfer_with_options,
    check_task_compatibility, check_task_compatibility_with_extras, execute_transfer_plan,
    load_all_open_transfers, load_open_transfer, topological_order,
};
use cadet_backend_local_db::{LocalDbBackend, Place};
use cadet_backend_markdown::MarkdownBackend;
use cadet_core::{
    Backend, BackendError, ChangeSet, Cursor, FieldValue, Priority, ProjectConfig, PutOptions,
    RemoteTransferLookup, Revision, Task, TaskKey, TaskUid, revision,
};
use cadet_store_sqlite::SqliteIndex;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
enum Kind {
    Markdown { dir: PathBuf, repo: PathBuf },
    LocalDb { db: PathBuf },
}

#[derive(Clone)]
struct ProjectSpec {
    id: String,
    prefix: String,
    kind: Kind,
}

struct TestRig {
    _dir: tempfile::TempDir,
    index_path: PathBuf,
    transfers_dir: PathBuf,
    projects: Vec<ProjectSpec>,
}

impl TestRig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("index.db");
        let transfers_dir = dir.path().join("transfers");
        Self {
            _dir: dir,
            index_path,
            transfers_dir,
            projects: Vec::new(),
        }
    }

    fn add_markdown(&mut self, id: &str, prefix: &str, extra_toml: &str) -> PathBuf {
        let dir = self._dir.path().join(format!("proj-{id}"));
        let repo = self._dir.path().join("git").join(format!("{id}.git"));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = format!(
            "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\n\
             initial = \"todo\"\nterminal = [\"done\"]\n\
             {extra_toml}\n"
        );
        std::fs::write(dir.join("project.toml"), cfg).unwrap();
        self.projects.push(ProjectSpec {
            id: id.to_string(),
            prefix: prefix.to_string(),
            kind: Kind::Markdown {
                dir: dir.clone(),
                repo,
            },
        });
        dir
    }

    fn add_local_db(&mut self, id: &str, prefix: &str, extra_toml: &str) -> PathBuf {
        let db = self._dir.path().join(format!("proj-{id}.db"));
        let cfg_path = db.with_extension("toml");
        let cfg = format!(
            "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\n\
             initial = \"todo\"\nterminal = [\"done\"]\n\
             {extra_toml}\n"
        );
        std::fs::write(&cfg_path, cfg).unwrap();
        let canonical_dir = self._dir.path().canonicalize().unwrap();
        let canonical_db = canonical_dir.join(format!("proj-{id}.db"));
        let canonical_cfg = canonical_db.with_extension("toml");
        LocalDbBackend::initialize(&Place::new(canonical_db.clone(), canonical_cfg)).unwrap();
        self.projects.push(ProjectSpec {
            id: id.to_string(),
            prefix: prefix.to_string(),
            kind: Kind::LocalDb {
                db: canonical_db.clone(),
            },
        });
        canonical_db
    }

    fn spec(&self, id: &str) -> &ProjectSpec {
        self.projects.iter().find(|p| p.id == id).unwrap()
    }

    fn open_app(&self, id: &str) -> App {
        let spec = self.spec(id);
        let index = SqliteIndex::open(&self.index_path).unwrap();
        let (backend, git): (Box<dyn Backend>, Option<GitNet>) = match &spec.kind {
            Kind::Markdown { dir, repo } => (
                Box::new(MarkdownBackend::new(dir.clone())),
                Some(GitNet::new(repo.clone(), dir.clone())),
            ),
            Kind::LocalDb { db } => (Box::new(LocalDbBackend::open(db).unwrap()), None),
        };
        let reader = RigForeignReader {
            self_id: id.to_string(),
            projects: self.projects.clone(),
        };
        App::new(backend, index, git, id.to_string())
            .with_transfers_dir(self.transfers_dir.clone())
            .with_foreign_reader(Arc::new(reader))
    }

    fn git_log_messages(&self, id: &str) -> Vec<String> {
        let Kind::Markdown { dir, repo } = &self.spec(id).kind else {
            panic!("{id} is not markdown");
        };
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("--git-dir")
            .arg(repo)
            .arg("--work-tree")
            .arg(dir)
            .args(["log", "--format=%s"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git log failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn git_commit_files(&self, id: &str, rev: &str) -> Vec<String> {
        let Kind::Markdown { dir, repo } = &self.spec(id).kind else {
            panic!("{id} is not markdown");
        };
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("--git-dir")
            .arg(repo)
            .arg("--work-tree")
            .arg(dir)
            .args([
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                "--root",
                rev,
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git diff-tree failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn git_head_files(&self, id: &str) -> Vec<String> {
        let Kind::Markdown { dir, repo } = &self.spec(id).kind else {
            panic!("{id} is not markdown");
        };
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("--git-dir")
            .arg(repo)
            .arg("--work-tree")
            .arg(dir)
            .args(["ls-tree", "-r", "--name-only", "HEAD"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git ls-tree failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn git_find_commit_by_subject(&self, id: &str, needle: &str) -> Option<String> {
        let Kind::Markdown { dir, repo } = &self.spec(id).kind else {
            panic!("{id} is not markdown");
        };
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("--git-dir")
            .arg(repo)
            .arg("--work-tree")
            .arg(dir)
            .args(["log", "--format=%H\t%s"])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .find_map(|line| {
                let (hash, subject) = line.split_once('\t')?;
                subject.contains(needle).then(|| hash.to_string())
            })
    }

    fn plan_for(&self, from: &str, to: &str, keys: &[TaskKey]) -> TransferPlan {
        let src_app = self.open_app(from);
        src_app.reconcile(now_ms()).unwrap();
        let src_cfg = src_app.load_project().unwrap();
        let dst_app = self.open_app(to);
        dst_app.reconcile(now_ms()).unwrap();
        let dst_cfg = dst_app.load_project().unwrap();

        let (open_all, _) = load_all_open_transfers(&self.transfers_dir).unwrap();
        let mut items = Vec::new();
        for key in keys {
            let mut live_map = src_app
                .read_tasks_for_transfer_allowing_missing(std::slice::from_ref(key))
                .unwrap();
            if let Some(task) = live_map.remove(key) {
                let resuming = open_all
                    .iter()
                    .find(|i| i.uid == task.uid.as_str())
                    .cloned();
                let source_text = src_app.read_task_text(&task.uid).unwrap();
                let source_extras = src_app.transfer_extras(&task.uid).unwrap();
                let source_path = src_app.task_location_path(&task.uid).unwrap();
                let mut plan = check_task_compatibility_with_extras(
                    &task,
                    &src_cfg,
                    &dst_cfg,
                    None,
                    false,
                    &source_extras,
                    dst_app.supports_raw_markdown(),
                    source_text,
                );
                plan.source_path = source_path;
                plan.resuming = resuming;
                items.push(plan);
            } else if let Some(intent) = open_all
                .iter()
                .find(|i| i.source_project == from && i.source_key == key.to_string())
                .cloned()
            {
                let target_task = intent.target_task.as_ref().unwrap().to_task().unwrap();
                items.push(cadet_app::TaskPlan {
                    uid: target_task.uid.clone(),
                    from_key: key.clone(),
                    source_revision: cadet_core::Revision::from_raw(intent.source_revision.clone()),
                    source_text: intent.source_text.clone(),
                    source_text_hash: intent.source_text_hash.clone(),
                    source_path: intent.source_path.clone(),
                    dropped_frontmatter_keys: intent.dropped_frontmatter_keys.clone(),
                    title: target_task.title.clone(),
                    source_state: target_task.state.clone(),
                    target_state: target_task.state.clone(),
                    state_mapped: false,
                    state_error: None,
                    source_priority: target_task.priority.clone(),
                    target_priority: target_task.priority.clone(),
                    priority_mapped: false,
                    priority_error: None,
                    owner: None,
                    compatible_fields: target_task.fields.clone(),
                    dropped_fields: Vec::new(),
                    field_errors: Vec::new(),
                    frontmatter_errors: Vec::new(),
                    missing_required_fields: Vec::new(),
                    due_error: None,
                    validation_error: None,
                    source_task: target_task,
                    resuming: Some(intent),
                    already_moved: None,
                });
            } else {
                panic!("key {key} not found in {from} or open intents");
            }
        }
        let order = topological_order(&items);
        let ordered = order.into_iter().map(|i| items[i].clone()).collect();
        TransferPlan {
            from_project: from.to_string(),
            to_project: to.to_string(),
            target_is_remote: false,
            items: ordered,
        }
    }

    fn runner<'a>(&'a self, from: &'a str, to: &'a str) -> RigRunner<'a> {
        RigRunner {
            rig: self,
            from,
            to,
            max_lock: Mutex::new(Duration::ZERO),
            source_locks: Mutex::new(0),
            target_locks: Mutex::new(0),
        }
    }
}

struct RigForeignReader {
    self_id: String,
    projects: Vec<ProjectSpec>,
}

impl ForeignProjectReader for RigForeignReader {
    fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
        Ok(self
            .projects
            .iter()
            .filter(|p| p.id != self.self_id)
            .map(|p| ForeignProjectInfo {
                id: p.id.clone(),
                prefix: Some(p.prefix.clone()),
                prefix_aliases: Vec::new(),
                is_local: true,
                is_served: true,
            })
            .collect())
    }

    fn read_project_fresh(&self, project_id: &str) -> Result<ForeignProjectSnapshot, AppError> {
        let spec = self.projects.iter().find(|p| p.id == project_id).unwrap();
        let backend: Box<dyn Backend> = match &spec.kind {
            Kind::Markdown { dir, .. } => Box::new(MarkdownBackend::new(dir.clone())),
            Kind::LocalDb { db, .. } => Box::new(LocalDbBackend::open(db)?),
        };
        let cfg: ProjectConfig = backend.load_project()?;
        let transfers = backend.list_transfers()?.records;
        let scan = backend.scan(None)?;
        match scan {
            cadet_core::ChangeSet::Snapshot {
                snapshot, tasks, ..
            } => {
                let unsafe_uids = snapshot
                    .observed
                    .iter()
                    .filter(|o| o.unsafe_dependency_target)
                    .filter_map(|o| o.uid.as_ref().map(|uid| uid.as_str().to_string()))
                    .collect();
                let incomplete_paths = snapshot
                    .unreadable
                    .into_iter()
                    .chain(snapshot.unmaterialised)
                    .collect();
                let unidentified = snapshot
                    .observed
                    .into_iter()
                    .filter(|o| o.uid.is_none() && !o.unidentified_dependencies.is_empty())
                    .map(|o| (o.path, o.unidentified_dependencies))
                    .collect();
                Ok(ForeignProjectSnapshot {
                    prefix: cfg.prefix,
                    prefix_aliases: cfg.prefix_aliases,
                    complete: snapshot.complete,
                    incomplete_paths,
                    states: cfg.workflow.states,
                    terminal: cfg.workflow.terminal,
                    priorities: cfg.priorities,
                    tasks: tasks.into_values().collect(),
                    unsafe_uids,
                    unidentified,
                    unidentified_parents: snapshot.unidentified_parents,
                    hidden_sub_task_uids: snapshot.hidden_sub_task_uids,
                    sub_tasks_incomplete: snapshot.sub_tasks_incomplete,
                    sub_task_projects: snapshot.sub_task_projects,
                    transfers,
                })
            }
            cadet_core::ChangeSet::Delta { .. } | cadet_core::ChangeSet::Partial { .. } => {
                unreachable!()
            }
        }
    }
}

struct RigRunner<'a> {
    rig: &'a TestRig,
    from: &'a str,
    to: &'a str,
    max_lock: Mutex<Duration>,
    source_locks: Mutex<usize>,
    target_locks: Mutex<usize>,
}

impl TransferRunner for RigRunner<'_> {
    fn transfers_dir(&self) -> &Path {
        &self.rig.transfers_dir
    }

    fn with_source<T>(&self, f: impl FnOnce(&App) -> Result<T, AppError>) -> Result<T, AppError> {
        let started = Instant::now();
        let app = self.rig.open_app(self.from);
        let res = f(&app);
        let elapsed = started.elapsed();
        *self.source_locks.lock().unwrap() += 1;
        let mut guard = self.max_lock.lock().unwrap();
        if elapsed > *guard {
            *guard = elapsed;
        }
        res
    }

    fn with_target<T>(&self, f: impl FnOnce(&App) -> Result<T, AppError>) -> Result<T, AppError> {
        let started = Instant::now();
        let app = self.rig.open_app(self.to);
        let res = f(&app);
        let elapsed = started.elapsed();
        *self.target_locks.lock().unwrap() += 1;
        let mut guard = self.max_lock.lock().unwrap();
        if elapsed > *guard {
            *guard = elapsed;
        }
        res
    }
}

struct CountingBackend {
    inner: MarkdownBackend,
    get_calls: Arc<std::sync::atomic::AtomicUsize>,
    find_all_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl Backend for CountingBackend {
    fn capabilities(&self) -> cadet_core::SourceCapabilities {
        self.inner.capabilities()
    }
    fn load_project(&self) -> Result<ProjectConfig, cadet_core::BackendError> {
        self.inner.load_project()
    }
    fn save_project(&self, config: ProjectConfig) -> Result<(), cadet_core::BackendError> {
        self.inner.save_project(config)
    }
    fn scan(
        &self,
        since: Option<cadet_core::Cursor>,
    ) -> Result<cadet_core::ChangeSet, cadet_core::BackendError> {
        self.inner.scan(since)
    }
    fn get(&self, uid: TaskUid) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
        self.get_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.get(uid)
    }
    fn find_all(
        &self,
        uids: Vec<TaskUid>,
    ) -> Result<Vec<cadet_core::StoredTask>, cadet_core::BackendError> {
        self.find_all_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.find_all(uids)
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
        uid: TaskUid,
        expected: Option<cadet_core::Revision>,
    ) -> Result<(), cadet_core::BackendError> {
        self.inner.delete(uid, expected)
    }
    fn adopt(
        &self,
        path: String,
        uid: TaskUid,
        key: TaskKey,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<cadet_core::Task, cadet_core::BackendError> {
        self.inner.adopt(path, uid, key, now, possible_duplicate_of)
    }
    fn location_of(&self, uid: TaskUid) -> Result<Option<String>, cadet_core::BackendError> {
        self.inner.location_of(uid)
    }
    fn relative_location_of(
        &self,
        uid: TaskUid,
    ) -> Result<Option<String>, cadet_core::BackendError> {
        self.inner.relative_location_of(uid)
    }
    fn list_transfers(&self) -> Result<cadet_core::TransferRecords, cadet_core::BackendError> {
        self.inner.list_transfers()
    }
    fn record_transfer(
        &self,
        record: cadet_core::TransferRecord,
    ) -> Result<(), cadet_core::BackendError> {
        self.inner.record_transfer(record)
    }
    fn remove_transfer(
        &self,
        from_key: TaskKey,
        uid: TaskUid,
    ) -> Result<(), cadet_core::BackendError> {
        self.inner.remove_transfer(from_key, uid)
    }
    fn hint_path(&self, uid: TaskUid, rel_path: String) {
        self.inner.hint_path(uid, rel_path);
    }
    fn adopt_reserving_key(
        &self,
        path: String,
        uid: TaskUid,
        prefix: String,
        floor: u32,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
        self.inner
            .adopt_reserving_key(path, uid, prefix, floor, now, possible_duplicate_of)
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
    fn read_text(
        &self,
        uid: TaskUid,
    ) -> Result<Option<cadet_core::TaskText>, cadet_core::BackendError> {
        self.inner.read_text(uid)
    }
    fn supports_raw_markdown(&self) -> bool {
        self.inner.supports_raw_markdown()
    }
    fn transfer_extras(
        &self,
        uid: TaskUid,
    ) -> Result<Vec<cadet_core::TransferExtra>, cadet_core::BackendError> {
        self.inner.transfer_extras(uid)
    }
    fn preview_transferred_markdown(
        &self,
        task: &cadet_core::Task,
        source_text: &str,
        dropped_fields: &[String],
        state_mapped: bool,
        priority_mapped: bool,
    ) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
        self.inner.preview_transferred_markdown(
            task,
            source_text,
            dropped_fields,
            state_mapped,
            priority_mapped,
        )
    }
    fn inspect_task_uid_at_path(
        &self,
        path: &Path,
    ) -> Result<Option<Option<TaskUid>>, cadet_core::BackendError> {
        self.inner.inspect_task_uid_at_path(path)
    }
    fn write_transferred_markdown(
        &self,
        task: cadet_core::Task,
        source_text: String,
        dropped_fields: Vec<String>,
        state_mapped: bool,
        priority_mapped: bool,
        expected: Option<cadet_core::Revision>,
        create_new: bool,
    ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
        self.inner.write_transferred_markdown(
            task,
            source_text,
            dropped_fields,
            state_mapped,
            priority_mapped,
            expected,
            create_new,
        )
    }
}

fn find_md_by_uid(dir: &Path, uid: &TaskUid) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.extension().is_some_and(|e| e == "md")
                && std::fs::read_to_string(p)
                    .map(|raw| raw.contains(uid.as_str()))
                    .unwrap_or(false)
        })
        .unwrap_or_else(|| {
            panic!(
                "no markdown file with uid {} in {}",
                uid.as_str(),
                dir.display()
            )
        })
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn options(_to: &str, stop_after: Option<TransferStopPoint>) -> TransferOptions {
    TransferOptions {
        state_override: None,
        priority_override: None,
        drop_fields: false,
        with_sub_tasks: false,
        stop_after,
    }
}

fn assert_stop_and_resume_all_points(from_markdown: bool) {
    let points = [
        TransferStopPoint::AfterStarted,
        TransferStopPoint::AfterReserved,
        TransferStopPoint::AfterTargetWrite,
        TransferStopPoint::AfterWritten,
        TransferStopPoint::AfterForwardingRecord,
        TransferStopPoint::AfterSourceDelete,
        TransferStopPoint::AfterSourceRemoved,
    ];

    for point in points {
        let mut rig = TestRig::new();
        if from_markdown {
            rig.add_markdown("src", "SRC", "");
            rig.add_local_db("dst", "DST", "");
        } else {
            rig.add_local_db("src", "SRC", "");
            rig.add_markdown("dst", "DST", "");
        }
        let created = rig.open_app("src").add("Stop test task").unwrap();
        let uid = created.uid.clone();
        let created_at = created.created;

        let plan = rig.plan_for("src", "dst", &[TaskKey::new("SRC", 1)]);
        let runner = rig.runner("src", "dst");
        let stopped = execute_transfer_plan(&runner, &plan, &options("dst", Some(point)), |_| {});
        assert!(
            stopped.failed.is_some(),
            "expected stop at {point:?} (from_markdown={from_markdown})"
        );
        assert!(stopped.moved.is_empty(), "should not report moved on stop");

        // Verify exact on-disk state at every checkpoint.
        let intent = load_open_transfer(&rig.transfers_dir, &uid)
            .unwrap()
            .unwrap_or_else(|| panic!("intent must exist at {point:?}"));
        let src_app = rig.open_app("src");
        let dst_app = rig.open_app("dst");
        src_app.reconcile(now_ms()).unwrap();
        dst_app.reconcile(now_ms()).unwrap();
        let src_has = src_app.has_key(&TaskKey::new("SRC", 1)).unwrap();
        let dst_has = dst_app.has_key(&TaskKey::new("DST", 1)).unwrap();
        let src_fwd = !src_app.list_transfers().unwrap().records.is_empty();

        match point {
            TransferStopPoint::AfterStarted => {
                assert_eq!(intent.stage, TransferStage::Started);
                assert!(src_has);
                assert!(!dst_has);
                assert!(!src_fwd);
            }
            TransferStopPoint::AfterReserved => {
                assert_eq!(intent.stage, TransferStage::Reserved);
                assert_eq!(intent.target_key.as_deref(), Some("DST-1"));
                assert!(src_has);
                assert!(!dst_has);
                assert!(!src_fwd);
            }
            TransferStopPoint::AfterTargetWrite => {
                assert_eq!(intent.stage, TransferStage::Reserved);
                assert!(src_has);
                assert!(dst_has);
                assert!(!src_fwd);
            }
            TransferStopPoint::AfterWritten => {
                assert_eq!(intent.stage, TransferStage::Written);
                assert!(intent.target_written_revision.is_some());
                assert!(src_has);
                assert!(dst_has);
                assert!(!src_fwd);
            }
            TransferStopPoint::AfterForwardingRecord => {
                assert_eq!(intent.stage, TransferStage::Written);
                assert!(src_has);
                assert!(dst_has);
                assert!(src_fwd);
            }
            TransferStopPoint::AfterSourceDelete => {
                assert_eq!(intent.stage, TransferStage::Written);
                assert!(!src_has);
                assert!(dst_has);
                assert!(src_fwd);
            }
            TransferStopPoint::AfterSourceRemoved => {
                assert_eq!(intent.stage, TransferStage::SourceRemoved);
                assert!(!src_has);
                assert!(dst_has);
                assert!(src_fwd);
            }
            _ => unreachable!(),
        }

        // Resume and verify clean completion.
        let resume_plan = rig.plan_for("src", "dst", &[TaskKey::new("SRC", 1)]);
        let resumed = execute_transfer_plan(&runner, &resume_plan, &options("dst", None), |_| {});
        assert_eq!(resumed.failed, None, "resume failed at {point:?}");
        assert_eq!(resumed.moved.len(), 1);
        assert_eq!(resumed.moved[0].to_key, TaskKey::new("DST", 1));

        assert!(
            load_open_transfer(&rig.transfers_dir, &uid)
                .unwrap()
                .is_none(),
            "intent must be removed after resume at {point:?}"
        );
        let src_app = rig.open_app("src");
        let dst_app = rig.open_app("dst");
        src_app.reconcile(now_ms()).unwrap();
        dst_app.reconcile(now_ms()).unwrap();
        assert!(!src_app.has_key(&TaskKey::new("SRC", 1)).unwrap());
        let dst_task = dst_app.get_by_key(&TaskKey::new("DST", 1)).unwrap();
        assert_eq!(dst_task.uid, uid);
        assert_eq!(dst_task.created, created_at);
        assert_eq!(dst_app.list(true).unwrap().len(), 1);
        let fwd = src_app.list_transfers().unwrap().records;
        assert_eq!(fwd.len(), 1);
        assert_eq!(fwd[0].from_key, TaskKey::new("SRC", 1));
        assert_eq!(fwd[0].to_key, TaskKey::new("DST", 1));
    }
}

#[test]
fn stop_at_every_step_and_resume_markdown_to_local_db_and_back() {
    assert_stop_and_resume_all_points(true);
    assert_stop_and_resume_all_points(false);
}

#[test]
fn chunk_partial_failure_at_task_7_commits_first_6_and_leaves_rest_untouched() {
    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    rig.add_markdown("dst", "DST", "");
    let src_app = rig.open_app("src");
    let mut keys = Vec::new();
    for i in 1..=20 {
        let t = src_app.add(&format!("Task {i}")).unwrap();
        keys.push(t.key);
    }

    let plan = rig.plan_for("src", "dst", &keys);
    let runner = rig.runner("src", "dst");
    let mut reported = Vec::new();
    let report = execute_transfer_plan(
        &runner,
        &plan,
        &options("dst", Some(TransferStopPoint::FailAtTargetIndex(6))),
        |done| reported.push(done.from_key.to_string()),
    );

    assert_eq!(report.moved.len(), 6);
    assert_eq!(
        reported,
        vec!["SRC-1", "SRC-2", "SRC-3", "SRC-4", "SRC-5", "SRC-6"]
    );
    let failure = report.failed.expect("task 7 should fail");
    assert_eq!(failure.from_key, TaskKey::new("SRC", 7));

    // Tasks 7..=20 must have NO open intent files left behind.
    let (open, malformed) = load_all_open_transfers(&rig.transfers_dir).unwrap();
    assert!(malformed.is_empty());
    assert!(open.is_empty(), "expected no open intents, got {open:?}");

    // Target and source GitNet commit messages must name the 6 tasks.
    let dst_logs = rig.git_log_messages("dst");
    assert!(
        dst_logs
            .iter()
            .any(|m| m.contains("DST-1") && m.contains("DST-6") && !m.contains("DST-7")),
        "dst commit messages: {dst_logs:?}"
    );
    let src_logs = rig.git_log_messages("src");
    assert!(
        src_logs
            .iter()
            .any(|m| m.contains("SRC-1") && m.contains("SRC-6") && !m.contains("SRC-7")),
        "src commit messages: {src_logs:?}"
    );

    // Source still has 14 untouched tasks, target has 6 committed tasks.
    let src_app = rig.open_app("src");
    let dst_app = rig.open_app("dst");
    src_app.reconcile(now_ms()).unwrap();
    dst_app.reconcile(now_ms()).unwrap();
    assert_eq!(src_app.list(true).unwrap().len(), 14);
    assert_eq!(dst_app.list(true).unwrap().len(), 6);

    // Running again on remaining 14 finishes all 20.
    let rest_plan = rig.plan_for("src", "dst", &keys[6..]);
    let rest_report = execute_transfer_plan(&runner, &rest_plan, &options("dst", None), |_| {});
    assert_eq!(rest_report.failed, None);
    assert_eq!(rest_report.moved.len(), 14);
    let src_app = rig.open_app("src");
    let dst_app = rig.open_app("dst");
    src_app.reconcile(now_ms()).unwrap();
    dst_app.reconcile(now_ms()).unwrap();
    assert_eq!(src_app.list(true).unwrap().len(), 0);
    assert_eq!(dst_app.list(true).unwrap().len(), 20);
}

#[test]
fn mid_chunk_kill_on_target_and_source_commits_into_transfer_not_unrelated() {
    // Part 1: hard stop mid-chunk on TARGET side (after 6 of 20 written, before GitNet commit).
    {
        let mut rig = TestRig::new();
        rig.add_markdown("src", "SRC", "");
        rig.add_markdown("dst", "DST", "");
        let src_app = rig.open_app("src");
        let mut keys = Vec::new();
        for i in 1..=20 {
            keys.push(src_app.add(&format!("Target kill {i}")).unwrap().key);
        }

        let plan = rig.plan_for("src", "dst", &keys);
        let runner = rig.runner("src", "dst");
        let crashed = execute_transfer_plan(
            &runner,
            &plan,
            &options("dst", Some(TransferStopPoint::MidChunkTarget(6))),
            |_| {},
        );
        assert!(crashed.failed.is_some());
        assert!(crashed.moved.is_empty());

        let (open, _) = load_all_open_transfers(&rig.transfers_dir).unwrap();
        assert_eq!(
            open.len(),
            6,
            "only the 6 written tasks should have intents"
        );
        assert!(open.iter().all(|i| i.stage == TransferStage::Written));

        // Unrelated add in dst BEFORE resuming must NOT sweep any of the 6 files into its commit.
        let dst_app = rig.open_app("dst");
        dst_app.reconcile(now_ms()).unwrap();
        let _unrelated = dst_app.add("Unrelated target note").unwrap();
        let unrelated_commit = rig
            .git_find_commit_by_subject("dst", "Unrelated target note")
            .expect("unrelated commit must exist");
        let unrelated_files = rig.git_commit_files("dst", &unrelated_commit);
        assert_eq!(
            unrelated_files.len(),
            1,
            "unrelated commit swept extra files: {unrelated_files:?}"
        );
        assert!(
            unrelated_files[0].contains("unrelated-target-note"),
            "unexpected file in unrelated commit: {unrelated_files:?}"
        );

        // Finish ONE task (SRC-3) on its own from its intent.
        let single_plan = rig.plan_for("src", "dst", &[TaskKey::new("SRC", 3)]);
        let single_done =
            execute_transfer_plan(&runner, &single_plan, &options("dst", None), |_| {});
        assert_eq!(single_done.failed, None);
        assert_eq!(single_done.moved.len(), 1);
        let dst_head = rig.git_head_files("dst");
        assert!(
            dst_head.iter().any(|f| f.contains("target-kill-3")),
            "SRC-3 (target-kill-3) must be committed into dst GitNet: {dst_head:?}"
        );

        // Resume all remaining tasks (excluding SRC-3 which is already moved).
        let remaining_keys: Vec<TaskKey> = keys
            .into_iter()
            .filter(|k| *k != TaskKey::new("SRC", 3))
            .collect();
        let rest_plan = rig.plan_for("src", "dst", &remaining_keys);
        let rest_done = execute_transfer_plan(&runner, &rest_plan, &options("dst", None), |_| {});
        assert_eq!(rest_done.failed, None);
        assert_eq!(rest_done.moved.len(), 19);

        let (open_after, _) = load_all_open_transfers(&rig.transfers_dir).unwrap();
        assert!(open_after.is_empty());
        let dst_head = rig.git_head_files("dst");
        assert_eq!(
            dst_head.len(),
            21,
            "all 20 transferred + 1 unrelated file must be committed in dst GitNet: {dst_head:?}"
        );
    }

    // Part 2: hard stop mid-chunk on SOURCE side (after 6 of 20 deleted, before GitNet commit).
    {
        let mut rig = TestRig::new();
        rig.add_markdown("src", "SRC", "");
        rig.add_markdown("dst", "DST", "");
        let src_app = rig.open_app("src");
        let mut keys = Vec::new();
        for i in 1..=20 {
            keys.push(src_app.add(&format!("Source kill {i}")).unwrap().key);
        }

        let plan = rig.plan_for("src", "dst", &keys);
        let runner = rig.runner("src", "dst");
        let crashed = execute_transfer_plan(
            &runner,
            &plan,
            &options("dst", Some(TransferStopPoint::MidChunkSource(6))),
            |_| {},
        );
        assert!(crashed.failed.is_some());
        assert!(crashed.moved.is_empty());

        let (open, _) = load_all_open_transfers(&rig.transfers_dir).unwrap();
        assert_eq!(open.len(), 20);
        assert_eq!(
            open.iter()
                .filter(|i| i.stage == TransferStage::SourceRemoved)
                .count(),
            6
        );

        // Unrelated add in src BEFORE resuming must NOT commit the 6 pending deletions.
        let src_app = rig.open_app("src");
        src_app.reconcile(now_ms()).unwrap();
        let _unrelated = src_app.add("Unrelated source note").unwrap();
        let unrelated_commit = rig
            .git_find_commit_by_subject("src", "Unrelated source note")
            .expect("unrelated commit must exist");
        let unrelated_files = rig.git_commit_files("src", &unrelated_commit);
        assert_eq!(
            unrelated_files.len(),
            1,
            "unrelated commit swept source deletions: {unrelated_files:?}"
        );
        assert!(
            unrelated_files[0].contains("unrelated-source-note"),
            "unexpected file in unrelated commit: {unrelated_files:?}"
        );

        // Finish ONE already-deleted task (SRC-3) on its own.
        let single_plan = rig.plan_for("src", "dst", &[TaskKey::new("SRC", 3)]);
        let single_done =
            execute_transfer_plan(&runner, &single_plan, &options("dst", None), |_| {});
        assert_eq!(single_done.failed, None);
        assert_eq!(single_done.moved.len(), 1);
        let src_head_after_one = rig.git_head_files("src");
        assert!(
            !src_head_after_one
                .iter()
                .any(|f| f.contains("source-kill-3")),
            "SRC-3 deletion must be committed into src GitNet: {src_head_after_one:?}"
        );

        // Resume the remaining 19 tasks.
        let remaining_keys: Vec<TaskKey> = keys
            .into_iter()
            .filter(|k| *k != TaskKey::new("SRC", 3))
            .collect();
        let rest_plan = rig.plan_for("src", "dst", &remaining_keys);
        let rest_done = execute_transfer_plan(&runner, &rest_plan, &options("dst", None), |_| {});
        assert_eq!(rest_done.failed, None);
        assert_eq!(rest_done.moved.len(), 19);

        let (open_after, _) = load_all_open_transfers(&rig.transfers_dir).unwrap();
        assert!(open_after.is_empty());
        let src_head = rig.git_head_files("src");
        assert_eq!(
            src_head.len(),
            1,
            "only the unrelated task file should remain in src GitNet HEAD: {src_head:?}"
        );
        assert!(src_head[0].contains("unrelated-source-note"));
    }
}

#[test]
fn source_changed_while_open_carries_over_or_refuses_when_both_changed() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let src_app = rig.open_app("src");
    let t1 = src_app.add("Task one original").unwrap();
    let t2 = src_app.add("Task two original").unwrap();
    let runner = rig.runner("src", "dst");

    // Case 1: only source changed externally while open -> change carried over to target.
    let plan1 = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    let stopped1 = execute_transfer_plan(
        &runner,
        &plan1,
        &options("dst", Some(TransferStopPoint::AfterWritten)),
        |_| {},
    );
    assert!(stopped1.failed.is_some());

    let src_file1 = find_md_by_uid(&src_dir, &t1.uid);
    let raw1 = std::fs::read_to_string(&src_file1).unwrap();
    std::fs::write(
        &src_file1,
        raw1.replace("Task one original", "Task one updated externally"),
    )
    .unwrap();

    let resume1 = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    let done1 = execute_transfer_plan(&runner, &resume1, &options("dst", None), |_| {});
    assert_eq!(done1.failed, None);
    let dst_app = rig.open_app("dst");
    dst_app.reconcile(now_ms()).unwrap();
    assert_eq!(
        dst_app.get_by_key(&TaskKey::new("DST", 1)).unwrap().title,
        "Task one updated externally"
    );
    let src_app = rig.open_app("src");
    src_app.reconcile(now_ms()).unwrap();
    assert!(!src_app.has_key(&TaskKey::new("SRC", 1)).unwrap());

    // Case 2: BOTH source and target changed externally while open -> refuse, name both, delete nothing.
    let plan2 = rig.plan_for("src", "dst", std::slice::from_ref(&t2.key));
    let stopped2 = execute_transfer_plan(
        &runner,
        &plan2,
        &options("dst", Some(TransferStopPoint::AfterWritten)),
        |_| {},
    );
    assert!(stopped2.failed.is_some());

    let src_file2 = find_md_by_uid(&src_dir, &t2.uid);
    let dst_file2 = find_md_by_uid(&dst_dir, &t2.uid);
    let sraw2 = std::fs::read_to_string(&src_file2).unwrap();
    let draw2 = std::fs::read_to_string(&dst_file2).unwrap();
    std::fs::write(
        &src_file2,
        sraw2.replace("Task two original", "Source edit"),
    )
    .unwrap();
    std::fs::write(
        &dst_file2,
        draw2.replace("Task two original", "Target edit"),
    )
    .unwrap();

    let resume2 = rig.plan_for("src", "dst", std::slice::from_ref(&t2.key));
    let done2 = execute_transfer_plan(&runner, &resume2, &options("dst", None), |_| {});
    let err = done2.failed.expect("both changed must refuse").error;
    assert!(err.contains("src/SRC-2"), "{err}");
    assert!(err.contains("dst/DST-2"), "{err}");
    assert!(src_file2.exists(), "source must not be deleted");
    assert!(dst_file2.exists(), "target must not be deleted");
}

#[test]
fn cancel_open_transfer_cleans_up_and_refuses_unsafe_states() {
    let mut rig = TestRig::new();
    let _src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let runner = rig.runner("src", "dst");

    // 1. Cancel at AfterForwardingRecord removes target copy AND premature forwarding record.
    let t1 = rig.open_app("src").add("Cancel after fwd").unwrap();
    let plan1 = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    let stop1 = execute_transfer_plan(
        &runner,
        &plan1,
        &options("dst", Some(TransferStopPoint::AfterForwardingRecord)),
        |_| {},
    );
    assert!(stop1.failed.is_some());
    assert!(
        !rig.open_app("src")
            .list_transfers()
            .unwrap()
            .records
            .is_empty()
    );

    let intent1 = load_open_transfer(&rig.transfers_dir, &t1.uid)
        .unwrap()
        .unwrap();
    let cancelled = cancel_open_transfer(&runner, &intent1).unwrap();
    assert!(cancelled.removed_target_copy);
    assert!(
        load_open_transfer(&rig.transfers_dir, &t1.uid)
            .unwrap()
            .is_none()
    );
    assert!(
        rig.open_app("src")
            .list_transfers()
            .unwrap()
            .records
            .is_empty()
    );
    let dst_app = rig.open_app("dst");
    dst_app.reconcile(now_ms()).unwrap();
    assert!(dst_app.list(true).unwrap().is_empty());
    // Source is writable again!
    rig.open_app("src")
        .update(
            &t1.key,
            TaskChanges {
                title: Some("Editable again".into()),
                ..Default::default()
            },
        )
        .unwrap();

    // 2. Cancel refused if target copy was edited after write.
    let t2 = rig.open_app("src").add("Cancel edited target").unwrap();
    let plan2 = rig.plan_for("src", "dst", std::slice::from_ref(&t2.key));
    let _ = execute_transfer_plan(
        &runner,
        &plan2,
        &options("dst", Some(TransferStopPoint::AfterWritten)),
        |_| {},
    );
    let intent2 = load_open_transfer(&rig.transfers_dir, &t2.uid)
        .unwrap()
        .unwrap();
    let dst_file2 = find_md_by_uid(&dst_dir, &t2.uid);
    let raw = std::fs::read_to_string(&dst_file2).unwrap();
    std::fs::write(
        &dst_file2,
        raw.replace("Cancel edited target", "Modified in dst"),
    )
    .unwrap();
    let err = cancel_open_transfer(&runner, &intent2)
        .unwrap_err()
        .to_string();
    assert!(err.contains("was changed"), "{err}");

    // 3. Cancel SUCCEEDS even when another task in target depends on the target copy:
    // links are by UID and the source task still holds that UID, so the link stays valid.
    let t3 = rig.open_app("src").add("Cancel with dependent").unwrap();
    let plan3 = rig.plan_for("src", "dst", std::slice::from_ref(&t3.key));
    let _ = execute_transfer_plan(
        &runner,
        &plan3,
        &options("dst", Some(TransferStopPoint::AfterWritten)),
        |_| {},
    );
    let intent3 = load_open_transfer(&rig.transfers_dir, &t3.uid)
        .unwrap()
        .unwrap();
    let dst_app = rig.open_app("dst");
    dst_app.reconcile(now_ms()).unwrap();
    let dep = dst_app.add("Depends on target copy").unwrap();
    let dep_file = find_md_by_uid(&dst_dir, &dep.uid);
    let dep_raw = std::fs::read_to_string(&dep_file).unwrap();
    std::fs::write(
        &dep_file,
        dep_raw.replace(
            "state: todo",
            &format!("state: todo\ndepends_on:\n  - {}", t3.uid.as_str()),
        ),
    )
    .unwrap();
    let cancelled3 = cancel_open_transfer(&runner, &intent3).unwrap();
    assert!(cancelled3.removed_target_copy);
    let dst_app = rig.open_app("dst");
    dst_app.reconcile(now_ms()).unwrap();
    let dep_after = dst_app.get_by_key(&dep.key).unwrap();
    let deps_view = dst_app.task_dependencies(&dep_after).unwrap();
    assert_eq!(deps_view.len(), 1);
    assert_eq!(deps_view[0].project.as_deref(), Some("src"));
    assert_eq!(
        deps_view[0].key.as_deref(),
        Some(t3.key.to_string().as_str())
    );

    // 4. Cancel refused after source is already removed.
    let t4 = rig.open_app("src").add("Cancel after delete").unwrap();
    let plan4 = rig.plan_for("src", "dst", std::slice::from_ref(&t4.key));
    let _ = execute_transfer_plan(
        &runner,
        &plan4,
        &options("dst", Some(TransferStopPoint::AfterSourceRemoved)),
        |_| {},
    );
    let intent4 = load_open_transfer(&rig.transfers_dir, &t4.uid)
        .unwrap()
        .unwrap();
    let err = cancel_open_transfer(&runner, &intent4)
        .unwrap_err()
        .to_string();
    assert!(err.contains("already removed"), "{err}");
}

#[test]
fn open_transfer_blocks_all_source_writes_and_ambiguous_uid_blocks_dependent_claim() {
    let mut rig = TestRig::new();
    let owner_toml = "\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n";
    rig.add_markdown("src", "SRC", owner_toml);
    rig.add_markdown("dst", "DST", owner_toml);
    rig.add_markdown("watcher", "WAT", owner_toml);

    let prereq = rig.open_app("src").add("Prereq task").unwrap();
    let other_src = rig.open_app("src").add("Other source task").unwrap();
    let waiter = rig.open_app("watcher").add("Waiting task").unwrap();
    rig.open_app("watcher")
        .change_dependency(&waiter.key, prereq.uid.as_str(), true)
        .unwrap();

    // Stop transfer halfway (both src and dst hold prereq.uid).
    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&prereq.key));
    let runner = rig.runner("src", "dst");
    let stopped = execute_transfer_plan(
        &runner,
        &plan,
        &options("dst", Some(TransferStopPoint::AfterWritten)),
        |_| {},
    );
    assert!(stopped.failed.is_some());

    // Every source write path on prereq must fail naming the resume command.
    let src_app = rig.open_app("src");
    src_app.reconcile(now_ms()).unwrap();
    let expected_cmd = "cadet --project src transfer SRC-1 --to dst";

    let err_update = src_app
        .update(
            &prereq.key,
            TaskChanges {
                title: Some("Nope".into()),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_update.contains(expected_cmd), "{err_update}");

    let err_mv = src_app
        .move_tasks(std::slice::from_ref(&prereq.key), "doing")
        .unwrap_err()
        .to_string();
    assert!(err_mv.contains(expected_cmd), "{err_mv}");

    let err_done = match src_app.complete_tasks(std::slice::from_ref(&prereq.key), false) {
        Ok(_) => panic!("complete_tasks must refuse open transfer"),
        Err(e) => e.to_string(),
    };
    assert!(err_done.contains(expected_cmd), "{err_done}");

    let err_dep = src_app
        .change_dependency(&prereq.key, &other_src.key.to_string(), true)
        .unwrap_err()
        .to_string();
    assert!(err_dep.contains(expected_cmd), "{err_dep}");

    let err_edit = src_app.edit_text(&prereq.key).unwrap_err().to_string();
    assert!(err_edit.contains(expected_cmd), "{err_edit}");

    let err_rm = src_app.delete(&prereq.key).unwrap_err().to_string();
    assert!(err_rm.contains(expected_cmd), "{err_rm}");

    let err_undo = src_app.undo().unwrap_err().to_string();
    assert!(err_undo.contains(expected_cmd), "{err_undo}");
    assert!(!src_app.can_undo());

    // Claiming prereq itself via update_checked (the exact claim path) is blocked.
    let mut claim_fields = std::collections::BTreeMap::new();
    claim_fields.insert("owner".into(), Some(FieldValue::Str("alice".into())));
    let err_claim_self = src_app
        .update_checked(
            &prereq.key,
            TaskChanges {
                state: Some("doing".into()),
                fields: claim_fields.clone(),
                ..Default::default()
            },
            Some((&prereq.uid, "todo", None)),
        )
        .unwrap_err()
        .to_string();
    assert!(err_claim_self.contains(expected_cmd), "{err_claim_self}");

    // Even when target copy is marked done, waiter in `watcher` cannot be claimed while UID is ambiguous.
    let dst_app = rig.open_app("dst");
    dst_app.reconcile(now_ms()).unwrap();
    dst_app
        .complete_tasks(&[TaskKey::new("DST", 1)], false)
        .unwrap();
    let waiter_app = rig.open_app("watcher");
    waiter_app.reconcile(now_ms()).unwrap();
    let err_claim_waiter = waiter_app
        .update_checked(
            &waiter.key,
            TaskChanges {
                state: Some("doing".into()),
                fields: claim_fields,
                ..Default::default()
            },
            Some((&waiter.uid, "todo", None)),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err_claim_waiter.contains("more than one project")
            || err_claim_waiter.contains("ambiguous"),
        "{err_claim_waiter}"
    );

    // Finish the transfer -> waiter now sees prereq unambiguously done in dst and claim succeeds.
    let resume = rig.plan_for("src", "dst", std::slice::from_ref(&prereq.key));
    let done = execute_transfer_plan(&runner, &resume, &options("dst", None), |_| {});
    assert_eq!(done.failed, None);
    let mut claim_fields = std::collections::BTreeMap::new();
    claim_fields.insert("owner".into(), Some(FieldValue::Str("alice".into())));
    let claimed = rig
        .open_app("watcher")
        .update_checked(
            &waiter.key,
            TaskChanges {
                state: Some("doing".into()),
                fields: claim_fields,
                ..Default::default()
            },
            Some((&waiter.uid, "todo", None)),
        )
        .unwrap();
    assert_eq!(claimed.state, "doing");
}

#[test]
fn transfer_300_tasks_between_400_task_markdown_projects_within_lock_budget() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");

    // Seed 400 markdown task files directly in each project so setup is fast.
    for (dir, prefix) in [(&src_dir, "SRC"), (&dst_dir, "DST")] {
        for i in 1..=400 {
            let uid = TaskUid::generate();
            let content = format!(
                "---\nuid: {}\nkey: {prefix}-{i}\ntitle: Seed task {i}\nstate: todo\n\
                 created: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n",
                uid.as_str()
            );
            std::fs::write(dir.join(format!("{prefix}-{i}-seed-task-{i}.md")), content).unwrap();
        }
    }

    let keys: Vec<TaskKey> = (1..=300).map(|i| TaskKey::new("SRC", i)).collect();
    // Structurally verify preflight reads the task folder once (one find_all, zero per-key get),
    // rather than scanning once per key, and keep a wide wall-clock safety net.
    let get_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let find_all_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let preflight_started = Instant::now();
    {
        let Kind::Markdown { dir, repo } = &rig.spec("src").kind else {
            unreachable!();
        };
        let counting = CountingBackend {
            inner: MarkdownBackend::new(dir.clone()),
            get_calls: Arc::clone(&get_calls),
            find_all_calls: Arc::clone(&find_all_calls),
        };
        let index = SqliteIndex::open(&rig.index_path).unwrap();
        let src_app = App::new(
            Box::new(counting),
            index,
            Some(GitNet::new(repo.clone(), dir.clone())),
            "src".to_string(),
        )
        .with_transfers_dir(rig.transfers_dir.clone());
        src_app.reconcile(now_ms()).unwrap();
        let _cfg = src_app.load_project().unwrap();
        let _transfers = src_app.list_transfers().unwrap();
        let _summaries = src_app.cached_task_summaries().unwrap();
        let loaded = src_app
            .read_tasks_for_transfer_allowing_missing(&keys)
            .unwrap();
        assert_eq!(loaded.len(), 300);
    }
    let preflight_lock = preflight_started.elapsed();
    assert_eq!(
        find_all_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "preflight must read the batch in one find_all pass"
    );
    assert_eq!(
        get_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "preflight must not call backend.get per key"
    );
    assert!(
        preflight_lock < Duration::from_secs(10),
        "preflight source lock hold exceeded safety net: {preflight_lock:?}"
    );

    let plan = rig.plan_for("src", "dst", &keys);
    let runner = rig.runner("src", "dst");

    let started = Instant::now();
    let report = execute_transfer_plan(&runner, &plan, &options("dst", None), |_| {});
    let total = started.elapsed();
    let max_lock = *runner.max_lock.lock().unwrap();
    let target_locks = *runner.target_locks.lock().unwrap();
    let source_locks = *runner.source_locks.lock().unwrap();

    assert_eq!(report.failed, None);
    assert_eq!(report.moved.len(), 300);
    // Structurally verify 300 tasks were split into 15 chunks of 20:
    // 15 target lock holds (1 per chunk) and 30 source lock holds (check + remove per chunk),
    // with each target transfer commit covering at most 20 task files.
    assert_eq!(
        target_locks, 15,
        "expected one target lock hold per 20-task chunk"
    );
    assert_eq!(
        source_locks, 30,
        "expected two source lock holds per 20-task chunk (fresh check + removal)"
    );
    let dst_logs = rig.git_log_messages("dst");
    let transfer_in_commits: Vec<&String> = dst_logs
        .iter()
        .filter(|m| m.starts_with("transfer in "))
        .collect();
    assert_eq!(
        transfer_in_commits.len(),
        15,
        "expected 15 chunk commits in dst, got {}",
        transfer_in_commits.len()
    );
    // Reconcile both afterwards: no large-drop guard, no 60s grace wait, no duplicates.
    let src_app = rig.open_app("src");
    let dst_app = rig.open_app("dst");
    let src_rep = src_app.reconcile(now_ms()).unwrap();
    let dst_rep = dst_app.reconcile(now_ms()).unwrap();
    assert!(src_rep.scan_rejected.is_none());
    assert!(dst_rep.scan_rejected.is_none());
    assert_eq!(src_app.list(true).unwrap().len(), 100);
    assert_eq!(dst_app.list(true).unwrap().len(), 700);
    assert_eq!(src_app.list_transfers().unwrap().records.len(), 300);
    let lock_files: Vec<String> = std::fs::read_dir(&rig.transfers_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        lock_files.len() <= 1,
        "transfers dir should keep at most one fallback lock file, found {}: {lock_files:?}",
        lock_files.len()
    );
    assert!(
        total < Duration::from_secs(120),
        "300-task transfer exceeded safety net: {total:?}"
    );
    assert!(
        max_lock < Duration::from_secs(10),
        "single lock hold exceeded safety net: {max_lock:?}"
    );
    eprintln!(
        "300-task markdown transfer (400->400): preflight_lock={:.0}ms, total={:.2}s, max_lock={:.0}ms, target_locks={target_locks}, source_locks={source_locks}",
        preflight_lock.as_secs_f64() * 1000.0,
        total.as_secs_f64(),
        max_lock.as_secs_f64() * 1000.0
    );
}

#[test]
fn resume_at_written_refuses_when_target_copy_missing_and_keeps_source() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let task = rig.open_app("src").add("Missing target task").unwrap();
    let runner = rig.runner("src", "dst");

    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let stopped = execute_transfer_plan(
        &runner,
        &plan,
        &options("dst", Some(TransferStopPoint::AfterWritten)),
        |_| {},
    );
    assert!(stopped.failed.is_some());

    // Delete the target copy out-of-band before resuming.
    let dst_file = find_md_by_uid(&dst_dir, &task.uid);
    std::fs::remove_file(&dst_file).unwrap();

    // Resuming must refuse rather than deleting the source task!
    let resume = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let report = execute_transfer_plan(&runner, &resume, &options("dst", None), |_| {});
    let err = report
        .failed
        .expect("missing target copy at Written must refuse")
        .error;
    assert!(err.contains("is missing"), "{err}");
    assert!(report.moved.is_empty());

    let src_file = find_md_by_uid(&src_dir, &task.uid);
    assert!(src_file.exists(), "source task must remain intact");
    assert!(
        load_open_transfer(&rig.transfers_dir, &task.uid)
            .unwrap()
            .is_some(),
        "open intent must remain so user can cancel or inspect"
    );
}

#[test]
fn resume_after_target_write_crash_with_both_edited_refuses_without_overwriting_target() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let task = rig.open_app("src").add("Original title").unwrap();
    let runner = rig.runner("src", "dst");

    // Stop at AfterTargetWrite: target exists on disk, intent is still Reserved (target_written_revision == None).
    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let stopped = execute_transfer_plan(
        &runner,
        &plan,
        &options("dst", Some(TransferStopPoint::AfterTargetWrite)),
        |_| {},
    );
    assert!(stopped.failed.is_some());

    // Edit BOTH source and target externally before resuming.
    let src_file = find_md_by_uid(&src_dir, &task.uid);
    let dst_file = find_md_by_uid(&dst_dir, &task.uid);
    let src_raw = std::fs::read_to_string(&src_file).unwrap();
    let dst_raw = std::fs::read_to_string(&dst_file).unwrap();
    std::fs::write(&src_file, src_raw.replace("Original title", "Source edit")).unwrap();
    std::fs::write(&dst_file, dst_raw.replace("Original title", "Target edit")).unwrap();

    let resume = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let report = execute_transfer_plan(&runner, &resume, &options("dst", None), |_| {});
    let err = report
        .failed
        .expect("both edited after target write crash must refuse")
        .error;
    assert!(err.contains("src/SRC-1"), "{err}");
    assert!(err.contains("dst/DST-1"), "{err}");

    // Target edit must NOT have been overwritten, and source must still exist.
    let dst_after = std::fs::read_to_string(&dst_file).unwrap();
    assert!(
        dst_after.contains("Target edit"),
        "target edit was clobbered: {dst_after}"
    );
    assert!(src_file.exists());
}

#[test]
fn mid_chunk_source_changed_failure_still_finalizes_and_reports_moved_siblings() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let src_app = rig.open_app("src");
    let t1 = src_app.add("Sibling one").unwrap();
    let t2 = src_app.add("Sibling two").unwrap();
    let t3 = src_app.add("Sibling three").unwrap();
    let runner = rig.runner("src", "dst");

    // Pre-write all 3 into target via MidChunkSource(0) so all 3 are at Written stage.
    // Instead, stop each at AfterWritten so all 3 intents are Written and ready for chunk source removal.
    for key in [&t1.key, &t2.key, &t3.key] {
        let p = rig.plan_for("src", "dst", std::slice::from_ref(key));
        let s = execute_transfer_plan(
            &runner,
            &p,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        );
        assert!(s.failed.is_some());
    }

    // Edit BOTH source and target of t2 so t2 hits SourceChanged and fails when retried,
    // while t1 and t3 are cleanly removed in the same chunk.
    let src_f2 = find_md_by_uid(&src_dir, &t2.uid);
    let dst_f2 = find_md_by_uid(&dst_dir, &t2.uid);
    std::fs::write(
        &src_f2,
        std::fs::read_to_string(&src_f2)
            .unwrap()
            .replace("Sibling two", "Src edit two"),
    )
    .unwrap();
    std::fs::write(
        &dst_f2,
        std::fs::read_to_string(&dst_f2)
            .unwrap()
            .replace("Sibling two", "Dst edit two"),
    )
    .unwrap();

    // Resume all 3 together in one chunk.
    let plan = rig.plan_for(
        "src",
        "dst",
        &[t1.key.clone(), t2.key.clone(), t3.key.clone()],
    );
    let mut callbacks = Vec::new();
    let report = execute_transfer_plan(&runner, &plan, &options("dst", None), |done| {
        callbacks.push(done.from_key.to_string());
    });

    assert_eq!(
        report.moved.len(),
        2,
        "t1 and t3 must both be reported moved"
    );
    assert_eq!(callbacks, vec!["SRC-1", "SRC-3"]);
    let fail = report.failed.expect("t2 must fail due to both-changed");
    assert_eq!(fail.from_key, TaskKey::new("SRC", 2));

    // t1 and t3 intents must be removed; only t2 intent remains open.
    assert!(
        load_open_transfer(&rig.transfers_dir, &t1.uid)
            .unwrap()
            .is_none()
    );
    assert!(
        load_open_transfer(&rig.transfers_dir, &t3.uid)
            .unwrap()
            .is_none()
    );
    assert!(
        load_open_transfer(&rig.transfers_dir, &t2.uid)
            .unwrap()
            .is_some()
    );
}

#[test]
fn cancel_started_intent_succeeds_even_when_source_disappeared() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    rig.add_markdown("dst", "DST", "");
    let task = rig.open_app("src").add("Disappearing source").unwrap();
    let runner = rig.runner("src", "dst");

    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let stopped = execute_transfer_plan(
        &runner,
        &plan,
        &options("dst", Some(TransferStopPoint::AfterStarted)),
        |_| {},
    );
    assert!(stopped.failed.is_some());

    // Delete source file externally before cancelling (target was never written).
    std::fs::remove_file(find_md_by_uid(&src_dir, &task.uid)).unwrap();

    let intent = load_open_transfer(&rig.transfers_dir, &task.uid)
        .unwrap()
        .unwrap();
    let cancelled = cancel_open_transfer(&runner, &intent).unwrap();
    assert!(!cancelled.removed_target_copy);
    assert!(
        load_open_transfer(&rig.transfers_dir, &task.uid)
            .unwrap()
            .is_none()
    );
}

#[test]
fn concurrent_cancel_and_resume_never_loses_task() {
    // 1. Deterministic ordering A: resume finishes first, then stale cancel must refuse and keep target.
    {
        let mut rig = TestRig::new();
        rig.add_markdown("src", "SRC", "");
        rig.add_markdown("dst", "DST", "");
        let task = rig.open_app("src").add("Stale cancel task").unwrap();
        let runner = rig.runner("src", "dst");
        let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
        assert!(
            execute_transfer_plan(
                &runner,
                &plan,
                &options("dst", Some(TransferStopPoint::AfterWritten)),
                |_| {},
            )
            .failed
            .is_some()
        );
        let stale_intent = load_open_transfer(&rig.transfers_dir, &task.uid)
            .unwrap()
            .unwrap();
        let resume_plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
        assert_eq!(
            execute_transfer_plan(&runner, &resume_plan, &options("dst", None), |_| {}).failed,
            None
        );
        assert!(
            cancel_open_transfer(&runner, &stale_intent).is_err(),
            "stale cancel after resume finished must fail"
        );
        let dst_app = rig.open_app("dst");
        dst_app.reconcile(now_ms()).unwrap();
        assert!(
            dst_app
                .list(true)
                .unwrap()
                .iter()
                .any(|t| t.uid == task.uid.as_str()),
            "target task must survive stale cancel"
        );
    }

    // 2. Deterministic ordering B: cancel finishes first, then stale resume must refuse and keep source.
    {
        let mut rig = TestRig::new();
        rig.add_markdown("src", "SRC", "");
        rig.add_markdown("dst", "DST", "");
        let task = rig.open_app("src").add("Stale resume task").unwrap();
        let runner = rig.runner("src", "dst");
        let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
        assert!(
            execute_transfer_plan(
                &runner,
                &plan,
                &options("dst", Some(TransferStopPoint::AfterWritten)),
                |_| {},
            )
            .failed
            .is_some()
        );
        let intent = load_open_transfer(&rig.transfers_dir, &task.uid)
            .unwrap()
            .unwrap();
        let stale_resume_plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
        cancel_open_transfer(&runner, &intent).unwrap();
        let resumed =
            execute_transfer_plan(&runner, &stale_resume_plan, &options("dst", None), |_| {});
        assert!(
            resumed.failed.is_some(),
            "stale resume after cancel must refuse"
        );
        let src_app = rig.open_app("src");
        let dst_app = rig.open_app("dst");
        src_app.reconcile(now_ms()).unwrap();
        dst_app.reconcile(now_ms()).unwrap();
        assert!(
            src_app
                .list(true)
                .unwrap()
                .iter()
                .any(|t| t.uid == task.uid.as_str())
        );
        assert!(dst_app.list(true).unwrap().is_empty());
    }

    // 3. Live concurrent race: barrier-synchronized cancel vs resume under per-UID lock.
    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    rig.add_markdown("dst", "DST", "");
    let task = rig.open_app("src").add("Race task").unwrap();
    let runner = rig.runner("src", "dst");

    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let stopped = execute_transfer_plan(
        &runner,
        &plan,
        &options("dst", Some(TransferStopPoint::AfterWritten)),
        |_| {},
    );
    assert!(stopped.failed.is_some());

    let intent = load_open_transfer(&rig.transfers_dir, &task.uid)
        .unwrap()
        .unwrap();
    let resume_plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let rig = Arc::new(rig);
    let barrier = Arc::new(std::sync::Barrier::new(2));

    let rig_a = Arc::clone(&rig);
    let bar_a = Arc::clone(&barrier);
    let intent_a = intent.clone();
    let t_cancel = std::thread::spawn(move || {
        let runner = rig_a.runner("src", "dst");
        bar_a.wait();
        cancel_open_transfer(&runner, &intent_a)
    });

    let rig_b = Arc::clone(&rig);
    let bar_b = Arc::clone(&barrier);
    let t_resume = std::thread::spawn(move || {
        let runner = rig_b.runner("src", "dst");
        bar_b.wait();
        execute_transfer_plan(&runner, &resume_plan, &options("dst", None), |_| {})
    });

    let cancel_res = t_cancel.join().unwrap();
    let resume_res = t_resume.join().unwrap();

    // Regardless of which thread won the per-UID lock, the task MUST exist in either src or dst!
    let src_app = rig.open_app("src");
    let dst_app = rig.open_app("dst");
    src_app.reconcile(now_ms()).unwrap();
    dst_app.reconcile(now_ms()).unwrap();
    let in_src = src_app
        .list(true)
        .unwrap()
        .iter()
        .any(|t| t.uid == task.uid.as_str());
    let in_dst = dst_app
        .list(true)
        .unwrap()
        .iter()
        .any(|t| t.uid == task.uid.as_str());
    assert!(
        in_src || in_dst,
        "task lost in cancel/resume race! cancel={cancel_res:?}, resume={resume_res:?}"
    );
    assert!(
        !(in_src && in_dst),
        "expected a clean winner (either cancelled in src or moved to dst), cancel={cancel_res:?}, resume={resume_res:?}"
    );
    // Exactly one of cancel or resume must have succeeded; the loser saw the intent gone and refused cleanly.
    assert_ne!(
        cancel_res.is_ok(),
        resume_res.failed.is_none(),
        "expected exactly one winner: cancel={cancel_res:?}, resume={resume_res:?}"
    );
}

#[test]
fn deleted_index_preserves_reserved_target_key_and_local_db_delta_high_water() {
    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    rig.add_local_db("dst", "DST", "");

    let t1 = rig.open_app("src").add("Reserved target task").unwrap();
    let runner = rig.runner("src", "dst");

    // Stop at AfterReserved: DST-1 is reserved in the open intent, not yet written to dst.
    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    let stopped = execute_transfer_plan(
        &runner,
        &plan,
        &options("dst", Some(TransferStopPoint::AfterReserved)),
        |_| {},
    );
    assert!(stopped.failed.is_some());

    // Delete the SQLite index and add a new task to dst: must get DST-2, never colliding with reserved DST-1.
    if rig.index_path.exists() {
        std::fs::remove_file(&rig.index_path).unwrap();
    }
    let dst_new = rig.open_app("dst").add("Concurrent add in dst").unwrap();
    assert_eq!(dst_new.key, TaskKey::new("DST", 2));

    // Resume t1: it still lands cleanly as DST-1.
    let resume = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    let done = execute_transfer_plan(&runner, &resume, &options("dst", None), |_| {});
    assert_eq!(done.failed, None);
    assert_eq!(done.moved[0].to_key, TaskKey::new("DST", 1));

    // Now move DST-1 and DST-2 away from local-db `dst` to `src`, reconcile delta, delete index, and add -> must get DST-3.
    let back_plan = rig.plan_for(
        "dst",
        "src",
        &[TaskKey::new("DST", 1), TaskKey::new("DST", 2)],
    );
    let back_runner = rig.runner("dst", "src");
    let back = execute_transfer_plan(&back_runner, &back_plan, &options("src", None), |_| {});
    assert_eq!(back.failed, None);
    rig.open_app("dst").reconcile(now_ms()).unwrap();
    if rig.index_path.exists() {
        std::fs::remove_file(&rig.index_path).unwrap();
    }
    let after_del = rig.open_app("dst").add("After index delete").unwrap();
    assert_eq!(after_del.key, TaskKey::new("DST", 3));
}

#[test]
fn transferred_dir_rejects_symlink_non_regular_files_and_unsafe_records() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    rig.add_markdown("dst", "DST", "");

    // 1. TransferRecord::parse_toml rejects control chars and bidi overrides.
    let bad_ctrl = "key = \"SRC-1\"\nuid = \"01ARZ3NDEKTSV4RRFFQ69G5FAV\"\nto_project = \"dst\\u001b[31m\"\nto_key = \"DST-1\"\ntransferred_at = \"2026-01-01T00:00:00Z\"\n";
    assert!(cadet_core::TransferRecord::parse_toml(bad_ctrl).is_err());
    let bad_bidi = "key = \"SRC-1\"\nuid = \"01ARZ3NDEKTSV4RRFFQ69G5FAV\"\nto_project = \"dst\\u202e\"\nto_key = \"DST-1\"\ntransferred_at = \"2026-01-01T00:00:00Z\"\n";
    assert!(cadet_core::TransferRecord::parse_toml(bad_bidi).is_err());

    // 2. Markdown backend flags filename/key mismatch in transferred/.
    let tdir = src_dir.join("transferred");
    std::fs::create_dir_all(&tdir).unwrap();
    std::fs::write(
        tdir.join("SRC-9.toml"),
        "key = \"SRC-1\"\nuid = \"01ARZ3NDEKTSV4RRFFQ69G5FAV\"\nto_project = \"dst\"\nto_key = \"DST-1\"\ntransferred_at = \"2026-01-01T00:00:00Z\"\n",
    )
    .unwrap();
    let listed = MarkdownBackend::new(src_dir.clone())
        .list_transfers()
        .unwrap();
    assert!(listed.records.is_empty());
    assert_eq!(listed.malformed.len(), 1);
    assert!(
        listed.malformed[0].1.contains("does not match"),
        "{:?}",
        listed.malformed
    );
    std::fs::remove_file(tdir.join("SRC-9.toml")).unwrap();

    // 3. Symlinked transferred/ dir is refused on write and flagged on read.
    #[cfg(unix)]
    {
        std::fs::remove_dir(&tdir).unwrap();
        let outside = rig._dir.path().join("outside-dir");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &tdir).unwrap();
        let backend = MarkdownBackend::new(src_dir.clone());
        let err = backend
            .record_transfer(cadet_core::TransferRecord {
                from_key: TaskKey::new("SRC", 1),
                uid: TaskUid::generate(),
                to_project: "dst".into(),
                to_key: TaskKey::new("DST", 1),
                transferred_at: jiff::Timestamp::now(),
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("regular directory"), "{err}");
        let list_err = backend.list_transfers().unwrap_err().to_string();
        assert!(list_err.contains("regular directory"), "{list_err}");
        std::fs::remove_file(&tdir).unwrap();
    }

    // 4. OpenTransfer loader rejects wrong version and uid/filename mismatch.
    std::fs::create_dir_all(&rig.transfers_dir).unwrap();
    let uid = TaskUid::generate();
    let bad_ver = serde_json::json!({
        "version": 99,
        "uid": uid.as_str(),
        "source_project": "src",
        "source_key": "SRC-1",
        "source_revision": "r",
        "target_project": "dst",
        "target_is_remote": false,
        "target_key": "DST-1",
        "stage": "started",
        "created_at": "2026-01-01T00:00:00Z"
    });
    std::fs::write(
        rig.transfers_dir.join(format!("{}.json", uid.as_str())),
        serde_json::to_string(&bad_ver).unwrap(),
    )
    .unwrap();
    assert!(load_open_transfer(&rig.transfers_dir, &uid).is_err());

    let other_uid = TaskUid::generate();
    let mismatched_uid = serde_json::json!({
        "version": 1,
        "uid": other_uid.as_str(),
        "source_project": "src",
        "source_key": "SRC-1",
        "source_revision": "r",
        "target_project": "dst",
        "target_is_remote": false,
        "target_key": "DST-1",
        "stage": "started",
        "created_at": "2026-01-01T00:00:00Z"
    });
    std::fs::write(
        rig.transfers_dir.join(format!("{}.json", uid.as_str())),
        serde_json::to_string(&mismatched_uid).unwrap(),
    )
    .unwrap();
    assert!(load_open_transfer(&rig.transfers_dir, &uid).is_err());
}

#[test]
fn resume_after_target_write_when_target_renumbered_keeps_intent_valid() {
    let mut rig = TestRig::new();
    let _src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let task = rig.open_app("src").add("Renumbered target").unwrap();
    let runner = rig.runner("src", "dst");

    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    assert!(
        execute_transfer_plan(
            &runner,
            &plan,
            &options("dst", Some(TransferStopPoint::AfterTargetWrite)),
            |_| {},
        )
        .failed
        .is_some()
    );

    // Renumber target copy DST-1 -> DST-9 externally before resuming.
    let dst_file = find_md_by_uid(&dst_dir, &task.uid);
    let raw = std::fs::read_to_string(&dst_file).unwrap();
    std::fs::write(&dst_file, raw.replace("key: DST-1", "key: DST-9")).unwrap();

    // Stop again at AfterWritten so intent is persisted with the renumbered key, then verify
    // load_open_transfer accepts it and final resume succeeds reporting DST-9.
    let resume1 = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    assert!(
        execute_transfer_plan(
            &runner,
            &resume1,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let loaded = load_open_transfer(&rig.transfers_dir, &task.uid)
        .unwrap()
        .expect("intent must remain loadable after target renumber");
    assert_eq!(loaded.target_key.as_deref(), Some("DST-9"));
    assert_eq!(loaded.target_task.as_ref().unwrap().key, "DST-9");

    let resume2 = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let done = execute_transfer_plan(&runner, &resume2, &options("dst", None), |_| {});
    assert_eq!(done.failed, None);
    assert_eq!(done.moved[0].to_key, TaskKey::new("DST", 9));
}

#[test]
fn concurrent_fresh_transfers_of_same_task_never_duplicate_uid() {
    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    rig.add_markdown("dst", "DST", "");
    let task = rig.open_app("src").add("Concurrent fresh task").unwrap();

    // Both plans built before either acquires the per-UID lock (both have resuming = None).
    let plan_a = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let plan_b = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    assert!(plan_a.items[0].resuming.is_none());
    assert!(plan_b.items[0].resuming.is_none());

    let rig = Arc::new(rig);
    let barrier = Arc::new(std::sync::Barrier::new(2));

    let rig1 = Arc::clone(&rig);
    let b1 = Arc::clone(&barrier);
    let t1 = std::thread::spawn(move || {
        let runner = rig1.runner("src", "dst");
        b1.wait();
        execute_transfer_plan(&runner, &plan_a, &options("dst", None), |_| {})
    });

    let rig2 = Arc::clone(&rig);
    let b2 = Arc::clone(&barrier);
    let t2 = std::thread::spawn(move || {
        let runner = rig2.runner("src", "dst");
        b2.wait();
        execute_transfer_plan(&runner, &plan_b, &options("dst", None), |_| {})
    });

    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    assert_ne!(
        r1.failed.is_none(),
        r2.failed.is_none(),
        "exactly one concurrent fresh transfer should succeed: r1={r1:?}, r2={r2:?}"
    );

    let dst_app = rig.open_app("dst");
    dst_app.reconcile(now_ms()).unwrap();
    let dst_tasks = dst_app.list(true).unwrap();
    assert_eq!(dst_tasks.len(), 1, "must never create a duplicate UID copy");
    assert_eq!(dst_tasks[0].uid, task.uid.as_str());
    assert_eq!(dst_tasks[0].key, TaskKey::new("DST", 1));
}

#[cfg(unix)]
#[test]
fn unreadable_target_or_source_file_refuses_cancel_and_source_removal_without_losing_intent() {
    use std::os::unix::fs::PermissionsExt;

    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let t1 = rig.open_app("src").add("Unreadable target task").unwrap();
    let t2 = rig.open_app("src").add("Unreadable source task").unwrap();
    let runner = rig.runner("src", "dst");

    // Case 1: target copy becomes unreadable (chmod 000) -> cancel MUST refuse and keep intent.
    let plan1 = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    assert!(
        execute_transfer_plan(
            &runner,
            &plan1,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let intent1 = load_open_transfer(&rig.transfers_dir, &t1.uid)
        .unwrap()
        .unwrap();
    let dst_file1 = find_md_by_uid(&dst_dir, &t1.uid);
    std::fs::set_permissions(&dst_file1, std::fs::Permissions::from_mode(0o000)).unwrap();

    let cancel_err = cancel_open_transfer(&runner, &intent1)
        .unwrap_err()
        .to_string();
    assert!(cancel_err.contains("unreadable"), "{cancel_err}");
    assert!(
        load_open_transfer(&rig.transfers_dir, &t1.uid)
            .unwrap()
            .is_some(),
        "open intent must remain when target file is unreadable"
    );

    // Restore permissions -> cancel now succeeds and removes target copy cleanly.
    std::fs::set_permissions(&dst_file1, std::fs::Permissions::from_mode(0o644)).unwrap();
    let cancelled = cancel_open_transfer(&runner, &intent1).unwrap();
    assert!(cancelled.removed_target_copy);
    assert!(!dst_file1.exists());

    // Case 2: source file becomes unreadable (chmod 000) at Written -> resume MUST refuse
    // instead of treating source as AlreadyRemoved and closing the intent!
    let plan2 = rig.plan_for("src", "dst", std::slice::from_ref(&t2.key));
    assert!(
        execute_transfer_plan(
            &runner,
            &plan2,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let src_file2 = find_md_by_uid(&src_dir, &t2.uid);
    let dst_file2 = find_md_by_uid(&dst_dir, &t2.uid);
    std::fs::set_permissions(&src_file2, std::fs::Permissions::from_mode(0o000)).unwrap();

    let intent2 = load_open_transfer(&rig.transfers_dir, &t2.uid)
        .unwrap()
        .unwrap();
    let target_task2 = intent2.target_task.as_ref().unwrap().to_task().unwrap();
    let resume_plan2 = TransferPlan {
        from_project: "src".into(),
        to_project: "dst".into(),
        target_is_remote: false,
        items: vec![cadet_app::TaskPlan {
            uid: t2.uid.clone(),
            from_key: t2.key.clone(),
            source_revision: cadet_core::Revision::from_raw(intent2.source_revision.clone()),
            source_text: intent2.source_text.clone(),
            source_text_hash: intent2.source_text_hash.clone(),
            source_path: intent2.source_path.clone(),
            dropped_frontmatter_keys: intent2.dropped_frontmatter_keys.clone(),
            title: target_task2.title.clone(),
            source_state: target_task2.state.clone(),
            target_state: target_task2.state.clone(),
            state_mapped: false,
            state_error: None,
            source_priority: target_task2.priority.clone(),
            target_priority: target_task2.priority.clone(),
            priority_mapped: false,
            priority_error: None,
            owner: None,
            compatible_fields: target_task2.fields.clone(),
            dropped_fields: Vec::new(),
            field_errors: Vec::new(),
            frontmatter_errors: Vec::new(),
            missing_required_fields: Vec::new(),
            due_error: None,
            validation_error: None,
            source_task: target_task2,
            resuming: Some(intent2),
            already_moved: None,
        }],
    };
    let res2 = execute_transfer_plan(&runner, &resume_plan2, &options("dst", None), |_| {});
    let err2 = res2
        .failed
        .expect("unreadable source file must refuse instead of AlreadyRemoved")
        .error;
    assert!(err2.contains("unreadable"), "{err2}");
    assert!(
        load_open_transfer(&rig.transfers_dir, &t2.uid)
            .unwrap()
            .is_some(),
        "open intent must remain when source file is unreadable"
    );

    // Restore permissions -> resume finishes cleanly and removes source file.
    std::fs::set_permissions(&src_file2, std::fs::Permissions::from_mode(0o644)).unwrap();
    let done2 = execute_transfer_plan(&runner, &resume_plan2, &options("dst", None), |_| {});
    assert_eq!(done2.failed, None);
    assert!(!src_file2.exists());
    assert!(dst_file2.exists());
}

#[test]
fn markdown_to_markdown_preserves_unmanaged_frontmatter_comments_nested_maps_and_priority_on_resume()
 {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown(
        "src",
        "SRC",
        "[[fields]]\nname = \"drop_me\"\ntype = \"str\"\n",
    );
    let dst_dir = rig.add_markdown("dst", "DST", "");

    let task = rig.open_app("src").add("Rich frontmatter").unwrap();
    let src_file = find_md_by_uid(&src_dir, &task.uid);
    let rich_raw = format!(
        "---\n\
# leading comment that must survive\n\
uid: {}\n\
key: SRC-1\n\
title: Rich frontmatter\n\
state: todo\n\
created: {}\n\
updated: {}\n\
priority: urgent\n\
drop_me: transient\n\
custom_unmanaged: keep-me # inline comment\n\
meta:\n  team: core\n  tier: 1\n\
---\n\
\n\
Body paragraph preserved.\n",
        task.uid.as_str(),
        task.created,
        task.updated
    );
    std::fs::write(&src_file, &rich_raw).unwrap();

    // Stop after Reserved so source_text is loaded from the persisted intent on resume.
    let src_app = rig.open_app("src");
    src_app.reconcile(now_ms()).unwrap();
    let dst_app = rig.open_app("dst");
    dst_app.reconcile(now_ms()).unwrap();
    let (_, tasks) = src_app
        .read_tasks_for_transfer(std::slice::from_ref(&task.key))
        .unwrap();
    let live = tasks.into_iter().next().unwrap();
    let mut plan_item = check_task_compatibility_with_extras(
        &live,
        &src_app.load_project().unwrap(),
        &dst_app.load_project().unwrap(),
        None,
        true,
        &src_app.transfer_extras(&live.uid).unwrap(),
        dst_app.supports_raw_markdown(),
        src_app.read_task_text(&live.uid).unwrap(),
    );
    plan_item.source_path = src_app.task_location_path(&live.uid).unwrap();
    assert!(!plan_item.has_blockers());
    assert_eq!(plan_item.dropped_fields.len(), 1);
    assert_eq!(plan_item.dropped_fields[0].name, "drop_me");

    let plan = TransferPlan {
        from_project: "src".into(),
        to_project: "dst".into(),
        target_is_remote: false,
        items: vec![plan_item],
    };
    let runner = rig.runner("src", "dst");
    let opts_stop = TransferOptions {
        state_override: None,
        priority_override: None,
        drop_fields: true,
        with_sub_tasks: false,
        stop_after: Some(TransferStopPoint::AfterReserved),
    };
    assert!(
        execute_transfer_plan(&runner, &plan, &opts_stop, |_| {})
            .failed
            .is_some()
    );
    let saved_intent = load_open_transfer(&rig.transfers_dir, &task.uid)
        .unwrap()
        .expect("intent at Reserved");
    assert!(
        saved_intent
            .source_text
            .as_deref()
            .unwrap()
            .contains("# leading comment that must survive")
    );

    // Resume from Reserved -> writes preserved text from intent.
    let opts_go = TransferOptions {
        state_override: None,
        priority_override: None,
        drop_fields: true,
        with_sub_tasks: false,
        stop_after: None,
    };
    let done = execute_transfer_plan(&runner, &plan, &opts_go, |_| {});
    assert_eq!(done.failed, None);
    let dst_file = find_md_by_uid(&dst_dir, &task.uid);
    let dst_raw = std::fs::read_to_string(&dst_file).unwrap();
    assert!(dst_raw.contains("key: DST-1"), "{dst_raw}");
    assert!(
        dst_raw.contains("# leading comment that must survive"),
        "{dst_raw}"
    );
    assert!(dst_raw.contains("priority: urgent"), "{dst_raw}");
    assert!(
        dst_raw.contains("custom_unmanaged: keep-me # inline comment"),
        "{dst_raw}"
    );
    assert!(
        dst_raw.contains("meta:\n  team: core\n  tier: 1"),
        "{dst_raw}"
    );
    assert!(!dst_raw.contains("drop_me:"), "{dst_raw}");
    assert!(dst_raw.contains("Body paragraph preserved."), "{dst_raw}");

    // Now check Markdown -> local-db: every unmanaged item is refused without --drop-fields.
    rig.add_local_db("db", "DB", "");
    let db_app = rig.open_app("db");
    db_app.reconcile(now_ms()).unwrap();
    let dst_app2 = rig.open_app("dst");
    dst_app2.reconcile(now_ms()).unwrap();
    let dst_task = dst_app2.get_by_key(&TaskKey::new("DST", 1)).unwrap();
    let extras = dst_app2.transfer_extras(&dst_task.uid).unwrap();
    let refused = check_task_compatibility_with_extras(
        &dst_task,
        &dst_app2.load_project().unwrap(),
        &db_app.load_project().unwrap(),
        None,
        false,
        &extras,
        db_app.supports_raw_markdown(),
        dst_app2.read_task_text(&dst_task.uid).unwrap(),
    );
    assert!(refused.has_blockers());
    let err_names: Vec<&str> = refused
        .field_errors
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    assert!(err_names.contains(&"custom_unmanaged"), "{err_names:?}");
    assert!(err_names.contains(&"meta"), "{err_names:?}");
    assert!(err_names.contains(&"priority"), "{err_names:?}");
    assert!(err_names.contains(&"frontmatter comments"), "{err_names:?}");

    let allowed = check_task_compatibility_with_extras(
        &dst_task,
        &dst_app2.load_project().unwrap(),
        &db_app.load_project().unwrap(),
        None,
        true,
        &extras,
        db_app.supports_raw_markdown(),
        dst_app2.read_task_text(&dst_task.uid).unwrap(),
    );
    assert!(!allowed.has_blockers());
    assert_eq!(allowed.dropped_fields.len(), 4);

    // Local-db undeclared field stored in task_fields is also reported and refused without drop.
    let db_path = match &rig.spec("db").kind {
        Kind::LocalDb { db } => db.clone(),
        _ => unreachable!(),
    };
    let db_task = db_app.add("DB task with ghost field").unwrap();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO task_fields (uid, name, kind, value) VALUES (?1, 'legacy_extra', 'str', 'v1')",
            [db_task.uid.as_str()],
        )
        .unwrap();
    }
    let db_extras = db_app.transfer_extras(&db_task.uid).unwrap();
    assert_eq!(db_extras.len(), 1);
    assert_eq!(db_extras[0].name, "legacy_extra");
    let db_refused = check_task_compatibility_with_extras(
        &db_task,
        &db_app.load_project().unwrap(),
        &dst_app2.load_project().unwrap(),
        None,
        false,
        &db_extras,
        dst_app2.supports_raw_markdown(),
        None,
    );
    assert!(db_refused.has_blockers());
    assert_eq!(db_refused.field_errors[0].name, "legacy_extra");
}

#[test]
fn overlapping_folders_key_mismatch_never_deletes_target_copy_on_resume_or_cancel() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    // Place target folder directly inside source folder.
    let sub_dst = src_dir.join("sub-dst");
    let dst_repo = rig._dir.path().join("git").join("dst.git");
    std::fs::create_dir_all(&sub_dst).unwrap();
    std::fs::write(
        sub_dst.join("project.toml"),
        "[project]\nid = \"dst\"\nname = \"dst\"\nprefix = \"DST\"\n\n\
         [tasks]\nmatch = \"frontmatter\"\n\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\n\
         initial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    rig.projects.push(ProjectSpec {
        id: "dst".into(),
        prefix: "DST".into(),
        kind: Kind::Markdown {
            dir: sub_dst.clone(),
            repo: dst_repo,
        },
    });

    let task = rig.open_app("src").add("Nested target safety").unwrap();
    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let runner = rig.runner("src", "dst");

    // Stop at Written: both source file and target copy (inside src/sub-dst) exist.
    assert!(
        execute_transfer_plan(
            &runner,
            &plan,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let src_file = src_dir.join("nested-target-safety.md");
    let dst_file = find_md_by_uid(&sub_dst, &task.uid);
    assert!(src_file.exists());
    assert!(dst_file.exists());

    // Simulate kill right after source file was deleted and before intent moved to SourceRemoved:
    // Now `src`'s backend.get(uid) scans into `sub-dst` and finds DST-1!
    std::fs::remove_file(&src_file).unwrap();

    // Resume MUST refuse because `src` found DST-1 (not SRC-1) and MUST NOT delete DST-1!
    let intent = load_open_transfer(&rig.transfers_dir, &task.uid)
        .unwrap()
        .unwrap();
    let resume_plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let res = execute_transfer_plan(&runner, &resume_plan, &options("dst", None), |_| {});
    let err = res
        .failed
        .expect("resume must refuse when source lookup finds target key DST-1")
        .error;
    assert!(err.contains("DST-1"), "{err}");
    assert!(dst_file.exists(), "target copy must NEVER be deleted");

    // Cancel MUST ALSO refuse and MUST NOT delete DST-1!
    let cancel_err = cancel_open_transfer(&runner, &intent)
        .expect_err("cancel must refuse when source lookup finds target key DST-1")
        .to_string();
    assert!(cancel_err.contains("DST-1"), "{cancel_err}");
    assert!(
        dst_file.exists(),
        "target copy must NEVER be deleted on cancel"
    );
}

#[test]
fn source_file_with_conflict_markers_at_written_refuses_naming_path_and_keeps_intent() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let task = rig.open_app("src").add("Conflict marked source").unwrap();
    let runner = rig.runner("src", "dst");

    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    assert!(
        execute_transfer_plan(
            &runner,
            &plan,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let src_file = find_md_by_uid(&src_dir, &task.uid);
    let original_src = std::fs::read_to_string(&src_file).unwrap();

    // Inject git conflict markers around the opening fence and uid so MarkdownBackend::get
    // returns None while the file at source_path still exists on disk.
    let conflicted = original_src.replace("---\n", "<<<<<<< HEAD\n---\n");
    std::fs::write(&src_file, conflicted).unwrap();

    let resume_plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let res = execute_transfer_plan(&runner, &resume_plan, &options("dst", None), |_| {});
    let err = res
        .failed
        .expect("conflicted source file still on disk must refuse")
        .error;
    assert!(
        err.contains(src_file.to_str().unwrap()),
        "error must name source_path `{}`: {err}",
        src_file.display()
    );
    assert!(
        load_open_transfer(&rig.transfers_dir, &task.uid)
            .unwrap()
            .is_some(),
        "open transfer intent must stay open while conflicted source file exists"
    );

    // Repairing the source file allows resume to finish cleanly without leaving duplicate copies.
    std::fs::write(&src_file, original_src).unwrap();
    let done = execute_transfer_plan(&runner, &resume_plan, &options("dst", None), |_| {});
    assert_eq!(done.failed, None);
    assert!(!src_file.exists());
    assert!(find_md_by_uid(&dst_dir, &task.uid).exists());
}

#[cfg(unix)]
#[test]
fn unreadable_open_transfer_intent_only_blocks_that_uid_and_reports_in_malformed() {
    use std::os::unix::fs::PermissionsExt;

    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    let app = rig.open_app("src");
    let t1 = app.add("Task with unreadable intent").unwrap();
    let t2 = app.add("Unrelated task").unwrap();

    std::fs::create_dir_all(&rig.transfers_dir).unwrap();
    let bad_path = rig.transfers_dir.join(format!("{}.json", t1.uid.as_str()));
    std::fs::write(&bad_path, "{}").unwrap();
    std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    // load_all_open_transfers collects unreadable intent as malformed instead of failing.
    let (open, malformed) = load_all_open_transfers(&rig.transfers_dir).unwrap();
    assert!(open.is_empty());
    assert_eq!(malformed.len(), 1);
    assert!(malformed[0].0.contains(t1.uid.as_str()));

    // Adding a new task and editing t2 both work!
    let t3 = app.add("New task while intent unreadable").unwrap();
    assert_eq!(t3.key, TaskKey::new("SRC", 3));
    app.move_task(&t2.key, "doing", false).unwrap();

    // Changing t1 itself is refused because load_open_transfer reads <t1.uid>.json.
    assert!(app.move_task(&t1.key, "doing", false).is_err());

    // doctor (open_transfers_for_project) reports the unreadable intent.
    let (_, doc_malformed) = app.open_transfers_for_project().unwrap();
    assert_eq!(doc_malformed.len(), 1);

    std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn check_task_compatibility_rejects_empty_title_before_move() {
    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    rig.add_markdown("dst", "DST", "");
    let src_app = rig.open_app("src");
    let dst_app = rig.open_app("dst");
    let mut task = src_app.add("Temp").unwrap();
    task.title = "   ".into();

    let plan = check_task_compatibility(
        &task,
        &src_app.load_project().unwrap(),
        &dst_app.load_project().unwrap(),
        None,
        false,
    );
    assert!(plan.has_blockers());
    assert!(
        plan.validation_error
            .as_deref()
            .is_some_and(|e| e.to_ascii_lowercase().contains("title")),
        "{:?}",
        plan.validation_error
    );
}

#[test]
fn truncated_target_file_at_reserved_refuses_without_deleting_source() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let src_app = rig.open_app("src");
    let task = src_app.add("Full task").unwrap();
    src_app
        .update(
            &task.key,
            TaskChanges {
                body: Some("First paragraph.\n\nSecond paragraph that must not be lost.\n".into()),
                ..Default::default()
            },
        )
        .unwrap();

    let runner = rig.runner("src", "dst");
    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    assert!(
        execute_transfer_plan(
            &runner,
            &plan,
            &options("dst", Some(TransferStopPoint::AfterReserved)),
            |_| {},
        )
        .failed
        .is_some()
    );

    // Simulate a cut-off target file with valid frontmatter + UID but truncated body.
    let intent = load_open_transfer(&rig.transfers_dir, &task.uid)
        .unwrap()
        .unwrap();
    let planned = intent.target_task.as_ref().unwrap().to_task().unwrap();
    let cut_off = format!(
        "---\nuid: {}\nkey: DST-1\ntitle: Full task\nstate: todo\ncreated: {}\nupdated: {}\n---\n\nFirst para",
        planned.uid.as_str(),
        planned.created,
        planned.updated,
    );
    std::fs::write(dst_dir.join("full-task.md"), cut_off).unwrap();

    let resume = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let res = execute_transfer_plan(&runner, &resume, &options("dst", None), |_| {});
    let err = res
        .failed
        .expect("cut-off target file at Reserved must refuse")
        .error;
    assert!(err.contains("does not match the planned transfer"), "{err}");
    // Source file must still exist intact!
    assert!(find_md_by_uid(&src_dir, &task.uid).exists());
    let still_open = load_open_transfer(&rig.transfers_dir, &task.uid)
        .unwrap()
        .unwrap();
    assert_eq!(still_open.stage, TransferStage::Reserved);
}

#[test]
fn shell_quoting_and_cancel_leave_copy_work_when_target_is_gone() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    // Test shell quoting on state with spaces.
    let task = rig.open_app("src").add("Leave copy test").unwrap();
    let runner = rig.runner("src", "dst");
    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&task.key));
    let opts = TransferOptions {
        state_override: Some("in progress".into()),
        priority_override: None,
        drop_fields: false,
        with_sub_tasks: false,
        stop_after: Some(TransferStopPoint::AfterWritten),
    };
    assert!(
        execute_transfer_plan(&runner, &plan, &opts, |_| {})
            .failed
            .is_some()
    );
    let intent = load_open_transfer(&rig.transfers_dir, &task.uid)
        .unwrap()
        .unwrap();
    assert!(
        intent.resume_command().contains("--state 'in progress'"),
        "{}",
        intent.resume_command()
    );
    assert!(
        intent
            .cancel_leave_copy_command()
            .contains("--cancel --leave-copy SRC-1"),
        "{}",
        intent.cancel_leave_copy_command()
    );

    // Delete the target folder entirely -> normal cancel fails naming --cancel --leave-copy.
    std::fs::remove_dir_all(&dst_dir).unwrap();
    let err = cancel_open_transfer(&runner, &intent)
        .expect_err("normal cancel must fail when target folder is gone")
        .to_string();
    assert!(err.contains("--cancel --leave-copy"), "{err}");

    // --cancel --leave-copy closes the intent and unlocks the source task.
    let cancelled = cancel_open_transfer_with_options(&runner, &intent, true).unwrap();
    assert!(cancelled.left_target_copy);
    assert!(!cancelled.removed_target_copy);
    assert!(
        load_open_transfer(&rig.transfers_dir, &task.uid)
            .unwrap()
            .is_none()
    );
    assert!(find_md_by_uid(&src_dir, &task.uid).exists());
    rig.open_app("src")
        .move_task(&task.key, "doing", false)
        .unwrap();
}

#[test]
fn unmanaged_markdown_edits_while_open_are_never_lost_across_all_four_cases_and_md_to_local_db() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    rig.add_local_db("db", "DB", "");
    let runner_md = rig.runner("src", "dst");

    let write_extra = |dir: &Path, uid: &TaskUid, extra_line: &str| {
        let path = find_md_by_uid(dir, uid);
        let raw = std::fs::read_to_string(&path).unwrap();
        let updated = raw.replace(
            "priority: normal",
            &format!("priority: normal\n{extra_line}"),
        );
        assert_ne!(updated, raw);
        std::fs::write(&path, updated).unwrap();
        path
    };

    // Case 1 (md -> md): source `estimate: 1` -> `estimate: 100` while stopped at Written.
    let t1 = rig.open_app("src").add("Case one").unwrap();
    let src1 = write_extra(&src_dir, &t1.uid, "estimate: 1");
    let plan1 = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    assert!(
        execute_transfer_plan(
            &runner_md,
            &plan1,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let raw1 = std::fs::read_to_string(&src1).unwrap();
    std::fs::write(&src1, raw1.replace("estimate: 1", "estimate: 100")).unwrap();
    let resume1 = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    let done1 = execute_transfer_plan(&runner_md, &resume1, &options("dst", None), |_| {});
    assert_eq!(done1.failed, None);
    assert!(!src1.exists());
    let dst1_raw = std::fs::read_to_string(find_md_by_uid(&dst_dir, &t1.uid)).unwrap();
    assert!(dst1_raw.contains("estimate: 100"), "{dst1_raw}");

    // Case 2 (md -> md): source `estimate: 2` -> `estimate: 2 # agreed with Eva` while at Written.
    let t2 = rig.open_app("src").add("Case two").unwrap();
    let src2 = write_extra(&src_dir, &t2.uid, "estimate: 2");
    let plan2 = rig.plan_for("src", "dst", std::slice::from_ref(&t2.key));
    assert!(
        execute_transfer_plan(
            &runner_md,
            &plan2,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let raw2 = std::fs::read_to_string(&src2).unwrap();
    std::fs::write(
        &src2,
        raw2.replace("estimate: 2", "estimate: 2 # agreed with Eva"),
    )
    .unwrap();
    let resume2 = rig.plan_for("src", "dst", std::slice::from_ref(&t2.key));
    let done2 = execute_transfer_plan(&runner_md, &resume2, &options("dst", None), |_| {});
    assert_eq!(done2.failed, None);
    assert!(!src2.exists());
    let dst2_raw = std::fs::read_to_string(find_md_by_uid(&dst_dir, &t2.uid)).unwrap();
    assert!(
        dst2_raw.contains("estimate: 2 # agreed with Eva"),
        "{dst2_raw}"
    );

    // Case 3 (md -> md): copy `estimate: 4` -> `estimate: 400`, then `--cancel` MUST refuse.
    let t3 = rig.open_app("src").add("Case three").unwrap();
    write_extra(&src_dir, &t3.uid, "estimate: 4");
    let plan3 = rig.plan_for("src", "dst", std::slice::from_ref(&t3.key));
    assert!(
        execute_transfer_plan(
            &runner_md,
            &plan3,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let dst3 = find_md_by_uid(&dst_dir, &t3.uid);
    let dst3_raw = std::fs::read_to_string(&dst3).unwrap();
    std::fs::write(&dst3, dst3_raw.replace("estimate: 4", "estimate: 400")).unwrap();
    let intent3 = load_open_transfer(&rig.transfers_dir, &t3.uid)
        .unwrap()
        .unwrap();
    let cancel_err = cancel_open_transfer(&runner_md, &intent3)
        .expect_err("cancel must refuse when copy unmanaged key was edited")
        .to_string();
    assert!(
        cancel_err.contains("was changed after the transfer wrote it"),
        "{cancel_err}"
    );
    assert!(dst3.exists());
    assert!(
        std::fs::read_to_string(&dst3)
            .unwrap()
            .contains("estimate: 400")
    );
    // Clean up intent3 via --leave-copy so it doesn't interfere with later steps.
    cancel_open_transfer_with_options(&runner_md, &intent3, true).unwrap();

    // Case 4 (md -> md): copy `estimate: 5` -> `estimate: 500` AND source title changed -> MUST refuse.
    let t4 = rig.open_app("src").add("Case four").unwrap();
    let src4 = write_extra(&src_dir, &t4.uid, "estimate: 5");
    let plan4 = rig.plan_for("src", "dst", std::slice::from_ref(&t4.key));
    assert!(
        execute_transfer_plan(
            &runner_md,
            &plan4,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let dst4 = find_md_by_uid(&dst_dir, &t4.uid);
    let dst4_raw = std::fs::read_to_string(&dst4).unwrap();
    std::fs::write(&dst4, dst4_raw.replace("estimate: 5", "estimate: 500")).unwrap();
    let src4_raw = std::fs::read_to_string(&src4).unwrap();
    std::fs::write(
        &src4,
        src4_raw.replace("title: \"Case four\"", "title: \"Case four edited\""),
    )
    .unwrap();
    let resume4 = rig.plan_for("src", "dst", std::slice::from_ref(&t4.key));
    let res4 = execute_transfer_plan(&runner_md, &resume4, &options("dst", None), |_| {});
    let err4 = res4
        .failed
        .expect("both source title and target unmanaged key changed must refuse")
        .error;
    assert!(err4.contains("both"), "{err4}");
    assert!(src4.exists(), "source must not be deleted");
    assert!(
        std::fs::read_to_string(&dst4)
            .unwrap()
            .contains("estimate: 500"),
        "target edit estimate: 500 must not be overwritten"
    );

    // Case 1 (md -> local-db): no source_text in intent, only source_text_hash.
    // Adding `estimate: 100` to source while stopped at Written without --drop-fields MUST refuse!
    let runner_db = rig.runner("src", "db");
    let t5 = rig.open_app("src").add("Case five md to db").unwrap();
    let plan5 = rig.plan_for("src", "db", std::slice::from_ref(&t5.key));
    assert!(
        execute_transfer_plan(
            &runner_db,
            &plan5,
            &options("db", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let intent5 = load_open_transfer(&rig.transfers_dir, &t5.uid)
        .unwrap()
        .unwrap();
    assert!(intent5.source_text.is_none());
    assert!(intent5.source_text_hash.is_some());

    let src5 = write_extra(&src_dir, &t5.uid, "estimate: 100");
    let resume5 = rig.plan_for("src", "db", std::slice::from_ref(&t5.key));
    let res5 = execute_transfer_plan(&runner_db, &resume5, &options("db", None), |_| {});
    let err5 = res5
        .failed
        .expect("md->local-db must refuse when source gains an extra key without --drop-fields")
        .error;
    assert!(err5.contains("estimate"), "{err5}");
    assert!(src5.exists(), "source must not be deleted");

    // Same for md -> local-db WITH --drop-fields: editing `estimate: 1` -> `estimate: 100`
    // triggers source-changed check, accepts dropping `estimate`, and finishes cleanly.
    let t6 = rig.open_app("src").add("Case six md to db drop").unwrap();
    let src6 = write_extra(&src_dir, &t6.uid, "estimate: 1");
    let src_app = rig.open_app("src");
    src_app.reconcile(now_ms()).unwrap();
    let db_app = rig.open_app("db");
    db_app.reconcile(now_ms()).unwrap();
    let live6 = src_app.get_by_key(&t6.key).unwrap();
    let mut item6 = check_task_compatibility_with_extras(
        &live6,
        &src_app.load_project().unwrap(),
        &db_app.load_project().unwrap(),
        None,
        true,
        &src_app.transfer_extras(&live6.uid).unwrap(),
        db_app.supports_raw_markdown(),
        src_app.read_task_text(&live6.uid).unwrap(),
    );
    item6.source_path = src_app.task_location_path(&live6.uid).unwrap();
    let plan6 = TransferPlan {
        from_project: "src".into(),
        to_project: "db".into(),
        target_is_remote: false,
        items: vec![item6],
    };
    let opts_drop_stop = TransferOptions {
        state_override: None,
        priority_override: None,
        drop_fields: true,
        with_sub_tasks: false,
        stop_after: Some(TransferStopPoint::AfterWritten),
    };
    assert!(
        execute_transfer_plan(&runner_db, &plan6, &opts_drop_stop, |_| {})
            .failed
            .is_some()
    );
    let raw6 = std::fs::read_to_string(&src6).unwrap();
    std::fs::write(
        &src6,
        raw6.replace("estimate: 1", "estimate: 100\nextra_added: hi"),
    )
    .unwrap();
    let opts_drop_go = TransferOptions {
        state_override: None,
        priority_override: None,
        drop_fields: true,
        with_sub_tasks: false,
        stop_after: None,
    };
    let done6 = execute_transfer_plan(&runner_db, &plan6, &opts_drop_go, |_| {});
    assert_eq!(done6.failed, None);
    assert!(!src6.exists());
    assert!(
        done6.moved[0]
            .dropped_fields
            .contains(&"estimate".to_string())
            && done6.moved[0]
                .dropped_fields
                .contains(&"extra_added".to_string()),
        "{:?}",
        done6.moved[0].dropped_fields
    );
}

#[test]
fn splice_preview_mismatch_refuses_before_writing_intent_or_target() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let task = rig
        .open_app("src")
        .add("Duplicate key splice check")
        .unwrap();
    let src_file = find_md_by_uid(&src_dir, &task.uid);
    let raw = std::fs::read_to_string(&src_file).unwrap();
    // Two `key:` lines: `splice` edits the first while `parse_frontmatter` reads the last!
    let dup_key_raw = raw.replace("key: SRC-1\n", "key: SRC-1\nkey: SRC-1\n");
    assert_ne!(dup_key_raw, raw);
    std::fs::write(&src_file, &dup_key_raw).unwrap();

    // Even if a caller bypasses `transfer_extras` and passes a `TaskPlan` with no blockers,
    // `verify_markdown_transfer_plan` catches the mismatch BEFORE writing any intent or target file.
    let src_app = rig.open_app("src");
    src_app.reconcile(now_ms()).unwrap();
    let dst_app = rig.open_app("dst");
    dst_app.reconcile(now_ms()).unwrap();
    let live = src_app.get_by_key(&task.key).unwrap();
    let mut item = check_task_compatibility_with_extras(
        &live,
        &src_app.load_project().unwrap(),
        &dst_app.load_project().unwrap(),
        None,
        false,
        &[],
        true,
        Some(dup_key_raw),
    );
    item.source_path = src_app.task_location_path(&live.uid).unwrap();
    assert!(!item.has_blockers());

    let plan = TransferPlan {
        from_project: "src".into(),
        to_project: "dst".into(),
        target_is_remote: false,
        items: vec![item],
    };
    let runner = rig.runner("src", "dst");
    let res = execute_transfer_plan(&runner, &plan, &options("dst", None), |_| {});
    let err = res
        .failed
        .expect("in-memory splice mismatch must refuse before writing intent")
        .error;
    assert!(err.contains("spliced Markdown"), "{err}");
    assert!(
        load_open_transfer(&rig.transfers_dir, &task.uid)
            .unwrap()
            .is_none(),
        "no open transfer intent may be written on splice mismatch"
    );
    assert!(
        dst_app.list(true).unwrap().is_empty(),
        "no target copy may exist on splice mismatch"
    );
    let _ = dst_dir;
}

#[test]
fn replaced_source_path_with_different_task_allows_finish_and_clean_cancel_refusal() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");
    let t1 = rig.open_app("src").add("Same title").unwrap();
    let runner = rig.runner("src", "dst");

    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    assert!(
        execute_transfer_plan(
            &runner,
            &plan,
            &options("dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let old_path = find_md_by_uid(&src_dir, &t1.uid);
    assert_eq!(old_path, src_dir.join("same-title.md"));

    // Simulate crash right after source file was deleted, followed by `add "Same title"`
    // creating a BRAND NEW task SRC-2 at the exact same path `same-title.md`.
    std::fs::remove_file(&old_path).unwrap();
    let t2 = rig.open_app("src").add("Same title").unwrap();
    assert_ne!(t2.uid, t1.uid);
    let new_path = find_md_by_uid(&src_dir, &t2.uid);
    assert_eq!(new_path, old_path);

    // 1. Cancel must refuse because t1 is gone (pointing to finish), NOT complain about
    //    `same-title.md` or tell the user to remove `t2`'s file.
    let intent = load_open_transfer(&rig.transfers_dir, &t1.uid)
        .unwrap()
        .unwrap();
    let cancel_err = cancel_open_transfer(&runner, &intent)
        .expect_err("cancel must refuse when original task is already gone")
        .to_string();
    assert!(cancel_err.contains("no longer in `src`"), "{cancel_err}");
    assert!(
        !cancel_err.contains("same-title.md"),
        "cancel error must not tell user to remove different task's file: {cancel_err}"
    );
    assert!(new_path.exists());

    // 2. Finish must succeed (AlreadyRemoved), close intent, record forwarding, and leave t2 intact!
    let resume = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    let done = execute_transfer_plan(&runner, &resume, &options("dst", None), |_| {});
    assert_eq!(done.failed, None);
    assert!(
        load_open_transfer(&rig.transfers_dir, &t1.uid)
            .unwrap()
            .is_none()
    );
    assert!(find_md_by_uid(&dst_dir, &t1.uid).exists());
    // t2 at `same-title.md` is completely untouched!
    let src_app = rig.open_app("src");
    src_app.reconcile(now_ms()).unwrap();
    let still_t2 = src_app.get_by_key(&t2.key).unwrap();
    assert_eq!(still_t2.uid, t2.uid);
    assert_eq!(find_md_by_uid(&src_dir, &t2.uid), old_path);
}

#[derive(Clone, Default)]
struct RemoteFaults {
    supports_transfer: bool,
    fail_next_key: bool,
    drop_after_put: bool,
    drop_before_put: bool,
    fail_get_on_call: Option<usize>,
    fail_delete_unavailable: bool,
    reallocate_on_key_collision: bool,
    edit_after_put_title: Option<String>,
    corrupt_after_put_title: Option<String>,
    delete_after_put: bool,
    lookup_responses: BTreeMap<TaskKey, RemoteTransferLookup>,
}

#[derive(Default)]
struct RemoteCounts {
    load_project: usize,
    load_project_fresh: usize,
    next_key: usize,
    put: usize,
    get: usize,
    delete: usize,
    lookup: usize,
}

#[derive(Clone)]
struct MockRemoteState {
    backend: Arc<MarkdownBackend>,
    next_num: Arc<std::sync::Mutex<u32>>,
    faults: Arc<std::sync::Mutex<RemoteFaults>>,
    counts: Arc<std::sync::Mutex<RemoteCounts>>,
}

struct MockRemoteBackend {
    state: MockRemoteState,
}

impl MockRemoteState {
    fn new(dir: PathBuf) -> Self {
        Self {
            backend: Arc::new(MarkdownBackend::new(dir)),
            next_num: Arc::new(std::sync::Mutex::new(0)),
            faults: Arc::new(std::sync::Mutex::new(RemoteFaults {
                supports_transfer: true,
                reallocate_on_key_collision: true,
                ..Default::default()
            })),
            counts: Arc::new(std::sync::Mutex::new(RemoteCounts::default())),
        }
    }

    fn backend(&self) -> Box<dyn Backend> {
        Box::new(MockRemoteBackend {
            state: self.clone(),
        })
    }
}

impl Backend for MockRemoteBackend {
    fn capabilities(&self) -> cadet_core::SourceCapabilities {
        self.state.backend.capabilities()
    }

    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        self.state.counts.lock().unwrap().load_project += 1;
        self.state.backend.load_project()
    }

    fn load_project_fresh_for_transfer(&self) -> Result<(ProjectConfig, bool), BackendError> {
        self.state.counts.lock().unwrap().load_project_fresh += 1;
        let cfg = self.state.backend.load_project()?;
        let supports = self.state.faults.lock().unwrap().supports_transfer;
        Ok((cfg, supports))
    }

    fn save_project(&self, cfg: ProjectConfig) -> Result<(), BackendError> {
        self.state.backend.save_project(cfg)
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        let call_no = {
            let mut c = self.state.counts.lock().unwrap();
            c.get += 1;
            c.get
        };
        if self.state.faults.lock().unwrap().fail_get_on_call == Some(call_no) {
            return Err(BackendError::Unavailable(
                "simulated disconnect on get".into(),
            ));
        }
        self.state.backend.get(uid)
    }

    fn put(
        &self,
        mut task: Task,
        expected: Option<Revision>,
        options: PutOptions,
    ) -> Result<Revision, BackendError> {
        self.state.counts.lock().unwrap().put += 1;
        let (drop_before, drop_after, realloc, edit_title, corrupt_title, del_after) = {
            let mut f = self.state.faults.lock().unwrap();
            let before = std::mem::take(&mut f.drop_before_put);
            let after = std::mem::take(&mut f.drop_after_put);
            let realloc = f.reallocate_on_key_collision;
            let edit_title = f.edit_after_put_title.take();
            let corrupt_title = f.corrupt_after_put_title.take();
            let del_after = std::mem::take(&mut f.delete_after_put);
            (before, after, realloc, edit_title, corrupt_title, del_after)
        };
        if drop_before {
            return Err(BackendError::Unavailable(
                "dropped before put landed".into(),
            ));
        }
        if expected.is_none() && options.transfer_from.is_some() {
            if let Some(existing) = self.state.backend.get(task.uid.clone())? {
                let mut probe = task.clone();
                probe.key = existing.key.clone();
                if existing.key.prefix == task.key.prefix && revision(&probe) == revision(&existing)
                {
                    return Ok(revision(&existing));
                }
                return Err(BackendError::RevisionMismatch);
            }
            if realloc {
                let ChangeSet::Snapshot { tasks, .. } = self.state.backend.scan(None)? else {
                    unreachable!();
                };
                if tasks.values().any(|t| t.key == task.key) {
                    let mut num = self.state.next_num.lock().unwrap();
                    let max_existing = tasks
                        .values()
                        .filter(|t| t.key.prefix == task.key.prefix)
                        .map(|t| t.key.number)
                        .max()
                        .unwrap_or(0);
                    *num = (*num).max(max_existing) + 1;
                    task.key = TaskKey::new(task.key.prefix.clone(), *num);
                }
            }
        }
        let rev = self.state.backend.put(task.clone(), expected, options)?;
        if let Some(new_title) = edit_title {
            let mut edited = self.state.backend.get(task.uid.clone())?.unwrap();
            edited.title = new_title;
            edited.updated = jiff::Timestamp::from_second(edited.updated.as_second() + 1).unwrap();
            self.state
                .backend
                .put(edited, Some(rev.clone()), PutOptions::default())?;
        }
        if let Some(bad_title) = corrupt_title {
            let mut bad = self.state.backend.get(task.uid.clone())?.unwrap();
            bad.title = bad_title;
            // Intentionally keep the exact same `updated` timestamp to simulate a corrupt store.
            self.state
                .backend
                .put(bad, Some(rev.clone()), PutOptions::default())?;
        }
        if del_after {
            self.state.backend.delete(task.uid.clone(), None)?;
        }
        if drop_after {
            return Err(BackendError::Unavailable(
                "dropped answer after put landed".into(),
            ));
        }
        Ok(rev)
    }

    fn delete(&self, uid: TaskUid, expected: Option<Revision>) -> Result<(), BackendError> {
        self.delete_with_expected_key(uid, expected, None)
    }

    fn delete_with_expected_key(
        &self,
        uid: TaskUid,
        expected: Option<Revision>,
        expected_key: Option<TaskKey>,
    ) -> Result<(), BackendError> {
        self.state.counts.lock().unwrap().delete += 1;
        if self.state.faults.lock().unwrap().fail_delete_unavailable {
            return Err(BackendError::Unavailable(
                "server unreachable on delete".into(),
            ));
        }
        let Some(existing) = self.state.backend.get(uid.clone())? else {
            return Err(BackendError::NotFound);
        };
        if let Some(want_key) = expected_key
            && existing.key != want_key
        {
            return Err(BackendError::Refused(format!(
                "task is stored as {}, not {want_key} (it may come from another move)",
                existing.key
            )));
        }
        if let Some(exp) = &expected
            && &revision(&existing) != exp
        {
            return Err(BackendError::RevisionMismatch);
        }
        self.state.backend.delete(uid, expected)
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

    fn scan(&self, since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        self.state.backend.scan(since)
    }

    fn allocate_key_number(&self, _prefix: String) -> Result<Option<u32>, BackendError> {
        self.state.counts.lock().unwrap().next_key += 1;
        if self.state.faults.lock().unwrap().fail_next_key {
            return Err(BackendError::Unavailable(
                "simulated disconnect before write".into(),
            ));
        }
        let mut n = self.state.next_num.lock().unwrap();
        *n += 1;
        Ok(Some(*n))
    }

    fn has_authoritative_snapshots(&self) -> bool {
        true
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn lookup_remote_transfer(
        &self,
        key: &TaskKey,
    ) -> Result<Option<RemoteTransferLookup>, BackendError> {
        self.state.counts.lock().unwrap().lookup += 1;
        Ok(self
            .state
            .faults
            .lock()
            .unwrap()
            .lookup_responses
            .get(key)
            .cloned())
    }
}

struct MockRemoteRunner<'a> {
    rig: &'a TestRig,
    source_id: String,
    target_id: String,
    remote: MockRemoteState,
    cached_target_cfg: Option<ProjectConfig>,
}

impl TransferRunner for MockRemoteRunner<'_> {
    fn transfers_dir(&self) -> &Path {
        &self.rig.transfers_dir
    }

    fn target_config(&self) -> Option<&ProjectConfig> {
        self.cached_target_cfg.as_ref()
    }

    fn with_source<T>(&self, f: impl FnOnce(&App) -> Result<T, AppError>) -> Result<T, AppError> {
        let app = self.rig.open_app(&self.source_id);
        f(&app)
    }

    fn with_target<T>(&self, f: impl FnOnce(&App) -> Result<T, AppError>) -> Result<T, AppError> {
        let idx = SqliteIndex::open(&self.rig.index_path).unwrap();
        let app = App::new(self.remote.backend(), idx, None, self.target_id.clone())
            .with_transfers_dir(self.rig.transfers_dir.clone());
        f(&app)
    }
}

fn remote_plan_for(
    rig: &TestRig,
    source_id: &str,
    target_id: &str,
    dst_cfg: &ProjectConfig,
    keys: &[TaskKey],
) -> TransferPlan {
    let src_app = rig.open_app(source_id);
    src_app.reconcile(now_ms()).unwrap();
    let src_cfg = src_app.load_project().unwrap();
    let (_, tasks) = src_app.read_tasks_for_transfer(keys).unwrap();
    let mut items = Vec::new();
    for task in tasks {
        let open = load_open_transfer(&rig.transfers_dir, &task.uid).unwrap();
        let mut item = check_task_compatibility_with_extras(
            &task,
            &src_cfg,
            dst_cfg,
            None,
            false,
            &src_app.transfer_extras(&task.uid).unwrap(),
            false,
            src_app.read_task_text(&task.uid).unwrap(),
        );
        item.source_path = src_app.task_location_path(&task.uid).unwrap();
        item.resuming = open;
        items.push(item);
    }
    let order = topological_order(&items);
    let ordered = order.into_iter().map(|i| items[i].clone()).collect();
    TransferPlan {
        from_project: source_id.into(),
        to_project: target_id.into(),
        target_is_remote: true,
        items: ordered,
    }
}

#[test]
fn remote_transfer_lost_connection_before_during_and_after_write_and_server_edit_in_between() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig._dir.path().join("remote-dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("project.toml"),
        "[project]\nid = \"studio/dst\"\nname = \"dst\"\nprefix = \"DST\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(dst_dir.clone());
    let dst_cfg = remote.backend.load_project().unwrap();
    let runner = MockRemoteRunner {
        rig: &rig,
        source_id: "src".into(),
        target_id: "studio/dst".into(),
        remote: remote.clone(),
        cached_target_cfg: Some(dst_cfg.clone()),
    };

    let src_app = rig.open_app("src");
    let t1 = src_app.add("Lost before write").unwrap();
    let t2 = src_app.add("Lost during put after store").unwrap();
    let t3 = src_app.add("Lost during put before store").unwrap();
    let t4 = src_app.add("Lost between put and source delete").unwrap();
    let t5 = src_app.add("Copy deleted before source delete").unwrap();
    let t6 = src_app
        .add("Edited on server before source delete")
        .unwrap();

    // 1) Connection lost BEFORE write (POST /next-key fails) -> stays Started, retry finishes.
    remote.faults.lock().unwrap().fail_next_key = true;
    let r1 = execute_transfer_plan(
        &runner,
        &remote_plan_for(
            &rig,
            "src",
            "studio/dst",
            &dst_cfg,
            std::slice::from_ref(&t1.key),
        ),
        &options("studio/dst", None),
        |_| {},
    );
    assert!(r1.failed.is_some());
    assert_eq!(
        load_open_transfer(&rig.transfers_dir, &t1.uid)
            .unwrap()
            .unwrap()
            .stage,
        TransferStage::Started
    );
    assert!(find_md_by_uid(&src_dir, &t1.uid).exists());
    remote.faults.lock().unwrap().fail_next_key = false;
    let r1_ok = execute_transfer_plan(
        &runner,
        &remote_plan_for(
            &rig,
            "src",
            "studio/dst",
            &dst_cfg,
            std::slice::from_ref(&t1.key),
        ),
        &options("studio/dst", None),
        |_| {},
    );
    assert_eq!(r1_ok.failed, None);
    assert_eq!(r1_ok.moved[0].to_key, TaskKey::new("DST", 1));

    // 2) Connection lost DURING PUT AFTER server stored -> stays Reserved, retry sees existing copy without minting a new key!
    remote.faults.lock().unwrap().drop_after_put = true;
    let r2 = execute_transfer_plan(
        &runner,
        &remote_plan_for(
            &rig,
            "src",
            "studio/dst",
            &dst_cfg,
            std::slice::from_ref(&t2.key),
        ),
        &options("studio/dst", None),
        |_| {},
    );
    assert!(r2.failed.is_some());
    assert_eq!(
        load_open_transfer(&rig.transfers_dir, &t2.uid)
            .unwrap()
            .unwrap()
            .stage,
        TransferStage::Reserved
    );
    assert!(find_md_by_uid(&src_dir, &t2.uid).exists());
    let next_before_retry = remote.counts.lock().unwrap().next_key;
    let put_before_retry = remote.counts.lock().unwrap().put;
    let r2_ok = execute_transfer_plan(
        &runner,
        &remote_plan_for(
            &rig,
            "src",
            "studio/dst",
            &dst_cfg,
            std::slice::from_ref(&t2.key),
        ),
        &options("studio/dst", None),
        |_| {},
    );
    assert_eq!(r2_ok.failed, None);
    assert_eq!(r2_ok.moved[0].to_key, TaskKey::new("DST", 2));
    assert_eq!(remote.counts.lock().unwrap().next_key, next_before_retry);
    assert_eq!(remote.counts.lock().unwrap().put, put_before_retry);

    // 3) Connection lost DURING PUT BEFORE server stored -> stays Reserved, retry writes with reserved key.
    remote.faults.lock().unwrap().drop_before_put = true;
    let r3 = execute_transfer_plan(
        &runner,
        &remote_plan_for(
            &rig,
            "src",
            "studio/dst",
            &dst_cfg,
            std::slice::from_ref(&t3.key),
        ),
        &options("studio/dst", None),
        |_| {},
    );
    assert!(r3.failed.is_some());
    assert_eq!(
        load_open_transfer(&rig.transfers_dir, &t3.uid)
            .unwrap()
            .unwrap()
            .stage,
        TransferStage::Reserved
    );
    assert!(remote.backend.get(t3.uid.clone()).unwrap().is_none());
    let r3_ok = execute_transfer_plan(
        &runner,
        &remote_plan_for(
            &rig,
            "src",
            "studio/dst",
            &dst_cfg,
            std::slice::from_ref(&t3.key),
        ),
        &options("studio/dst", None),
        |_| {},
    );
    assert_eq!(r3_ok.failed, None);
    assert_eq!(r3_ok.moved[0].to_key, TaskKey::new("DST", 3));

    // 4) Server unreachable on post-PUT verify GET -> source stays intact, note stays Reserved
    //    (Written is only saved after verify passes), and the same command finishes later!
    let next_get_call = remote.counts.lock().unwrap().get + 1;
    remote.faults.lock().unwrap().fail_get_on_call = Some(next_get_call);
    let r4 = execute_transfer_plan(
        &runner,
        &remote_plan_for(
            &rig,
            "src",
            "studio/dst",
            &dst_cfg,
            std::slice::from_ref(&t4.key),
        ),
        &options("studio/dst", None),
        |_| {},
    );
    assert!(r4.failed.is_some());
    assert_eq!(
        load_open_transfer(&rig.transfers_dir, &t4.uid)
            .unwrap()
            .unwrap()
            .stage,
        TransferStage::Reserved
    );
    assert!(find_md_by_uid(&src_dir, &t4.uid).exists());
    remote.faults.lock().unwrap().fail_get_on_call = None;
    let r4_ok = execute_transfer_plan(
        &runner,
        &remote_plan_for(
            &rig,
            "src",
            "studio/dst",
            &dst_cfg,
            std::slice::from_ref(&t4.key),
        ),
        &options("studio/dst", None),
        |_| {},
    );
    assert_eq!(r4_ok.failed, None);
    assert_eq!(r4_ok.moved[0].to_key, TaskKey::new("DST", 4));

    // 5) Copy gone on server right before source delete (after Written was saved) -> source kept, note stays Written!
    let plan5 = remote_plan_for(
        &rig,
        "src",
        "studio/dst",
        &dst_cfg,
        std::slice::from_ref(&t5.key),
    );
    assert!(
        execute_transfer_plan(
            &runner,
            &plan5,
            &options("studio/dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    remote.backend.delete(t5.uid.clone(), None).unwrap();
    let r5 = execute_transfer_plan(&runner, &plan5, &options("studio/dst", None), |_| {});
    let err5 = r5
        .failed
        .expect("missing copy before delete must refuse")
        .error;
    assert!(err5.contains("missing"), "{err5}");
    assert_eq!(
        load_open_transfer(&rig.transfers_dir, &t5.uid)
            .unwrap()
            .unwrap()
            .stage,
        TransferStage::Written
    );
    assert!(find_md_by_uid(&src_dir, &t5.uid).exists());

    // 6) Edit on server in between PUT and source delete is fine and is kept!
    remote.faults.lock().unwrap().edit_after_put_title = Some("Server edit kept".into());
    let r6 = execute_transfer_plan(
        &runner,
        &remote_plan_for(
            &rig,
            "src",
            "studio/dst",
            &dst_cfg,
            std::slice::from_ref(&t6.key),
        ),
        &options("studio/dst", None),
        |_| {},
    );
    assert_eq!(r6.failed, None);
    let stored6 = remote.backend.get(t6.uid.clone()).unwrap().unwrap();
    assert_eq!(stored6.title, "Server edit kept");
    assert!(rig.open_app("src").get_by_uid(&t6.uid).unwrap().is_none());
}

#[test]
fn remote_transfer_taken_reserved_key_reallocates_without_overwriting_and_records_actual_key() {
    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    let dst_dir = rig._dir.path().join("remote-dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("project.toml"),
        "[project]\nid = \"studio/dst\"\nname = \"dst\"\nprefix = \"DST\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(dst_dir.clone());
    let dst_cfg = remote.backend.load_project().unwrap();
    let runner = MockRemoteRunner {
        rig: &rig,
        source_id: "src".into(),
        target_id: "studio/dst".into(),
        remote: remote.clone(),
        cached_target_cfg: Some(dst_cfg.clone()),
    };

    let task = rig.open_app("src").add("Moved with colliding key").unwrap();
    // Stop after Reserved (DST-1).
    assert!(
        execute_transfer_plan(
            &runner,
            &remote_plan_for(
                &rig,
                "src",
                "studio/dst",
                &dst_cfg,
                std::slice::from_ref(&task.key)
            ),
            &options("studio/dst", Some(TransferStopPoint::AfterReserved)),
            |_| {},
        )
        .failed
        .is_some()
    );
    // Another task takes DST-1 on the server meanwhile!
    let squatter_uid = TaskUid::generate();
    let now = jiff::Timestamp::now();
    remote
        .backend
        .put(
            Task {
                uid: squatter_uid.clone(),
                key: TaskKey::new("DST", 1),
                title: "Existing DST-1".into(),
                state: "todo".into(),
                created: now,
                updated: now,
                due: None,
                priority: Priority::Normal,
                tags: vec![],
                renumbered_from: None,
                possible_duplicate_of: None,
                depends_on: vec![],
                parent: None,
                fields: BTreeMap::new(),
                body: String::new(),
            },
            None,
            PutOptions::default(),
        )
        .unwrap();

    // Resume: server stores under DST-2, leaves DST-1 untouched, records DST-2 in forwarding record!
    let done = execute_transfer_plan(
        &runner,
        &remote_plan_for(
            &rig,
            "src",
            "studio/dst",
            &dst_cfg,
            std::slice::from_ref(&task.key),
        ),
        &options("studio/dst", None),
        |_| {},
    );
    assert_eq!(done.failed, None);
    assert_eq!(done.moved[0].to_key, TaskKey::new("DST", 2));
    assert_eq!(
        remote.backend.get(squatter_uid).unwrap().unwrap().title,
        "Existing DST-1"
    );
    assert_eq!(
        remote.backend.get(task.uid.clone()).unwrap().unwrap().key,
        TaskKey::new("DST", 2)
    );
    let transfers = rig.open_app("src").list_transfers().unwrap();
    assert_eq!(transfers.records[0].to_key, TaskKey::new("DST", 2));
}

#[test]
fn remote_transfer_cancel_uses_single_conditional_delete_and_refuses_when_edited_or_unreachable() {
    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    let dst_dir = rig._dir.path().join("remote-dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("project.toml"),
        "[project]\nid = \"studio/dst\"\nname = \"dst\"\nprefix = \"DST\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(dst_dir);
    let dst_cfg = remote.backend.load_project().unwrap();
    let runner = MockRemoteRunner {
        rig: &rig,
        source_id: "src".into(),
        target_id: "studio/dst".into(),
        remote: remote.clone(),
        cached_target_cfg: Some(dst_cfg.clone()),
    };

    // 1) Untouched copy: cancel sends exactly 1 delete and 0 gets / 0 load_project!
    let t1 = rig.open_app("src").add("Cancel untouched").unwrap();
    assert!(
        execute_transfer_plan(
            &runner,
            &remote_plan_for(
                &rig,
                "src",
                "studio/dst",
                &dst_cfg,
                std::slice::from_ref(&t1.key)
            ),
            &options("studio/dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    *remote.counts.lock().unwrap() = RemoteCounts::default();
    let intent1 = load_open_transfer(&rig.transfers_dir, &t1.uid)
        .unwrap()
        .unwrap();
    let cancelled = cancel_open_transfer(&runner, &intent1).unwrap();
    assert!(cancelled.removed_target_copy);
    let counts = remote.counts.lock().unwrap();
    assert_eq!(counts.delete, 1, "cancel must send 1 conditional delete");
    assert_eq!(counts.get, 0, "cancel must NOT read before deleting");
    assert_eq!(counts.load_project, 0, "cancel must NOT load_project");
    drop(counts);
    assert!(remote.backend.get(t1.uid.clone()).unwrap().is_none());

    // 2) Edited copy on server: conditional delete returns RevisionMismatch -> refused!
    let t2 = rig.open_app("src").add("Cancel edited").unwrap();
    assert!(
        execute_transfer_plan(
            &runner,
            &remote_plan_for(
                &rig,
                "src",
                "studio/dst",
                &dst_cfg,
                std::slice::from_ref(&t2.key)
            ),
            &options("studio/dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let mut edited = remote.backend.get(t2.uid.clone()).unwrap().unwrap();
    edited.title = "Edited remotely".into();
    remote
        .backend
        .put(edited, None, PutOptions::default())
        .unwrap();
    let intent2 = load_open_transfer(&rig.transfers_dir, &t2.uid)
        .unwrap()
        .unwrap();
    let edit_err = cancel_open_transfer(&runner, &intent2)
        .unwrap_err()
        .to_string();
    assert!(
        edit_err.contains("changed after the transfer wrote it"),
        "{edit_err}"
    );
    assert!(edit_err.contains("--cancel --leave-copy"), "{edit_err}");

    // 3) Server unreachable: refuses naming --cancel --leave-copy; --leave-copy closes keeping source!
    remote.faults.lock().unwrap().fail_delete_unavailable = true;
    let unreach_err = cancel_open_transfer(&runner, &intent2)
        .unwrap_err()
        .to_string();
    assert!(
        unreach_err.contains("--cancel --leave-copy"),
        "{unreach_err}"
    );
    let left = cancel_open_transfer_with_options(&runner, &intent2, true).unwrap();
    assert!(left.left_target_copy);
    assert!(
        load_open_transfer(&rig.transfers_dir, &t2.uid)
            .unwrap()
            .is_none()
    );
}

#[test]
fn remote_transfer_cross_machine_links_refused_both_directions_and_lock_recheck_catches_race() {
    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    rig.add_markdown("other", "OTH", "");
    let dst_dir = rig._dir.path().join("remote-dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("project.toml"),
        "[project]\nid = \"studio/dst\"\nname = \"dst\"\nprefix = \"DST\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(dst_dir);
    let dst_cfg = remote.backend.load_project().unwrap();

    let src = rig.open_app("src");
    let a = src.add("Task A").unwrap();
    let b = src.add("Task B").unwrap();
    let c = src.add("Task C").unwrap();
    let stay = src.add("Staying in src").unwrap();
    src.change_dependency(&b.key, a.uid.as_str(), true).unwrap();
    src.change_dependency(&c.key, b.uid.as_str(), true).unwrap();
    src.change_dependency(&stay.key, a.uid.as_str(), true)
        .unwrap();

    let other = rig.open_app("other");
    let o1 = other.add("Staying in other").unwrap();
    other
        .change_dependency(&o1.key, c.uid.as_str(), true)
        .unwrap();

    let empty = BTreeSet::new();
    let remote_known = BTreeSet::new();

    // Direction 2 (staying in src depends on moving A): refused naming both!
    let t_a = src.get_by_key(&a.key).unwrap();
    let err_stay = src
        .check_cross_machine_links(&[&t_a], "studio/dst", &empty, Some(&remote_known))
        .unwrap_err()
        .to_string();
    assert!(
        err_stay.contains("SRC-4") && err_stay.contains("SRC-1"),
        "{err_stay}"
    );

    // Direction 1 (moving B depends on staying A): refused naming both!
    let t_b = src.get_by_key(&b.key).unwrap();
    let err_dep = src
        .check_cross_machine_links(&[&t_b], "studio/dst", &empty, Some(&remote_known))
        .unwrap_err()
        .to_string();
    assert!(
        err_dep.contains("SRC-2") && err_dep.contains("SRC-1"),
        "{err_dep}"
    );

    // Cross-local-project staying dependent (other/OTH-1 depends on moving C): remove stay->a first
    // so SRC-4 cannot mask other/OTH-1, then verify other/OTH-1 and SRC-3 are both named!
    src.change_dependency(&stay.key, a.uid.as_str(), false)
        .unwrap();
    let t_a = src.get_by_key(&a.key).unwrap();
    let t_b = src.get_by_key(&b.key).unwrap();
    let t_c = src.get_by_key(&c.key).unwrap();
    let err_other = src
        .check_cross_machine_links(
            &[&t_a, &t_b, &t_c],
            "studio/dst",
            &empty,
            Some(&remote_known),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err_other.contains("other/OTH-1") && err_other.contains("SRC-3"),
        "{err_other}"
    );

    // Remove external link from other/OTH-1, keep chain C -> B -> A: moving all 3 together succeeds!
    other
        .change_dependency(&o1.key, c.uid.as_str(), false)
        .unwrap();
    let t_a = src.get_by_key(&a.key).unwrap();
    let t_b = src.get_by_key(&b.key).unwrap();
    let t_c = src.get_by_key(&c.key).unwrap();
    src.check_cross_machine_links(
        &[&t_a, &t_b, &t_c],
        "studio/dst",
        &empty,
        Some(&remote_known),
    )
    .unwrap();

    // Race check: start moving A (stop at Written), THEN link `stay` -> A in src, THEN resume:
    // lock recheck in remove_transfer_source MUST refuse without deleting A!
    let runner = MockRemoteRunner {
        rig: &rig,
        source_id: "src".into(),
        target_id: "studio/dst".into(),
        remote: remote.clone(),
        cached_target_cfg: Some(dst_cfg.clone()),
    };
    let chain_plan = remote_plan_for(
        &rig,
        "src",
        "studio/dst",
        &dst_cfg,
        &[c.key.clone(), b.key.clone(), a.key.clone()],
    );
    assert_eq!(chain_plan.items[0].uid, a.uid);
    assert_eq!(chain_plan.items[1].uid, b.uid);
    assert_eq!(chain_plan.items[2].uid, c.uid);
    assert!(
        execute_transfer_plan(
            &runner,
            &chain_plan,
            &options("studio/dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    // Add race link from `stay` -> A while A is open at Written!
    let stay_before = src.get_by_key(&stay.key).unwrap();
    let mut stay_linked = stay_before.clone();
    stay_linked.depends_on.push(a.uid.as_str().to_string());
    let src_md = MarkdownBackend::new(match &rig.spec("src").kind {
        Kind::Markdown { dir, .. } => dir.clone(),
        _ => unreachable!(),
    });
    src_md
        .put(
            stay_linked,
            Some(revision(&stay_before)),
            PutOptions::default(),
        )
        .unwrap();

    let race_res =
        execute_transfer_plan(&runner, &chain_plan, &options("studio/dst", None), |_| {});
    let race_err = race_res
        .failed
        .expect("lock recheck must catch raced link")
        .error;
    assert!(
        race_err.contains("SRC-4") && race_err.contains("SRC-1"),
        "{race_err}"
    );
    assert!(rig.open_app("src").get_by_uid(&a.uid).unwrap().is_some());
}

#[test]
fn remote_transfer_300_tasks_request_count_and_no_extra_config_fetches() {
    let mut rig = TestRig::new();
    rig.add_local_db("src", "SRC", "");
    let dst_dir = rig._dir.path().join("remote-dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("project.toml"),
        "[project]\nid = \"studio/dst\"\nname = \"dst\"\nprefix = \"DST\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(dst_dir);
    remote.faults.lock().unwrap().reallocate_on_key_collision = false;
    let dst_cfg = remote.backend.load_project().unwrap();
    let runner = MockRemoteRunner {
        rig: &rig,
        source_id: "src".into(),
        target_id: "studio/dst".into(),
        remote: remote.clone(),
        cached_target_cfg: Some(dst_cfg.clone()),
    };

    let src_app = rig.open_app("src");
    let mut keys = Vec::with_capacity(300);
    for i in 1..=300 {
        let t = src_app.add(&format!("Bulk remote task {i}")).unwrap();
        keys.push(t.key);
    }
    *remote.counts.lock().unwrap() = RemoteCounts::default();

    let start = Instant::now();
    let plan = remote_plan_for(&rig, "src", "studio/dst", &dst_cfg, &keys);
    let report = execute_transfer_plan(&runner, &plan, &options("studio/dst", None), |_| {});
    let elapsed = start.elapsed();
    assert_eq!(report.failed, None);
    assert_eq!(report.moved.len(), 300, "elapsed {elapsed:?}");

    let counts = remote.counts.lock().unwrap();
    assert_eq!(counts.next_key, 300, "elapsed {elapsed:?}");
    assert_eq!(counts.put, 300, "elapsed {elapsed:?}");
    assert_eq!(counts.get, 300, "elapsed {elapsed:?}");
    assert_eq!(counts.load_project, 0, "must not re-fetch config per task");
    drop(counts);

    let src_after = rig.open_app("src");
    let rep = src_after.reconcile(now_ms()).unwrap();
    assert_eq!(rep.scan_rejected, None);
    assert!(src_after.list(true).unwrap().is_empty());
    assert_eq!(src_after.list_transfers().unwrap().records.len(), 300);
}

#[test]
fn remote_transfer_old_key_lookup_follows_hops_and_respects_hidden_and_source_allowlist() {
    struct StaticSourceReader {
        allow: BTreeSet<String>,
    }
    impl ForeignProjectReader for StaticSourceReader {
        fn source_name(&self) -> Option<&str> {
            Some("studio")
        }
        fn is_allowed_in_source(&self, project_id: &str) -> bool {
            self.allow.contains(project_id)
        }
        fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
            Ok(Vec::new())
        }
        fn read_project_fresh(&self, _id: &str) -> Result<ForeignProjectSnapshot, AppError> {
            Err(BackendError::NotFound.into())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let dst_dir = dir.path().join("remote-src");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("project.toml"),
        "[project]\nid = \"studio/a\"\nname = \"a\"\nprefix = \"AAA\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(dst_dir);
    let now = jiff::Timestamp::now();
    let u1 = TaskUid::generate();
    let u2 = TaskUid::generate();
    let u3 = TaskUid::generate();
    let live_task = Task {
        uid: u1.clone(),
        key: TaskKey::new("BBB", 5),
        title: "Moved on server".into(),
        state: "todo".into(),
        created: now,
        updated: now,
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
    {
        let mut f = remote.faults.lock().unwrap();
        f.lookup_responses.insert(
            TaskKey::new("AAA", 1),
            RemoteTransferLookup::Live {
                uid: u1.clone(),
                from_key: TaskKey::new("AAA", 1),
                project: "b".into(),
                key: TaskKey::new("BBB", 5),
                task: Box::new(live_task.clone()),
                hops: vec![("b".into(), TaskKey::new("BBB", 5))],
            },
        );
        f.lookup_responses.insert(
            TaskKey::new("AAA", 2),
            RemoteTransferLookup::Hidden {
                uid: u2.clone(),
                from_key: TaskKey::new("AAA", 2),
            },
        );
        f.lookup_responses.insert(
            TaskKey::new("AAA", 3),
            RemoteTransferLookup::Live {
                uid: u3.clone(),
                from_key: TaskKey::new("AAA", 3),
                project: "filtered".into(),
                key: TaskKey::new("FLT", 1),
                task: Box::new(Task {
                    uid: u3.clone(),
                    key: TaskKey::new("FLT", 1),
                    ..live_task
                }),
                hops: vec![("filtered".into(), TaskKey::new("FLT", 1))],
            },
        );
    }

    let idx = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
    let app = App::new(remote.backend(), idx, None, "studio/a".into()).with_foreign_reader(
        Arc::new(StaticSourceReader {
            allow: BTreeSet::from(["studio/a".into(), "studio/b".into()]),
        }),
    );

    // Allowed served destination -> qualified as `studio/b`!
    let r1 = app
        .resolve_transferred_key(&TaskKey::new("AAA", 1))
        .unwrap()
        .unwrap();
    assert!(matches!(
        r1.destination,
        TransferDestination::Live { ref project, ref key, .. }
            if project == "studio/b" && *key == TaskKey::new("BBB", 5)
    ));
    assert_eq!(app.dependency_target(&TaskKey::new("AAA", 1)).unwrap(), u1);

    // Server-hidden destination -> Hidden, dependency_target refuses without leaking, remove still gets UID!
    let r2 = app
        .resolve_transferred_key(&TaskKey::new("AAA", 2))
        .unwrap()
        .unwrap();
    assert!(matches!(r2.destination, TransferDestination::Hidden));
    assert!(r2.last_known().is_none());
    let dep_err = app
        .dependency_target(&TaskKey::new("AAA", 2))
        .unwrap_err()
        .to_string();
    assert!(dep_err.contains("server does not show"), "{dep_err}");
    assert_eq!(
        app.dependency_target_for_remove(&TaskKey::new("AAA", 2))
            .unwrap(),
        u2
    );

    // Client-filtered source project -> treated as Hidden!
    let r3 = app
        .resolve_transferred_key(&TaskKey::new("AAA", 3))
        .unwrap()
        .unwrap();
    assert!(matches!(r3.destination, TransferDestination::Hidden));
    assert!(!r3.from_standalone_remote);

    // Standalone remote (no foreign_reader) marks from_standalone_remote = true.
    let idx2 = SqliteIndex::open(&dir.path().join("index2.db")).unwrap();
    let standalone = App::new(remote.backend(), idx2, None, "standalone-a".into());
    let r4 = standalone
        .resolve_transferred_key(&TaskKey::new("AAA", 1))
        .unwrap()
        .unwrap();
    assert!(r4.from_standalone_remote);
}

#[test]
fn remote_transfer_source_changed_carry_over_lost_answer_and_batch_resume() {
    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    let dst_dir = rig._dir.path().join("remote-dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("project.toml"),
        "[project]\nid = \"studio/dst\"\nname = \"dst\"\nprefix = \"DST\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(dst_dir.clone());
    let dst_cfg = remote.backend.load_project().unwrap();
    let runner = MockRemoteRunner {
        rig: &rig,
        source_id: "src".into(),
        target_id: "studio/dst".into(),
        remote: remote.clone(),
        cached_target_cfg: Some(dst_cfg.clone()),
    };

    // 1) Remote undo notice for source does not suggest a refused remote transfer command.
    let notice = cadet_app::reverse_transfer_notice_with_remote(
        "source",
        "src",
        "studio/dst",
        &[TaskKey::new("DST", 1)],
        true,
    );
    assert!(
        !notice.contains("cadet --project studio/dst transfer"),
        "{notice}"
    );
    assert!(notice.contains("manually"), "{notice}");

    // 2) SourceChanged with lost-answer target update already landed on remote:
    // stop after Written, edit source (title + state), apply updated task directly on remote
    // (simulating lost-answer update), then resume — must advance without "both changed"!
    let src = rig.open_app("src");
    let t1 = src.add("Original title").unwrap();
    let plan1 = remote_plan_for(
        &rig,
        "src",
        "studio/dst",
        &dst_cfg,
        std::slice::from_ref(&t1.key),
    );
    assert!(
        execute_transfer_plan(
            &runner,
            &plan1,
            &options("studio/dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    // Edit source directly on disk (bypassing open-transfer guard, e.g. via sync/editor).
    let src_md = MarkdownBackend::new(match &rig.spec("src").kind {
        Kind::Markdown { dir, .. } => dir.clone(),
        _ => unreachable!(),
    });
    let mut edited_src = src_md.get(t1.uid.clone()).unwrap().unwrap();
    edited_src.title = "Edited while open".into();
    edited_src.state = "done".into();
    let edited_src_rev = revision(&edited_src);
    let _ = edited_src_rev;
    let orig_src_rev = revision(&src_md.get(t1.uid.clone()).unwrap().unwrap());
    src_md
        .put(
            edited_src.clone(),
            Some(orig_src_rev),
            PutOptions::default(),
        )
        .unwrap();

    // Simulate the remote target already having received the updated copy (lost-answer retry).
    let cur_remote = remote.backend.get(t1.uid.clone()).unwrap().unwrap();
    let mut updated_remote = cur_remote.clone();
    updated_remote.title = "Edited while open".into();
    updated_remote.state = "done".into();
    updated_remote.updated = jiff::Timestamp::now();
    remote
        .backend
        .put(
            updated_remote,
            Some(revision(&cur_remote)),
            PutOptions::default(),
        )
        .unwrap();

    let resumed1 = execute_transfer_plan(&runner, &plan1, &options("studio/dst", None), |_| {});
    assert_eq!(resumed1.failed, None, "{:?}", resumed1.failed);
    assert_eq!(resumed1.moved.len(), 1);
    let final_remote = remote.backend.get(t1.uid.clone()).unwrap().unwrap();
    assert_eq!(final_remote.title, "Edited while open");
    assert_eq!(final_remote.state, "done");
    assert!(rig.open_app("src").get_by_uid(&t1.uid).unwrap().is_none());

    // 3) Stale batch_uids on resume: start moving A alone (stop at Written), add B -> A,
    // then resume moving [A, B] together — must refresh batch_uids and finish both!
    let src = rig.open_app("src");
    let a = src.add("Task A").unwrap();
    let b = src.add("Task B").unwrap();
    let plan_a = remote_plan_for(
        &rig,
        "src",
        "studio/dst",
        &dst_cfg,
        std::slice::from_ref(&a.key),
    );
    assert!(
        execute_transfer_plan(
            &runner,
            &plan_a,
            &options("studio/dst", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    // Link B -> A while A's intent only recorded batch_uids = [a.uid].
    let b_cur = src_md.get(b.uid.clone()).unwrap().unwrap();
    let mut b_linked = b_cur.clone();
    b_linked.depends_on.push(a.uid.as_str().to_string());
    src_md
        .put(b_linked, Some(revision(&b_cur)), PutOptions::default())
        .unwrap();

    let plan_ab = remote_plan_for(
        &rig,
        "src",
        "studio/dst",
        &dst_cfg,
        &[b.key.clone(), a.key.clone()],
    );
    let res_ab = execute_transfer_plan(&runner, &plan_ab, &options("studio/dst", None), |_| {});
    assert_eq!(res_ab.failed, None, "{:?}", res_ab.failed);
    assert_eq!(res_ab.moved.len(), 2);
    assert!(rig.open_app("src").get_by_uid(&a.uid).unwrap().is_none());
    assert!(rig.open_app("src").get_by_uid(&b.uid).unwrap().is_none());
    assert!(remote.backend.get(a.uid.clone()).unwrap().is_some());
    assert!(remote.backend.get(b.uid.clone()).unwrap().is_some());
}

#[test]
fn remote_transfer_allows_prerequisite_already_on_remote_target_or_peer() {
    struct PeerSourceReader {
        peer_uid: TaskUid,
    }
    impl ForeignProjectReader for PeerSourceReader {
        fn source_name(&self) -> Option<&str> {
            Some("studio")
        }
        fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, AppError> {
            Ok(vec![ForeignProjectInfo {
                id: "studio/peer".into(),
                prefix: Some("PER".into()),
                prefix_aliases: Vec::new(),
                is_local: false,
                is_served: true,
            }])
        }
        fn read_project_fresh(&self, id: &str) -> Result<ForeignProjectSnapshot, AppError> {
            assert_eq!(id, "studio/peer");
            let now = jiff::Timestamp::now();
            Ok(ForeignProjectSnapshot {
                prefix: "PER".into(),
                prefix_aliases: Vec::new(),
                complete: true,
                incomplete_paths: Vec::new(),
                states: vec!["todo".into(), "done".into()],
                terminal: vec!["done".into()],
                priorities: cadet_core::Priorities::default(),
                tasks: vec![Task {
                    uid: self.peer_uid.clone(),
                    key: TaskKey::new("PER", 1),
                    title: "Peer prereq".into(),
                    state: "todo".into(),
                    created: now,
                    updated: now,
                    due: None,
                    priority: Priority::Normal,
                    tags: Vec::new(),
                    renumbered_from: None,
                    possible_duplicate_of: None,
                    depends_on: Vec::new(),
                    parent: None,
                    fields: BTreeMap::new(),
                    body: String::new(),
                }],
                unsafe_uids: BTreeSet::new(),
                unidentified: Vec::new(),
                unidentified_parents: Vec::new(),
                hidden_sub_task_uids: BTreeSet::new(),
                sub_tasks_incomplete: false,
                sub_task_projects: Vec::new(),
                transfers: Vec::new(),
            })
        }
    }

    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    let dst_dir = rig._dir.path().join("remote-dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("project.toml"),
        "[project]\nid = \"studio/dst\"\nname = \"dst\"\nprefix = \"DST\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(dst_dir);
    let peer_uid = TaskUid::generate();
    let missing_uid = TaskUid::generate();

    let remote_idx = SqliteIndex::open(&rig._dir.path().join("remote-idx.db")).unwrap();
    let remote_app = App::new(remote.backend(), remote_idx, None, "studio/dst".into())
        .with_foreign_reader(Arc::new(PeerSourceReader {
            peer_uid: peer_uid.clone(),
        }));
    let needed = BTreeSet::from([peer_uid.clone()]);
    let known = remote_app.collect_remote_target_uids(&needed).unwrap();
    assert!(known.contains(&peer_uid));

    let src = rig.open_app("src");
    let t = src.add("Depends on peer").unwrap();
    let src_md = MarkdownBackend::new(match &rig.spec("src").kind {
        Kind::Markdown { dir, .. } => dir.clone(),
        _ => unreachable!(),
    });
    let mut t_peer = src_md.get(t.uid.clone()).unwrap().unwrap();
    t_peer.depends_on.push(peer_uid.as_str().to_string());
    src_md
        .put(t_peer.clone(), Some(revision(&t)), PutOptions::default())
        .unwrap();

    let empty = BTreeSet::new();
    // Known peer UID on same source is allowed!
    src.check_cross_machine_links(&[&t_peer], "studio/dst", &empty, Some(&known))
        .unwrap();

    // Missing UID not in remote_known_uids is refused!
    let mut t_missing = t_peer.clone();
    t_missing.depends_on = vec![missing_uid.as_str().to_string()];
    let err = src
        .check_cross_machine_links(&[&t_missing], "studio/dst", &empty, Some(&known))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(missing_uid.as_str()) && err.contains("not in `studio/dst`"),
        "{err}"
    );
}

#[test]
fn resume_drop_fields_adopted_and_mismatched_state_refused_local_and_remote() {
    let mut rig = TestRig::new();
    rig.add_markdown(
        "src",
        "SRC",
        "[[fields]]\nname = \"estimate\"\ntype = \"int\"\n",
    );
    rig.add_markdown("dst", "DST", "");

    // 1) Local resume at Written:
    //    - passing a different `--state` is refused with both ways out (exact resume + cancel)
    //    - adding an incompatible field on source while open, then resuming with `--drop-fields`,
    //      adopts `drop_fields = true` into the note and finishes cleanly!
    let src = rig.open_app("src");
    let t1 = src.add("Local resume flags").unwrap();
    let dst_cfg = rig.open_app("dst").load_project().unwrap();
    let local_runner = rig.runner("src", "dst");
    let plan1 = rig.plan_for("src", "dst", std::slice::from_ref(&t1.key));
    assert!(
        execute_transfer_plan(
            &local_runner,
            &plan1,
            &TransferOptions {
                state_override: None,
                priority_override: None,
                drop_fields: false,
                with_sub_tasks: false,
                stop_after: Some(TransferStopPoint::AfterWritten),
            },
            |_| {},
        )
        .failed
        .is_some()
    );

    // Mismatched `--state doing` when started without `--state` is refused with BOTH ways out!
    let state_err = execute_transfer_plan(
        &local_runner,
        &plan1,
        &TransferOptions {
            state_override: Some("doing".into()),
            priority_override: None,
            drop_fields: false,
            with_sub_tasks: false,
            stop_after: None,
        },
        |_| {},
    )
    .failed
    .expect("mismatched --state on resume must be refused")
    .error;
    assert!(
        state_err.contains("cadet --project src transfer SRC-1 --to dst")
            && state_err.contains("cadet --project src transfer --cancel SRC-1"),
        "{state_err}"
    );

    // Add `estimate: 5` by hand to source while open at Written.
    let src_md = MarkdownBackend::new(match &rig.spec("src").kind {
        Kind::Markdown { dir, .. } => dir.clone(),
        _ => unreachable!(),
    });
    let orig_src = src_md.get(t1.uid.clone()).unwrap().unwrap();
    let mut edited_src = orig_src.clone();
    edited_src
        .fields
        .insert("estimate".into(), FieldValue::Int(5));
    src_md
        .put(edited_src, Some(revision(&orig_src)), PutOptions::default())
        .unwrap();

    // Resuming without `--drop-fields` fails on `estimate`.
    let no_drop_err = execute_transfer_plan(
        &local_runner,
        &plan1,
        &TransferOptions {
            state_override: None,
            priority_override: None,
            drop_fields: false,
            with_sub_tasks: false,
            stop_after: None,
        },
        |_| {},
    )
    .failed
    .expect("incompatible estimate without --drop-fields must fail")
    .error;
    assert!(no_drop_err.contains("estimate"), "{no_drop_err}");

    // Resuming WITH `--drop-fields` takes it over into the note and finishes cleanly!
    let local_ok = execute_transfer_plan(
        &local_runner,
        &plan1,
        &TransferOptions {
            state_override: None,
            priority_override: None,
            drop_fields: true,
            with_sub_tasks: false,
            stop_after: None,
        },
        |_| {},
    );
    assert_eq!(local_ok.failed, None, "{:?}", local_ok.failed);
    assert_eq!(local_ok.moved.len(), 1);
    assert_eq!(local_ok.moved[0].dropped_fields, vec!["estimate"]);
    assert!(rig.open_app("src").get_by_uid(&t1.uid).unwrap().is_none());
    let moved_local = rig.open_app("dst").get_by_uid(&t1.uid).unwrap().unwrap();
    assert!(!moved_local.fields.contains_key("estimate"));

    // 2) Same two checks on a remote target!
    let remote_dir = rig._dir.path().join("remote-flags");
    std::fs::create_dir_all(&remote_dir).unwrap();
    std::fs::write(
        remote_dir.join("project.toml"),
        "[project]\nid = \"studio/dst\"\nname = \"dst\"\nprefix = \"RD\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(remote_dir);
    let remote_cfg = remote.backend.load_project().unwrap();
    let remote_runner = MockRemoteRunner {
        rig: &rig,
        source_id: "src".into(),
        target_id: "studio/dst".into(),
        remote: remote.clone(),
        cached_target_cfg: Some(remote_cfg.clone()),
    };

    let t2 = rig.open_app("src").add("Remote resume flags").unwrap();
    let rplan = remote_plan_for(
        &rig,
        "src",
        "studio/dst",
        &remote_cfg,
        std::slice::from_ref(&t2.key),
    );
    assert!(
        execute_transfer_plan(
            &remote_runner,
            &rplan,
            &TransferOptions {
                state_override: None,
                priority_override: None,
                drop_fields: false,
                with_sub_tasks: false,
                stop_after: Some(TransferStopPoint::AfterWritten),
            },
            |_| {},
        )
        .failed
        .is_some()
    );

    let r_state_err = execute_transfer_plan(
        &remote_runner,
        &rplan,
        &TransferOptions {
            state_override: Some("doing".into()),
            priority_override: None,
            drop_fields: false,
            with_sub_tasks: false,
            stop_after: None,
        },
        |_| {},
    )
    .failed
    .expect("mismatched --state on remote resume must be refused")
    .error;
    assert!(
        r_state_err.contains("cadet --project src transfer SRC-2 --to studio/dst")
            && r_state_err.contains("cadet --project src transfer --cancel SRC-2"),
        "{r_state_err}"
    );

    let orig_src2 = src_md.get(t2.uid.clone()).unwrap().unwrap();
    let mut edited_src2 = orig_src2.clone();
    edited_src2
        .fields
        .insert("estimate".into(), FieldValue::Int(8));
    src_md
        .put(
            edited_src2,
            Some(revision(&orig_src2)),
            PutOptions::default(),
        )
        .unwrap();

    let r_ok = execute_transfer_plan(
        &remote_runner,
        &rplan,
        &TransferOptions {
            state_override: None,
            priority_override: None,
            drop_fields: true,
            with_sub_tasks: false,
            stop_after: None,
        },
        |_| {},
    );
    assert_eq!(r_ok.failed, None, "{:?}", r_ok.failed);
    assert_eq!(r_ok.moved.len(), 1);
    assert_eq!(r_ok.moved[0].dropped_fields, vec!["estimate"]);
    assert!(rig.open_app("src").get_by_uid(&t2.uid).unwrap().is_none());
    let moved_remote = remote.backend.get(t2.uid.clone()).unwrap().unwrap();
    assert!(!moved_remote.fields.contains_key("estimate"));
    let _ = dst_cfg;
}

#[test]
fn remote_transfer_reserved_resume_keeps_server_edit_and_catches_both_changed() {
    let mut rig = TestRig::new();
    rig.add_markdown("src", "SRC", "");
    let dst_dir = rig._dir.path().join("remote-reserved-edit");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("project.toml"),
        "[project]\nid = \"studio/dst\"\nname = \"dst\"\nprefix = \"DST\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(dst_dir);
    let dst_cfg = remote.backend.load_project().unwrap();
    let runner = MockRemoteRunner {
        rig: &rig,
        source_id: "src".into(),
        target_id: "studio/dst".into(),
        remote: remote.clone(),
        cached_target_cfg: Some(dst_cfg.clone()),
    };

    // Case A: PUT landed on server, answer + confirm lost -> note stays at Reserved;
    // someone edits the copy on the server, source stays unchanged -> resume finishes & keeps server edit!
    let t1 = rig.open_app("src").add("Task A original").unwrap();
    let plan1 = remote_plan_for(
        &rig,
        "src",
        "studio/dst",
        &dst_cfg,
        std::slice::from_ref(&t1.key),
    );
    remote.faults.lock().unwrap().drop_after_put = true;
    assert!(
        execute_transfer_plan(&runner, &plan1, &options("studio/dst", None), |_| {})
            .failed
            .is_some()
    );
    assert_eq!(
        load_open_transfer(&rig.transfers_dir, &t1.uid)
            .unwrap()
            .unwrap()
            .stage,
        TransferStage::Reserved
    );
    // Edit the copy on the server while note is still at Reserved (advancing `updated`).
    let srv_t1 = remote.backend.get(t1.uid.clone()).unwrap().unwrap();
    let mut srv_t1_edited = srv_t1.clone();
    srv_t1_edited.title = "Edited on server while reserved".into();
    srv_t1_edited.state = "doing".into();
    srv_t1_edited.updated =
        jiff::Timestamp::from_second(srv_t1_edited.updated.as_second() + 1).unwrap();
    remote
        .backend
        .put(
            srv_t1_edited,
            Some(revision(&srv_t1)),
            PutOptions::default(),
        )
        .unwrap();

    let res1 = execute_transfer_plan(&runner, &plan1, &options("studio/dst", None), |_| {});
    assert_eq!(res1.failed, None, "{:?}", res1.failed);
    assert_eq!(res1.moved.len(), 1);
    assert!(rig.open_app("src").get_by_uid(&t1.uid).unwrap().is_none());
    let final_t1 = remote.backend.get(t1.uid.clone()).unwrap().unwrap();
    assert_eq!(final_t1.title, "Edited on server while reserved");
    assert_eq!(final_t1.state, "doing");

    // Case B: PUT landed on server, answer + confirm lost -> note stays at Reserved;
    // BOTH server copy AND local source are edited meanwhile -> resume records PLANNED revision
    // so SourceChanged sees "both changed" and neither deletes source nor overwrites the server edit!
    let t2 = rig.open_app("src").add("Task B original").unwrap();
    let plan2 = remote_plan_for(
        &rig,
        "src",
        "studio/dst",
        &dst_cfg,
        std::slice::from_ref(&t2.key),
    );
    remote.faults.lock().unwrap().drop_after_put = true;
    assert!(
        execute_transfer_plan(&runner, &plan2, &options("studio/dst", None), |_| {})
            .failed
            .is_some()
    );
    assert_eq!(
        load_open_transfer(&rig.transfers_dir, &t2.uid)
            .unwrap()
            .unwrap()
            .stage,
        TransferStage::Reserved
    );
    // Edit server copy (advancing `updated`).
    let srv_t2 = remote.backend.get(t2.uid.clone()).unwrap().unwrap();
    let mut srv_t2_edited = srv_t2.clone();
    srv_t2_edited.title = "Server B edit".into();
    srv_t2_edited.updated =
        jiff::Timestamp::from_second(srv_t2_edited.updated.as_second() + 1).unwrap();
    remote
        .backend
        .put(
            srv_t2_edited,
            Some(revision(&srv_t2)),
            PutOptions::default(),
        )
        .unwrap();
    // Also edit local source directly on disk.
    let src_md = MarkdownBackend::new(match &rig.spec("src").kind {
        Kind::Markdown { dir, .. } => dir.clone(),
        _ => unreachable!(),
    });
    let loc_t2 = src_md.get(t2.uid.clone()).unwrap().unwrap();
    let mut loc_t2_edited = loc_t2.clone();
    loc_t2_edited.title = "Local B edit".into();
    src_md
        .put(
            loc_t2_edited,
            Some(revision(&loc_t2)),
            PutOptions::default(),
        )
        .unwrap();

    let res2 = execute_transfer_plan(&runner, &plan2, &options("studio/dst", None), |_| {});
    let err2 = res2
        .failed
        .expect("both server and local edited while Reserved must refuse")
        .error;
    assert!(err2.contains("both") && err2.contains("changed"), "{err2}");
    // Neither side lost its edit!
    assert_eq!(
        remote.backend.get(t2.uid.clone()).unwrap().unwrap().title,
        "Server B edit"
    );
    assert_eq!(
        src_md.get(t2.uid.clone()).unwrap().unwrap().title,
        "Local B edit"
    );
}

#[test]
fn remote_transfer_reserved_key_provenance_two_computers_cancel_guard_and_corrupt_put() {
    let mut rig_a = TestRig::new();
    let mut rig_b = TestRig::new();
    rig_a.add_markdown("own", "OWN", "");
    rig_b.add_markdown("own", "OWN", "");

    let dst_dir = rig_a._dir.path().join("shared-remote-dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("project.toml"),
        "[project]\nid = \"studio/work\"\nname = \"work\"\nprefix = \"WRK\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let remote = MockRemoteState::new(dst_dir);
    let dst_cfg = remote.backend.load_project().unwrap();
    let runner_a = MockRemoteRunner {
        rig: &rig_a,
        source_id: "own".into(),
        target_id: "studio/work".into(),
        remote: remote.clone(),
        cached_target_cfg: Some(dst_cfg.clone()),
    };
    let runner_b = MockRemoteRunner {
        rig: &rig_b,
        source_id: "own".into(),
        target_id: "studio/work".into(),
        remote: remote.clone(),
        cached_target_cfg: Some(dst_cfg.clone()),
    };

    let own_a_dir = match &rig_a.spec("own").kind {
        Kind::Markdown { dir, .. } => dir.clone(),
        _ => unreachable!(),
    };
    let own_b_dir = match &rig_b.spec("own").kind {
        Kind::Markdown { dir, .. } => dir.clone(),
        _ => unreachable!(),
    };

    // --- 1a) Two computers, diverged text, B stopped at Reserved -> A moves -> B resumes:
    // B's copy has extra text, server holds A's copy under A's key (!= B's reserved_key) -> REFUSE!
    let t1_a = rig_a.open_app("own").add("Synced task 1").unwrap();
    let a_file1 = find_md_by_uid(&own_a_dir, &t1_a.uid);
    let raw1 = std::fs::read_to_string(&a_file1).unwrap();
    std::fs::write(
        own_b_dir.join(a_file1.file_name().unwrap()),
        format!("{raw1}\nExtra local text only on B.\n"),
    )
    .unwrap();
    rig_b.open_app("own").reconcile(now_ms()).unwrap();

    let plan1_b = remote_plan_for(
        &rig_b,
        "own",
        "studio/work",
        &dst_cfg,
        std::slice::from_ref(&t1_a.key),
    );
    // B stops at Reserved (reserved_key = WRK-1; nothing stored on server).
    assert!(
        execute_transfer_plan(
            &runner_b,
            &plan1_b,
            &options("studio/work", Some(TransferStopPoint::AfterReserved)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let intent1_b = load_open_transfer(&rig_b.transfers_dir, &t1_a.uid)
        .unwrap()
        .unwrap();
    assert_eq!(intent1_b.stage, TransferStage::Reserved);
    assert_eq!(intent1_b.reserved_key.as_deref(), Some("WRK-1"));

    // A moves its OWN-1 -> stored at WRK-2!
    let plan1_a = remote_plan_for(
        &rig_a,
        "own",
        "studio/work",
        &dst_cfg,
        std::slice::from_ref(&t1_a.key),
    );
    let res1_a = execute_transfer_plan(&runner_a, &plan1_a, &options("studio/work", None), |_| {});
    assert_eq!(res1_a.failed, None);
    assert_eq!(res1_a.moved[0].to_key, TaskKey::new("WRK", 2));

    // B resumes at Reserved: key (WRK-2) != reserved_key (WRK-1) and content differs -> REFUSED!
    let res1_b = execute_transfer_plan(&runner_b, &plan1_b, &options("studio/work", None), |_| {});
    let err1_b = res1_b
        .failed
        .expect("B must refuse to delete diverged source when server holds A's key")
        .error;
    assert!(
        err1_b.contains("studio/work/WRK-2")
            && err1_b.contains("different content")
            && err1_b.contains("--cancel --leave-copy"),
        "{err1_b}"
    );
    // B's source with extra text is untouched!
    let b_after = rig_b
        .open_app("own")
        .get_by_uid(&t1_a.uid)
        .unwrap()
        .unwrap();
    assert!(b_after.body.contains("Extra local text only on B."));

    // --- 1b) Older note without `reserved_key` at Written with different content -> also REFUSED!
    let mut unprovable = load_open_transfer(&rig_b.transfers_dir, &t1_a.uid)
        .unwrap()
        .unwrap();
    unprovable.reserved_key = None;
    unprovable.stage = TransferStage::Written;
    cadet_app::save_open_transfer(&rig_b.transfers_dir, &unprovable).unwrap();
    let res1_b_written =
        execute_transfer_plan(&runner_b, &plan1_b, &options("studio/work", None), |_| {});
    let err1_b_written = res1_b_written
        .failed
        .expect("unprovable Written note with different content must refuse")
        .error;
    assert!(
        err1_b_written.contains("studio/work/WRK-2")
            && err1_b_written.contains("different content")
            && err1_b_written.contains("--cancel --leave-copy"),
        "{err1_b_written}"
    );
    assert!(
        rig_b
            .open_app("own")
            .get_by_uid(&t1_a.uid)
            .unwrap()
            .is_some()
    );
    // Close B's intent with --cancel --leave-copy cleanly.
    cancel_open_transfer_with_options(&runner_b, &unprovable, true).unwrap();

    // --- 2a & 2b) Two computers, IDENTICAL content: B's --cancel must NOT delete A's copy,
    // both at Reserved and at Written!
    let t2_a = rig_a.open_app("own").add("Synced identical 2").unwrap();
    let a_file2 = find_md_by_uid(&own_a_dir, &t2_a.uid);
    std::fs::copy(&a_file2, own_b_dir.join(a_file2.file_name().unwrap())).unwrap();
    rig_b.open_app("own").reconcile(now_ms()).unwrap();

    let plan2_b = remote_plan_for(
        &rig_b,
        "own",
        "studio/work",
        &dst_cfg,
        std::slice::from_ref(&t2_a.key),
    );
    // B stops at Reserved (WRK-3).
    assert!(
        execute_transfer_plan(
            &runner_b,
            &plan2_b,
            &options("studio/work", Some(TransferStopPoint::AfterReserved)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let intent2_reserved = load_open_transfer(&rig_b.transfers_dir, &t2_a.uid)
        .unwrap()
        .unwrap();
    assert_eq!(intent2_reserved.reserved_key.as_deref(), Some("WRK-3"));

    // A moves its identical OWN-2 -> stored at WRK-4!
    let plan2_a = remote_plan_for(
        &rig_a,
        "own",
        "studio/work",
        &dst_cfg,
        std::slice::from_ref(&t2_a.key),
    );
    let res2_a = execute_transfer_plan(&runner_a, &plan2_a, &options("studio/work", None), |_| {});
    assert_eq!(res2_a.failed, None);
    assert_eq!(res2_a.moved[0].to_key, TaskKey::new("WRK", 4));

    // At Reserved: B's --cancel sends DELETE with expected_key=WRK-3 -> server rejects because stored key is WRK-4!
    let cancel_res_err = cancel_open_transfer(&runner_b, &intent2_reserved)
        .unwrap_err()
        .to_string();
    assert!(
        cancel_res_err.contains("another move")
            && cancel_res_err.contains("transfer OWN-2 --to studio/work")
            && cancel_res_err.contains("--cancel --leave-copy"),
        "{cancel_res_err}"
    );
    // A's copy WRK-4 is STILL THERE!
    assert_eq!(
        remote.backend.get(t2_a.uid.clone()).unwrap().unwrap().key,
        TaskKey::new("WRK", 4)
    );

    // Now B advances to Written (idempotent PUT gets A's WRK-4, stops at AfterWritten with target_key=WRK-4, reserved_key=WRK-3):
    assert!(
        execute_transfer_plan(
            &runner_b,
            &plan2_b,
            &options("studio/work", Some(TransferStopPoint::AfterWritten)),
            |_| {},
        )
        .failed
        .is_some()
    );
    let intent2_written = load_open_transfer(&rig_b.transfers_dir, &t2_a.uid)
        .unwrap()
        .unwrap();
    assert_eq!(intent2_written.stage, TransferStage::Written);
    assert_eq!(intent2_written.reserved_key.as_deref(), Some("WRK-3"));
    assert_eq!(intent2_written.target_key.as_deref(), Some("WRK-4"));

    // At Written: B's --cancel refuses WITHOUT deleting A's WRK-4!
    let del_before = remote.counts.lock().unwrap().delete;
    let cancel_wr_err = cancel_open_transfer(&runner_b, &intent2_written)
        .unwrap_err()
        .to_string();
    assert_eq!(remote.counts.lock().unwrap().delete, del_before);
    assert!(
        cancel_wr_err.contains("another move")
            && cancel_wr_err.contains("transfer OWN-2 --to studio/work")
            && cancel_wr_err.contains("--cancel --leave-copy"),
        "{cancel_wr_err}"
    );
    assert_eq!(
        remote.backend.get(t2_a.uid.clone()).unwrap().unwrap().key,
        TaskKey::new("WRK", 4)
    );

    // Finishing B's identical move succeeds cleanly because content is identical!
    let finish2_b =
        execute_transfer_plan(&runner_b, &plan2_b, &options("studio/work", None), |_| {});
    assert_eq!(finish2_b.failed, None, "{:?}", finish2_b.failed);
    assert_eq!(finish2_b.moved[0].to_key, TaskKey::new("WRK", 4));
    assert!(
        rig_b
            .open_app("own")
            .get_by_uid(&t2_a.uid)
            .unwrap()
            .is_none()
    );

    // --- 4) Written copy mismatch (same `updated`, corrupted content) refuses BEFORE saving Written,
    // and resuming STILL refuses (never skips the check)!
    let t3 = rig_a.open_app("own").add("Corrupt check task").unwrap();
    let plan3 = remote_plan_for(
        &rig_a,
        "own",
        "studio/work",
        &dst_cfg,
        std::slice::from_ref(&t3.key),
    );
    remote.faults.lock().unwrap().corrupt_after_put_title = Some("Corrupted payload".into());
    let err3 = execute_transfer_plan(&runner_a, &plan3, &options("studio/work", None), |_| {})
        .failed
        .expect("corrupted PUT with same updated must refuse")
        .error;
    assert!(
        err3.contains("does not match the planned transfer"),
        "{err3}"
    );
    // Intent MUST still be Reserved (NOT Written)!
    assert_eq!(
        load_open_transfer(&rig_a.transfers_dir, &t3.uid)
            .unwrap()
            .unwrap()
            .stage,
        TransferStage::Reserved
    );
    // Re-running MUST still refuse (never skips the check)!
    let err3_resume =
        execute_transfer_plan(&runner_a, &plan3, &options("studio/work", None), |_| {})
            .failed
            .expect("resume after corrupt PUT must still refuse")
            .error;
    assert!(
        err3_resume.contains("does not match the planned transfer"),
        "{err3_resume}"
    );
    assert!(rig_a.open_app("own").get_by_uid(&t3.uid).unwrap().is_some());
}

#[test]
fn markdown_transfer_preserves_durable_high_water_after_target_delete_and_index_rebuild() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    let dst_dir = rig.add_markdown("dst", "DST", "");

    let s1 = rig.open_app("src").add("Move me").unwrap();
    let runner = rig.runner("src", "dst");
    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&s1.key));
    let done = execute_transfer_plan(&runner, &plan, &options("dst", None), |_| {});
    assert_eq!(done.failed, None);
    assert_eq!(done.moved[0].to_key, TaskKey::new("DST", 1));
    assert_eq!(
        std::fs::read_to_string(src_dir.join(cadet_backend_markdown::HIGH_WATER_FILE)).unwrap(),
        "high_water = 1\n"
    );
    assert_eq!(
        std::fs::read_to_string(dst_dir.join(cadet_backend_markdown::HIGH_WATER_FILE)).unwrap(),
        "high_water = 1\n"
    );

    rig.open_app("dst").delete(&TaskKey::new("DST", 1)).unwrap();
    std::fs::remove_file(&rig.index_path).unwrap();

    let next_dst = rig.open_app("dst").add("After rebuild").unwrap();
    assert_eq!(next_dst.key, TaskKey::new("DST", 2));
    let next_src = rig.open_app("src").add("Source after rebuild").unwrap();
    assert_eq!(next_src.key, TaskKey::new("SRC", 2));
}

#[test]
fn markdown_transfer_of_foreign_prefix_task_does_not_pollute_source_high_water() {
    let mut rig = TestRig::new();
    let src_dir = rig.add_markdown("src", "SRC", "");
    rig.add_markdown("dst", "DST", "");

    let foreign_uid = TaskUid::generate();
    std::fs::write(
        src_dir.join("foreign.md"),
        format!(
            "---\nuid: {}\nkey: OTHER-999\ntitle: Foreign\nstate: todo\n\
             created: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n",
            foreign_uid.as_str()
        ),
    )
    .unwrap();
    rig.open_app("src").reconcile(now_ms()).unwrap();
    let runner = rig.runner("src", "dst");
    let plan = rig.plan_for("src", "dst", &[TaskKey::new("OTHER", 999)]);
    let done = execute_transfer_plan(&runner, &plan, &options("dst", None), |_| {});
    assert_eq!(done.failed, None, "{:?}", done.failed);
    assert!(
        !src_dir
            .join(cadet_backend_markdown::HIGH_WATER_FILE)
            .exists()
    );
    let next_src = rig.open_app("src").add("First native").unwrap();
    assert_eq!(next_src.key, TaskKey::new("SRC", 1));
}

#[test]
fn local_db_transfer_persists_high_water_across_index_rebuild() {
    let mut rig = TestRig::new();
    let src_db = rig.add_local_db("src", "SRC", "");
    let dst_db = rig.add_local_db("dst", "DST", "");

    let s1 = rig.open_app("src").add("Move me").unwrap();
    let runner = rig.runner("src", "dst");
    let plan = rig.plan_for("src", "dst", std::slice::from_ref(&s1.key));
    let done = execute_transfer_plan(&runner, &plan, &options("dst", None), |_| {});
    assert_eq!(done.failed, None);
    assert_eq!(done.moved[0].to_key, TaskKey::new("DST", 1));

    let meta_hw = |db: &PathBuf| -> String {
        rusqlite::Connection::open(db)
            .unwrap()
            .query_row("SELECT v FROM meta WHERE k = 'high_water'", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    assert_eq!(meta_hw(&src_db), "1");
    assert_eq!(meta_hw(&dst_db), "1");

    rig.open_app("dst").delete(&TaskKey::new("DST", 1)).unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let p = rig.index_path.with_file_name(format!("index.db{suffix}"));
        if p.exists() {
            std::fs::remove_file(p).unwrap();
        }
    }

    let next_dst = rig.open_app("dst").add("After rebuild").unwrap();
    assert_eq!(next_dst.key, TaskKey::new("DST", 2));
    let next_src = rig.open_app("src").add("Source after rebuild").unwrap();
    assert_eq!(next_src.key, TaskKey::new("SRC", 2));
}

struct ScopedBackend {
    inner: Box<dyn cadet_core::Backend>,
    caps: cadet_core::SourceCapabilities,
}

impl cadet_core::Backend for ScopedBackend {
    fn capabilities(&self) -> cadet_core::SourceCapabilities {
        self.caps
    }
    fn load_project(&self) -> Result<ProjectConfig, cadet_core::BackendError> {
        self.inner.load_project()
    }
    fn save_project(&self, cfg: ProjectConfig) -> Result<(), cadet_core::BackendError> {
        self.inner.save_project(cfg)
    }
    fn get(&self, uid: TaskUid) -> Result<Option<Task>, cadet_core::BackendError> {
        self.inner.get(uid)
    }
    fn put(
        &self,
        task: Task,
        expected: Option<cadet_core::Revision>,
        options: cadet_core::PutOptions,
    ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
        self.inner.put(task, expected, options)
    }
    fn delete(
        &self,
        uid: TaskUid,
        expected: Option<cadet_core::Revision>,
    ) -> Result<(), cadet_core::BackendError> {
        self.inner.delete(uid, expected)
    }
    fn adopt(
        &self,
        path: String,
        uid: TaskUid,
        key: TaskKey,
        now: jiff::Timestamp,
        possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, cadet_core::BackendError> {
        self.inner.adopt(path, uid, key, now, possible_duplicate_of)
    }
    fn scan(
        &self,
        since: Option<cadet_core::Cursor>,
    ) -> Result<cadet_core::ChangeSet, cadet_core::BackendError> {
        self.inner.scan(since)
    }
    fn has_authoritative_snapshots(&self) -> bool {
        self.inner.has_authoritative_snapshots()
    }
    fn snapshots_are_complete_truth(&self) -> bool {
        self.inner.snapshots_are_complete_truth()
    }
}

struct CappedRunner<'a> {
    rig: &'a TestRig,
    src_db: PathBuf,
    dst_db: PathBuf,
    src_caps: cadet_core::SourceCapabilities,
    dst_caps: cadet_core::SourceCapabilities,
}

impl TransferRunner for CappedRunner<'_> {
    fn transfers_dir(&self) -> &Path {
        &self.rig.transfers_dir
    }
    fn with_source<T>(&self, f: impl FnOnce(&App) -> Result<T, AppError>) -> Result<T, AppError> {
        let backend = cadet_backend_local_db::LocalDbBackend::open(&self.src_db).unwrap();
        let app = App::new(
            Box::new(ScopedBackend {
                inner: Box::new(backend),
                caps: self.src_caps,
            }),
            SqliteIndex::open(&self.rig.index_path).unwrap(),
            None,
            "src".into(),
        )
        .with_transfers_dir(self.rig.transfers_dir.clone());
        f(&app)
    }
    fn with_target<T>(&self, f: impl FnOnce(&App) -> Result<T, AppError>) -> Result<T, AppError> {
        let backend = cadet_backend_local_db::LocalDbBackend::open(&self.dst_db).unwrap();
        let app = App::new(
            Box::new(ScopedBackend {
                inner: Box::new(backend),
                caps: self.dst_caps,
            }),
            SqliteIndex::open(&self.rig.index_path).unwrap(),
            None,
            "dst".into(),
        )
        .with_transfers_dir(self.rig.transfers_dir.clone());
        f(&app)
    }
}

struct CappedTransferFixture {
    rig: TestRig,
    src_db: PathBuf,
    dst_db: PathBuf,
}

impl CappedTransferFixture {
    fn new() -> Self {
        let mut rig = TestRig::new();
        let src_db = rig.add_local_db("src", "SRC", "");
        let dst_db = rig.add_local_db("dst", "DST", "");
        Self {
            rig,
            src_db,
            dst_db,
        }
    }

    fn runner(
        &self,
        src_caps: cadet_core::SourceCapabilities,
        dst_caps: cadet_core::SourceCapabilities,
    ) -> CappedRunner<'_> {
        CappedRunner {
            rig: &self.rig,
            src_db: self.src_db.clone(),
            dst_db: self.dst_db.clone(),
            src_caps,
            dst_caps,
        }
    }

    fn no_transfer_out(&self) -> CappedRunner<'_> {
        self.runner(
            cadet_core::SourceCapabilities {
                transfer_out: false,
                ..cadet_core::SourceCapabilities::full()
            },
            cadet_core::SourceCapabilities::full(),
        )
    }

    fn no_transfer_in(&self) -> CappedRunner<'_> {
        self.runner(
            cadet_core::SourceCapabilities::full(),
            cadet_core::SourceCapabilities {
                transfer_in: false,
                ..cadet_core::SourceCapabilities::full()
            },
        )
    }

    fn assert_source_unchanged(&self, expected: &[&Task]) {
        let src = self.rig.open_app("src");
        for task in expected {
            let current = src.get_by_key(&task.key).unwrap();
            assert_eq!(current.uid, task.uid);
            assert_eq!(current.title, task.title);
            assert_eq!(current.state, task.state);
        }
    }

    fn assert_no_open_transfer_records(&self, uids: &[&TaskUid]) {
        for uid in uids {
            assert!(
                load_open_transfer(&self.rig.transfers_dir, uid)
                    .unwrap()
                    .is_none()
            );
        }
        let (open, malformed) = load_all_open_transfers(&self.rig.transfers_dir).unwrap();
        assert!(open.is_empty() && malformed.is_empty());
        if self.rig.transfers_dir.exists() {
            let entries: Vec<String> = std::fs::read_dir(&self.rig.transfers_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                entries.iter().all(|name| name == ".lock"),
                "unexpected entries in transfers_dir: {entries:?}"
            );
        }
    }

    fn assert_plan_refused(
        &self,
        runner: &CappedRunner<'_>,
        plan: &TransferPlan,
        opts: &TransferOptions,
        expected: cadet_core::Capability,
        source_tasks: &[&Task],
    ) {
        let report = execute_transfer_plan(runner, plan, opts, |_| {});
        assert!(report.moved.is_empty());
        let failed = report.failed.as_ref().unwrap();
        assert!(
            failed.error.contains(expected.label()),
            "expected `{}` in `{}`",
            expected.label(),
            failed.error
        );
        self.assert_source_unchanged(source_tasks);
        assert!(self.rig.open_app("dst").list(true).unwrap().is_empty());
        let uids: Vec<&TaskUid> = source_tasks.iter().map(|t| &t.uid).collect();
        self.assert_no_open_transfer_records(&uids);
    }

    fn seed_written_transfer(&self, task: &Task) -> cadet_app::OpenTransfer {
        let plan = self
            .rig
            .plan_for("src", "dst", std::slice::from_ref(&task.key));
        let full_runner = self.rig.runner("src", "dst");
        let stop_written = options("dst", Some(TransferStopPoint::AfterWritten));
        let stopped = execute_transfer_plan(&full_runner, &plan, &stop_written, |_| {});
        assert!(stopped.failed.is_some());
        let written = load_open_transfer(&self.rig.transfers_dir, &task.uid)
            .unwrap()
            .expect("open Written intent should exist");
        assert_eq!(written.stage, TransferStage::Written);
        assert!(!written.drop_fields);
        assert!(written.target_committed);
        assert_eq!(self.rig.open_app("dst").list(true).unwrap().len(), 1);
        written
    }
}

#[test]
fn fresh_single_transfer_fails_closed_without_transfer_out() {
    let f = CappedTransferFixture::new();
    let s1 = f.rig.open_app("src").add("Stay put").unwrap();
    let plan = f.rig.plan_for("src", "dst", std::slice::from_ref(&s1.key));
    f.assert_plan_refused(
        &f.no_transfer_out(),
        &plan,
        &options("dst", None),
        cadet_core::Capability::TransferOut,
        &[&s1],
    );
}

#[test]
fn fresh_single_transfer_fails_closed_without_transfer_in() {
    let f = CappedTransferFixture::new();
    let s1 = f.rig.open_app("src").add("Stay put").unwrap();
    let plan = f.rig.plan_for("src", "dst", std::slice::from_ref(&s1.key));
    f.assert_plan_refused(
        &f.no_transfer_in(),
        &plan,
        &options("dst", None),
        cadet_core::Capability::TransferIn,
        &[&s1],
    );
}

#[test]
fn chunked_local_transfer_fails_closed_without_transfer_out() {
    let f = CappedTransferFixture::new();
    let s1 = f.rig.open_app("src").add("Stay put").unwrap();
    let s2 = f.rig.open_app("src").add("Stay put too").unwrap();
    let plan = f
        .rig
        .plan_for("src", "dst", &[s1.key.clone(), s2.key.clone()]);
    f.assert_plan_refused(
        &f.no_transfer_out(),
        &plan,
        &options("dst", None),
        cadet_core::Capability::TransferOut,
        &[&s1, &s2],
    );
}

#[test]
fn chunked_local_transfer_fails_closed_without_transfer_in() {
    let f = CappedTransferFixture::new();
    let s1 = f.rig.open_app("src").add("Stay put").unwrap();
    let s2 = f.rig.open_app("src").add("Stay put too").unwrap();
    let plan = f
        .rig
        .plan_for("src", "dst", &[s1.key.clone(), s2.key.clone()]);
    f.assert_plan_refused(
        &f.no_transfer_in(),
        &plan,
        &options("dst", None),
        cadet_core::Capability::TransferIn,
        &[&s1, &s2],
    );
}

#[test]
fn sub_tasks_batch_transfer_fails_closed_without_transfer_out() {
    let f = CappedTransferFixture::new();
    let s1 = f.rig.open_app("src").add("Stay put").unwrap();
    let s2 = f.rig.open_app("src").add("Stay put too").unwrap();
    let plan = f
        .rig
        .plan_for("src", "dst", &[s1.key.clone(), s2.key.clone()]);
    let mut sub_opts = options("dst", None);
    sub_opts.with_sub_tasks = true;
    f.assert_plan_refused(
        &f.no_transfer_out(),
        &plan,
        &sub_opts,
        cadet_core::Capability::TransferOut,
        &[&s1, &s2],
    );
}

#[test]
fn sub_tasks_batch_transfer_fails_closed_without_transfer_in() {
    let f = CappedTransferFixture::new();
    let s1 = f.rig.open_app("src").add("Stay put").unwrap();
    let s2 = f.rig.open_app("src").add("Stay put too").unwrap();
    let plan = f
        .rig
        .plan_for("src", "dst", &[s1.key.clone(), s2.key.clone()]);
    let mut sub_opts = options("dst", None);
    sub_opts.with_sub_tasks = true;
    f.assert_plan_refused(
        &f.no_transfer_in(),
        &plan,
        &sub_opts,
        cadet_core::Capability::TransferIn,
        &[&s1, &s2],
    );
}

#[test]
fn ensure_transfer_target_committed_fails_closed_without_transfer_in() {
    let f = CappedTransferFixture::new();
    let s1 = f.rig.open_app("src").add("Stay put").unwrap();
    let commit_err = f
        .no_transfer_in()
        .with_target(|app| {
            app.ensure_transfer_target_committed(&s1, "src", &s1.key, None, "cancel", "notice")
        })
        .unwrap_err();
    assert!(matches!(
        commit_err,
        AppError::Backend(BackendError::Unsupported { ref capability })
            if capability == cadet_core::Capability::TransferIn.label()
    ));
    f.assert_source_unchanged(&[&s1]);
    assert!(f.rig.open_app("dst").list(true).unwrap().is_empty());
}

#[test]
fn written_transfer_resume_fails_closed_without_transfer_out() {
    let f = CappedTransferFixture::new();
    let s1 = f.rig.open_app("src").add("Stay put").unwrap();
    let mut written = f.seed_written_transfer(&s1);
    written.target_committed = false;
    cadet_app::save_open_transfer(&f.rig.transfers_dir, &written).unwrap();

    let mut resume_drop = options("dst", None);
    resume_drop.drop_fields = true;
    let resume_plan = f.rig.plan_for("src", "dst", std::slice::from_ref(&s1.key));
    let resume_err =
        execute_transfer_plan(&f.no_transfer_out(), &resume_plan, &resume_drop, |_| {});
    assert!(resume_err.moved.is_empty());
    assert!(
        resume_err
            .failed
            .as_ref()
            .unwrap()
            .error
            .contains(cadet_core::Capability::TransferOut.label())
    );
    f.assert_source_unchanged(&[&s1]);
    let dst_tasks = f.rig.open_app("dst").list(true).unwrap();
    assert_eq!(dst_tasks.len(), 1);
    assert_eq!(dst_tasks[0].title, "Stay put");
    let written_after = load_open_transfer(&f.rig.transfers_dir, &s1.uid)
        .unwrap()
        .expect("intent should remain after failed resume");
    assert_eq!(written_after.stage, TransferStage::Written);
    assert!(!written_after.drop_fields);
    assert!(!written_after.target_committed);
}

#[test]
fn cancel_open_transfer_fails_closed_without_transfer_out() {
    let f = CappedTransferFixture::new();
    let s1 = f.rig.open_app("src").add("Stay put").unwrap();
    let written = f.seed_written_transfer(&s1);

    let cancel_err =
        cancel_open_transfer_with_options(&f.no_transfer_out(), &written, false).unwrap_err();
    assert!(matches!(
        cancel_err,
        AppError::Backend(BackendError::Unsupported { ref capability })
            if capability == cadet_core::Capability::TransferOut.label()
    ));
    f.assert_source_unchanged(&[&s1]);
    let dst_tasks = f.rig.open_app("dst").list(true).unwrap();
    assert_eq!(dst_tasks.len(), 1);
    assert_eq!(dst_tasks[0].title, "Stay put");
    let kept = load_open_transfer(&f.rig.transfers_dir, &s1.uid)
        .unwrap()
        .expect("intent should remain after failed cancel");
    assert_eq!(kept.stage, TransferStage::Written);
    assert!(kept.target_committed);
}

#[test]
fn transfer_plan_refuses_before_writing_intent_when_prefix_migration_open() {
    struct MigrationRunner<'a> {
        rig: &'a TestRig,
        from: &'a str,
        to: &'a str,
        migrations: PathBuf,
    }
    impl TransferRunner for MigrationRunner<'_> {
        fn transfers_dir(&self) -> &Path {
            &self.rig.transfers_dir
        }
        fn with_source<T>(
            &self,
            f: impl FnOnce(&App) -> Result<T, AppError>,
        ) -> Result<T, AppError> {
            let app = self
                .rig
                .open_app(self.from)
                .with_migrations_dir(self.migrations.clone());
            f(&app)
        }
        fn with_target<T>(
            &self,
            f: impl FnOnce(&App) -> Result<T, AppError>,
        ) -> Result<T, AppError> {
            let app = self
                .rig
                .open_app(self.to)
                .with_migrations_dir(self.migrations.clone());
            f(&app)
        }
    }

    for blocked_side in ["src", "dst"] {
        let mut rig = TestRig::new();
        let src_dir = rig.add_markdown("src", "SRC", "");
        let dst_dir = rig.add_markdown("dst", "DST", "");
        let migrations = rig._dir.path().join("migrations");

        let s1 = rig.open_app("src").add("Stay put").unwrap();
        let _d1 = rig.open_app("dst").add("Target task").unwrap();
        let plan = rig.plan_for("src", "dst", std::slice::from_ref(&s1.key));

        let blocked_dir = if blocked_side == "src" {
            src_dir
        } else {
            dst_dir
        };
        let cfg_path = blocked_dir.join("project.toml");
        let blocked_app = rig
            .open_app(blocked_side)
            .with_migrations_dir(migrations.clone());
        let interrupted = blocked_app
            .rename_prefix_with_stop(
                "REN",
                Some(&cfg_path),
                || {
                    std::fs::read_to_string(&cfg_path)
                        .map_err(|e| BackendError::Io(e.to_string()).into())
                },
                |body| {
                    std::fs::write(&cfg_path, body)
                        .map_err(|e| BackendError::Io(e.to_string()).into())
                },
                1_000,
                Some(cadet_app::PrefixRenameStopPoint::AfterJournalStarted),
            )
            .unwrap_err();
        assert!(
            interrupted.to_string().contains("interrupted"),
            "{interrupted}"
        );

        let runner = MigrationRunner {
            rig: &rig,
            from: "src",
            to: "dst",
            migrations: migrations.clone(),
        };
        let report = execute_transfer_plan(&runner, &plan, &TransferOptions::default(), |_| {});
        assert!(report.moved.is_empty(), "{blocked_side}: {report:?}");
        let failure = report
            .failed
            .as_ref()
            .expect("must fail when migration open");
        assert!(
            failure.error.contains("interrupted prefix rename"),
            "{blocked_side}: {}",
            failure.error
        );
        let (open, unreadable) = load_all_open_transfers(&rig.transfers_dir).unwrap();
        assert!(
            open.is_empty(),
            "{blocked_side}: open intents leaked: {open:?}"
        );
        assert!(unreadable.is_empty());

        let resumed = blocked_app
            .rename_prefix(
                "REN",
                Some(&cfg_path),
                || {
                    std::fs::read_to_string(&cfg_path)
                        .map_err(|e| BackendError::Io(e.to_string()).into())
                },
                |body| {
                    std::fs::write(&cfg_path, body)
                        .map_err(|e| BackendError::Io(e.to_string()).into())
                },
                2_000,
            )
            .unwrap();
        assert!(resumed.resumed, "{blocked_side}");
    }
}
