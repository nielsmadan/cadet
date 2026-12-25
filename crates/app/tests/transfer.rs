use cadet_app::{
    App, AppError, ForeignProjectInfo, ForeignProjectReader, ForeignProjectSnapshot, GitNet,
    TaskChanges, TransferOptions, TransferPlan, TransferRunner, TransferStage, TransferStopPoint,
    cancel_open_transfer, cancel_open_transfer_with_options, check_task_compatibility,
    check_task_compatibility_with_extras, execute_transfer_plan, load_all_open_transfers,
    load_open_transfer, topological_order,
};
use cadet_backend_local_db::{LocalDbBackend, Place};
use cadet_backend_markdown::MarkdownBackend;
use cadet_core::{Backend, FieldValue, ProjectConfig, TaskKey, TaskUid};
use cadet_store_sqlite::SqliteIndex;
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
                    complete: snapshot.complete,
                    incomplete_paths,
                    terminal: cfg.workflow.terminal,
                    tasks: tasks.into_values().collect(),
                    unsafe_uids,
                    unidentified,
                    transfers,
                })
            }
            cadet_core::ChangeSet::Delta { .. } => unreachable!(),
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
    ) -> Result<cadet_core::Task, cadet_core::BackendError> {
        self.inner.adopt(path, uid, key, now)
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
    ) -> Result<Option<cadet_core::Task>, cadet_core::BackendError> {
        self.inner
            .preview_transferred_markdown(task, source_text, dropped_fields, state_mapped)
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
        expected: Option<cadet_core::Revision>,
        create_new: bool,
    ) -> Result<cadet_core::Revision, cadet_core::BackendError> {
        self.inner.write_transferred_markdown(
            task,
            source_text,
            dropped_fields,
            state_mapped,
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
        drop_fields: false,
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
        drop_fields: true,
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
        drop_fields: true,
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
        drop_fields: false,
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
        drop_fields: true,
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
        drop_fields: true,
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
