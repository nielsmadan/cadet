use cadet_app::{
    App, AppError, ClientDelete, ClientWrite, ForeignProjectInfo, ForeignProjectReader,
    ForeignProjectSnapshot, GitError, GitNet, OpenTransfer, RemoteUndoRefusal, RemoteUndoStatus,
    TaskChanges, TransferStage, UndoEffect, WriteActor, WriteActorKind, save_open_transfer,
};
use cadet_backend_local_db::LocalDbBackend;
use cadet_backend_markdown::MarkdownBackend;
use cadet_core::{Priority, Task, TaskKey, TaskUid, WriteOperation, revision};
use cadet_store_sqlite::SqliteIndex;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const DEFAULT_CONFIG: &str = r#"[project]
id = "demo"
name = "Demo"
prefix = "DEM"

[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[priorities]
values = ["urgent", "high", "normal", "low"]
default = "normal"
"#;

struct Fixture {
    _dir: tempfile::TempDir,
    vault: PathBuf,
    repo: PathBuf,
    index_path: PathBuf,
    transfers_dir: PathBuf,
    app: App,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let repo = dir.path().join("demo.git");
        let index_path = dir.path().join("index.db");
        let transfers_dir = dir.path().join("transfers");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(vault.join("project.toml"), DEFAULT_CONFIG).unwrap();
        let index = SqliteIndex::open(&index_path).unwrap();
        let git = GitNet::new(repo.clone(), vault.clone());
        let app = App::new(
            Box::new(MarkdownBackend::new(vault.clone())),
            index,
            Some(git),
            "demo".into(),
        )
        .with_transfers_dir(transfers_dir.clone());
        app.reconcile(1_000).unwrap();
        Self {
            _dir: dir,
            vault,
            repo,
            index_path,
            transfers_dir,
            app,
        }
    }

    fn with_foreign_reader(mut self, reader: Arc<dyn ForeignProjectReader>) -> Self {
        let index = SqliteIndex::open(&self.index_path).unwrap();
        let git = GitNet::new(self.repo.clone(), self.vault.clone());
        self.app = App::new(
            Box::new(MarkdownBackend::new(self.vault.clone())),
            index,
            Some(git),
            "demo".into(),
        )
        .with_transfers_dir(self.transfers_dir.clone())
        .with_foreign_reader(reader);
        self
    }

    fn seed_history(&self) -> Task {
        self.app.add("Baseline task").unwrap()
    }

    fn remote_create(
        &self,
        command: &TaskUid,
        title: &str,
        body: &str,
        parent: Option<TaskUid>,
    ) -> Task {
        self.remote_create_with(command, title, body, parent, Vec::new(), Priority::Normal)
    }

    fn remote_create_with(
        &self,
        command: &TaskUid,
        title: &str,
        body: &str,
        parent: Option<TaskUid>,
        depends_on: Vec<String>,
        priority: Priority,
    ) -> Task {
        let number = self.app.reserve_key("DEM").unwrap();
        let now = jiff::Timestamp::now();
        let task = Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("DEM", number),
            title: title.into(),
            state: "todo".into(),
            created: now,
            updated: now,
            due: None,
            priority,
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on,
            parent,
            fields: BTreeMap::new(),
            body: body.into(),
        };
        self.app
            .apply_client_write(ClientWrite {
                task: task.clone(),
                expected: None,
                operation: Some(WriteOperation::Edit),
                command: Some(command.clone()),
                actor: None,
                normalize_due_spelling: true,
                set: BTreeSet::new(),
                transfer_from: None,
                priority_from_client_name: true,
                parent_aware: true,
                allow_open_sub_tasks: false,
            })
            .unwrap();
        self.app.get_by_uid(&task.uid).unwrap().unwrap()
    }

    fn remote_create_as(
        &self,
        actor: WriteActor,
        command: Option<&TaskUid>,
        title: &str,
        body: &str,
        parent: Option<TaskUid>,
    ) -> Task {
        let number = self.app.reserve_key("DEM").unwrap();
        let now = jiff::Timestamp::now();
        let task = Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("DEM", number),
            title: title.into(),
            state: "todo".into(),
            created: now,
            updated: now,
            due: None,
            priority: Priority::Normal,
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent,
            fields: BTreeMap::new(),
            body: body.into(),
        };
        self.app
            .apply_client_write(ClientWrite {
                task: task.clone(),
                expected: None,
                operation: Some(WriteOperation::Edit),
                command: command.cloned(),
                actor: Some(actor),
                normalize_due_spelling: true,
                set: BTreeSet::new(),
                transfer_from: None,
                priority_from_client_name: true,
                parent_aware: true,
                allow_open_sub_tasks: false,
            })
            .unwrap();
        self.app.get_by_uid(&task.uid).unwrap().unwrap()
    }

    fn remote_edit(
        &self,
        command: &TaskUid,
        uid: &TaskUid,
        mutate: impl FnOnce(&mut Task),
        set: &[&str],
    ) -> Task {
        let current = self.app.get_by_uid(uid).unwrap().unwrap();
        let expected = revision(&current);
        let mut next = current.clone();
        mutate(&mut next);
        next.updated = jiff::Timestamp::now();
        self.app
            .apply_client_write(ClientWrite {
                task: next,
                expected: Some(expected),
                operation: Some(WriteOperation::Edit),
                command: Some(command.clone()),
                actor: None,
                normalize_due_spelling: false,
                set: set.iter().map(|s| (*s).to_string()).collect(),
                transfer_from: None,
                priority_from_client_name: true,
                parent_aware: true,
                allow_open_sub_tasks: false,
            })
            .unwrap();
        self.app.get_by_uid(uid).unwrap().unwrap()
    }

    fn remote_edit_as(
        &self,
        actor: WriteActor,
        command: Option<&TaskUid>,
        uid: &TaskUid,
        mutate: impl FnOnce(&mut Task),
        set: &[&str],
    ) -> Task {
        let current = self.app.get_by_uid(uid).unwrap().unwrap();
        let expected = revision(&current);
        let mut next = current.clone();
        mutate(&mut next);
        next.updated = jiff::Timestamp::now();
        self.app
            .apply_client_write(ClientWrite {
                task: next,
                expected: Some(expected),
                operation: Some(WriteOperation::Edit),
                command: command.cloned(),
                actor: Some(actor),
                normalize_due_spelling: false,
                set: set.iter().map(|s| (*s).to_string()).collect(),
                transfer_from: None,
                priority_from_client_name: true,
                parent_aware: true,
                allow_open_sub_tasks: false,
            })
            .unwrap();
        self.app.get_by_uid(uid).unwrap().unwrap()
    }

    fn remote_delete(&self, command: &TaskUid, uid: &TaskUid) {
        let current = self.app.get_by_uid(uid).unwrap().unwrap();
        self.app
            .delete_for_client(ClientDelete {
                uid,
                expected: Some(revision(&current)),
                expected_key: Some(current.key.clone()),
                strict_revision: true,
                parent_aware: true,
                command: Some(command.clone()),
                actor: None,
            })
            .unwrap();
    }

    fn remote_delete_as(&self, actor: WriteActor, command: Option<&TaskUid>, uid: &TaskUid) {
        let current = self.app.get_by_uid(uid).unwrap().unwrap();
        self.app
            .delete_for_client(ClientDelete {
                uid,
                expected: Some(revision(&current)),
                expected_key: Some(current.key.clone()),
                strict_revision: true,
                parent_aware: true,
                command: command.cloned(),
                actor: Some(actor),
            })
            .unwrap();
    }

    fn task_path(&self, uid: &TaskUid) -> PathBuf {
        PathBuf::from(self.app.load_detail_by_uid(uid).unwrap().2.unwrap())
    }

    fn raw_git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .arg("--git-dir")
            .arg(&self.repo)
            .arg("--work-tree")
            .arg(&self.vault)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn append_raw_commit(&self, extra_headers: &str, message: &str) -> String {
        let head = self.raw_git(&["rev-parse", "HEAD"]).trim().to_string();
        let tree = self
            .raw_git(&["rev-parse", &format!("{head}^{{tree}}")])
            .trim()
            .to_string();
        let body = format!(
            "tree {tree}\nparent {head}\nauthor cadet <cadet@localhost> 1798533700 +0000\ncommitter cadet <cadet@localhost> 1798533700 +0000\n{extra_headers}\n{message}\n"
        );
        let mut child = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .arg("--git-dir")
            .arg(&self.repo)
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let commit_id = String::from_utf8(out.stdout).unwrap().trim().to_string();
        self.raw_git(&["update-ref", "HEAD", &commit_id, &head]);
        commit_id
    }

    fn assert_no_path_leak(&self, err: &RemoteUndoRefusal, extra_forbidden: &[&str]) {
        let text = err.to_string();
        let vault_str = self.vault.display().to_string();
        assert!(
            !text.contains(&vault_str),
            "refusal leaked vault path: {text}"
        );
        assert!(
            !text.contains(".md"),
            "refusal leaked markdown filename: {text}"
        );
        for token in extra_forbidden {
            assert!(!text.contains(token), "refusal leaked `{token}`: {text}");
        }
    }

    fn vault_snapshot(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = path.symlink_metadata().unwrap();
                if meta.is_dir() {
                    walk(&path, out);
                } else if meta.is_file() {
                    out.push((path.clone(), std::fs::read(&path).unwrap()));
                }
            }
        }
        walk(&self.vault, &mut out);
        out.sort();
        out
    }
}

struct MockForeignReader {
    peers: Vec<ForeignProjectInfo>,
    snaps: BTreeMap<String, ForeignProjectSnapshot>,
}

impl ForeignProjectReader for MockForeignReader {
    fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, cadet_app::AppError> {
        Ok(self.peers.clone())
    }

    fn read_project_fresh(
        &self,
        project_id: &str,
    ) -> Result<ForeignProjectSnapshot, cadet_app::AppError> {
        self.snaps.get(project_id).cloned().ok_or_else(|| {
            cadet_core::BackendError::Io(format!("cannot open /srv/secret/{project_id}")).into()
        })
    }
}

fn empty_peer_snapshot() -> ForeignProjectSnapshot {
    ForeignProjectSnapshot {
        complete: true,
        incomplete_paths: Vec::new(),
        prefix: String::new(),
        prefix_aliases: Vec::new(),
        states: vec!["todo".into(), "done".into()],
        terminal: vec!["done".into()],
        priorities: cadet_core::Priorities::default(),
        tasks: Vec::new(),
        unsafe_uids: BTreeSet::new(),
        unidentified: Vec::new(),
        unidentified_parents: Vec::new(),
        hidden_sub_task_uids: BTreeSet::new(),
        sub_tasks_incomplete: false,
        sub_task_projects: Vec::new(),
        transfers: Vec::new(),
    }
}

fn peer_task(
    uid: TaskUid,
    prefix: &str,
    number: u32,
    depends_on: Vec<String>,
    parent: Option<TaskUid>,
) -> Task {
    Task {
        uid,
        key: TaskKey::new(prefix, number),
        title: format!("Peer task {number}"),
        state: "todo".into(),
        created: jiff::Timestamp::UNIX_EPOCH,
        updated: jiff::Timestamp::UNIX_EPOCH,
        due: None,
        priority: Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on,
        parent,
        fields: BTreeMap::new(),
        body: String::new(),
    }
}

#[test]
fn preview_accepts_remote_create_edit_and_delete_without_touching_vault() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let cmd_create = TaskUid::generate();
    let created = f.remote_create(&cmd_create, "Remote alpha", "initial body", None);
    let before_files = f.vault_snapshot();
    let preview_create = f.app.preview_remote_undo(&cmd_create).unwrap();
    assert_eq!(f.vault_snapshot(), before_files);
    assert_eq!(preview_create.command_id, cmd_create);
    assert_eq!(preview_create.keys, vec![created.key.clone()]);
    assert_eq!(preview_create.tasks.len(), 1);
    assert_eq!(preview_create.tasks[0].effect, UndoEffect::Removed);
    let verified = f
        .app
        .verify_remote_undo_preview(
            &cmd_create,
            &preview_create.op_id,
            &preview_create.preview_token,
        )
        .unwrap();
    assert_eq!(verified, preview_create);

    let cmd_edit = TaskUid::generate();
    f.remote_edit(
        &cmd_edit,
        &created.uid,
        |t| {
            t.state = "doing".into();
            t.priority = Priority::High;
            t.body = "updated body".into();
        },
        &["state", "priority"],
    );
    let preview_edit = f.app.preview_remote_undo(&cmd_edit).unwrap();
    assert_eq!(preview_edit.keys, vec![created.key.clone()]);
    assert_eq!(preview_edit.tasks.len(), 1);
    match &preview_edit.tasks[0].effect {
        UndoEffect::Changed { values, body } => {
            assert!(*body);
            assert!(values.contains(&("state".into(), "todo".into())));
            assert!(values.contains(&("priority".into(), "normal".into())));
        }
        other => panic!("expected Changed, got {other:?}"),
    }

    let cmd_delete = TaskUid::generate();
    f.remote_delete(&cmd_delete, &created.uid);
    let preview_delete = f.app.preview_remote_undo(&cmd_delete).unwrap();
    assert_eq!(preview_delete.keys, vec![created.key.clone()]);
    assert_eq!(preview_delete.tasks.len(), 1);
    assert_eq!(preview_delete.tasks[0].effect, UndoEffect::Restored);
}

#[test]
fn preview_accepts_multi_task_command_with_interleaved_snapshot_and_unrelated_edits() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let t1 = f.app.add("Task one").unwrap();
    let hand_uid = TaskUid::generate();
    let hand_path = f.vault.join("untracked-before.md");
    std::fs::write(
        &hand_path,
        format!(
            "---\nuid: {}\nkey: DEM-9\ntitle: \"Untracked task\"\nstate: todo\ncreated: 2026-12-01T00:00:00Z\nupdated: 2026-12-01T00:00:00Z\n---\n\nbody\n",
            hand_uid.as_str()
        ),
    )
    .unwrap();
    f.app.reconcile(2_000).unwrap();

    let cmd_multi = TaskUid::generate();
    f.remote_edit(&cmd_multi, &t1.uid, |t| t.state = "done".into(), &["state"]);
    f.remote_edit(
        &cmd_multi,
        &hand_uid,
        |t| t.state = "done".into(),
        &["state"],
    );

    let other_cmd = TaskUid::generate();
    let unrelated = f.remote_create(&other_cmd, "Unrelated remote", "", None);
    f.app.set_state(&unrelated.key, "doing").unwrap();

    let preview = f.app.preview_remote_undo(&cmd_multi).unwrap();
    assert_eq!(preview.keys, vec![t1.key.clone(), TaskKey::new("DEM", 9)]);
    assert_eq!(preview.tasks.len(), 2);
    assert_eq!(preview.changes.len(), 2);

    f.app.set_state(&unrelated.key, "done").unwrap();
    let verified = f
        .app
        .verify_remote_undo_preview(&cmd_multi, &preview.op_id, &preview.preview_token)
        .unwrap();
    assert_eq!(verified.preview_token, preview.preview_token);

    assert_eq!(
        f.app
            .verify_remote_undo_preview(&cmd_multi, "deadbeef", &preview.preview_token)
            .unwrap_err(),
        RemoteUndoRefusal::PreviewChanged
    );
    assert_eq!(
        f.app
            .verify_remote_undo_preview(&cmd_multi, &preview.op_id, "wrong-token")
            .unwrap_err(),
        RemoteUndoRefusal::PreviewChanged
    );
}

#[test]
fn verify_preview_rejects_new_commit_appended_to_same_command_after_preview() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let t1 = f.app.add("One").unwrap();
    let t2 = f.app.add("Two").unwrap();

    let cmd = TaskUid::generate();
    f.remote_edit(&cmd, &t1.uid, |t| t.state = "doing".into(), &["state"]);
    let preview = f.app.preview_remote_undo(&cmd).unwrap();

    f.remote_edit(&cmd, &t2.uid, |t| t.state = "doing".into(), &["state"]);
    assert_eq!(
        f.app
            .verify_remote_undo_preview(&cmd, &preview.op_id, &preview.preview_token)
            .unwrap_err(),
        RemoteUndoRefusal::PreviewChanged
    );
}

#[test]
fn refuses_intervening_edit_after_preview_from_second_client() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let cmd_a = TaskUid::generate();
    let task_a = f.remote_create(&cmd_a, "Shared task", "", None);
    let preview_a = f.app.preview_remote_undo(&cmd_a).unwrap();

    let cmd_b = TaskUid::generate();
    f.remote_edit(
        &cmd_b,
        &task_a.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    let err = f
        .app
        .verify_remote_undo_preview(&cmd_a, &preview_a.op_id, &preview_a.preview_token)
        .unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
        "{err:?}"
    );
    assert!(err.to_string().contains(&task_a.key.to_string()), "{err}");
    f.assert_no_path_leak(&err, &[]);
}

#[test]
fn refuses_intervening_local_edit_disk_edit_and_round_trip_commits() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let cmd_local = TaskUid::generate();
    let task_l = f.remote_create(&cmd_local, "Local conflict", "", None);
    f.app.set_state(&task_l.key, "doing").unwrap();
    let err = f.app.preview_remote_undo(&cmd_local).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);

    let cmd_disk = TaskUid::generate();
    let task_d = f.remote_create(&cmd_disk, "Disk edit", "", None);
    let path_d = f.task_path(&task_d.uid);
    let original_d = std::fs::read_to_string(&path_d).unwrap();
    std::fs::write(&path_d, format!("{original_d}\nhand note\n")).unwrap();
    let err = f.app.preview_remote_undo(&cmd_disk).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);

    let cmd_rt = TaskUid::generate();
    let task_rt = f.remote_create(&cmd_rt, "Round trip", "", None);
    let path_rt = f.task_path(&task_rt.uid);
    let bytes_after_create = std::fs::read(&path_rt).unwrap();
    let other_1 = TaskUid::generate();
    f.remote_edit(
        &other_1,
        &task_rt.uid,
        |t| t.title = "Temp".into(),
        &["title"],
    );
    let git = GitNet::new(f.repo.clone(), f.vault.clone());
    let named = vec![path_rt.display().to_string()];
    let w = git.begin("restore bytes", Ok(named.clone()), false);
    std::fs::write(&path_rt, &bytes_after_create).unwrap();
    git.finish(w, "restore bytes", Ok(named), None).unwrap();
    let err = f.app.preview_remote_undo(&cmd_rt).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);
}

#[test]
fn refuses_multi_task_command_when_any_task_changed_between_or_after_writes() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let t1 = f.app.add("Batch one").unwrap();
    let t2 = f.app.add("Batch two").unwrap();

    let cmd_between = TaskUid::generate();
    f.remote_edit(
        &cmd_between,
        &t1.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    let interloper = TaskUid::generate();
    f.remote_edit(
        &interloper,
        &t1.uid,
        |t| t.title = "Hijacked".into(),
        &["title"],
    );
    f.remote_edit(
        &cmd_between,
        &t2.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    let err = f.app.preview_remote_undo(&cmd_between).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);

    let t3 = f.app.add("Batch three").unwrap();
    let t4 = f.app.add("Batch four").unwrap();
    let cmd_after = TaskUid::generate();
    f.remote_edit(&cmd_after, &t3.uid, |t| t.state = "done".into(), &["state"]);
    f.remote_edit(&cmd_after, &t4.uid, |t| t.state = "done".into(), &["state"]);
    let preview = f.app.preview_remote_undo(&cmd_after).unwrap();
    assert_eq!(preview.tasks.len(), 2);

    let later = TaskUid::generate();
    f.remote_edit(
        &later,
        &t4.uid,
        |t| t.priority = Priority::High,
        &["priority"],
    );
    let err = f
        .app
        .verify_remote_undo_preview(&cmd_after, &preview.op_id, &preview.preview_token)
        .unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);
}

#[test]
fn refuses_file_move_copy_and_recreated_deleted_uid() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let cmd_move = TaskUid::generate();
    let task_move = f.remote_create(&cmd_move, "Move me", "", None);
    let old_path = f.task_path(&task_move.uid);
    let moved_path = f.vault.join("relocated-move-me.md");
    std::fs::rename(&old_path, &moved_path).unwrap();
    let err = f.app.preview_remote_undo(&cmd_move).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &["relocated-move-me"]);
    std::fs::rename(&moved_path, &old_path).unwrap();

    let copy_path = f.vault.join("secret-copy.md");
    std::fs::copy(&old_path, &copy_path).unwrap();
    let err = f.app.preview_remote_undo(&cmd_move).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::MovedOrCopied(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &["secret-copy"]);
    std::fs::remove_file(&copy_path).unwrap();

    let cmd_del = TaskUid::generate();
    let del_task = f.app.add("To delete").unwrap();
    let del_uid = del_task.uid.clone();
    let del_key = del_task.key.clone();
    f.remote_delete(&cmd_del, &del_uid);
    let recreated_path = f.vault.join("recreated-elsewhere.md");
    std::fs::write(
        &recreated_path,
        format!(
            "---\nuid: {}\nkey: {del_key}\nstate: todo\n---\n",
            del_uid.as_str()
        ),
    )
    .unwrap();
    let err = f.app.preview_remote_undo(&cmd_del).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::MovedOrCopied(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &["recreated-elsewhere"]);
    std::fs::remove_file(&recreated_path).unwrap();
}

#[test]
fn refuses_key_collisions_with_unadopted_notes_transfers_and_reservations() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let cmd_del = TaskUid::generate();
    let del_task = f.app.add("Deleted key").unwrap();
    let del_key = del_task.key.clone();
    f.remote_delete(&cmd_del, &del_task.uid);

    // No `uid:` line forces obs.uid == None in MarkdownBackend::scan.
    let unadopted = f.vault.join("unadopted-key-collider.md");
    std::fs::write(
        &unadopted,
        format!("---\nkey: {del_key}\nstate: todo\n---\n"),
    )
    .unwrap();
    let err = f.app.preview_remote_undo(&cmd_del).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::KeyCollision(_)), "{err:?}");
    assert!(err.to_string().contains(&del_key.to_string()), "{err}");
    f.assert_no_path_leak(&err, &["unadopted-key-collider"]);
    std::fs::remove_file(&unadopted).unwrap();

    let transferred_dir = f.vault.join("transferred");
    std::fs::create_dir_all(&transferred_dir).unwrap();
    let transfer_file = transferred_dir.join(format!("{del_key}.toml"));
    std::fs::write(
        &transfer_file,
        format!(
            "key = \"{del_key}\"\nuid = \"{}\"\nto_project = \"other\"\nto_key = \"OTH-1\"\ntransferred_at = \"2026-12-01T00:00:00Z\"\n",
            TaskUid::generate().as_str()
        ),
    )
    .unwrap();
    let err = f.app.preview_remote_undo(&cmd_del).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::KeyCollision(_)), "{err:?}");
    f.assert_no_path_leak(&err, &["transferred"]);
    std::fs::remove_file(&transfer_file).unwrap();

    let idx = SqliteIndex::open(&f.index_path).unwrap();
    idx.reserve_key("demo", del_key.number).unwrap();
    let err = f.app.preview_remote_undo(&cmd_del).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::KeyCollision(_)), "{err:?}");
    f.assert_no_path_leak(&err, &[]);
}

#[cfg(unix)]
#[test]
fn refuses_symlinked_unadopted_file_and_unadopted_file_in_symlinked_dir() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let cmd = TaskUid::generate();
    let _task = f.remote_create(&cmd, "Clean task", "", None);

    let outside_note = f._dir.path().join("outside-unadopted.md");
    std::fs::write(&outside_note, "---\nkey: DEM-99\nstate: todo\n---\n").unwrap();
    let link_file = f.vault.join("linked-unadopted.md");
    std::os::unix::fs::symlink(&outside_note, &link_file).unwrap();
    let err = f.app.preview_remote_undo(&cmd).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::BlockedFilesystem(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &["outside-unadopted", "linked-unadopted"]);
    std::fs::remove_file(&link_file).unwrap();

    let outside_dir = f._dir.path().join("outside-dir");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(
        outside_dir.join("nested-unadopted.md"),
        "---\nkey: DEM-98\nstate: todo\n---\n",
    )
    .unwrap();
    let link_dir = f.vault.join("linked-dir");
    std::os::unix::fs::symlink(&outside_dir, &link_dir).unwrap();
    let err = f.app.preview_remote_undo(&cmd).unwrap_err();
    assert_eq!(err, RemoteUndoRefusal::IncompleteScan);
    f.assert_no_path_leak(&err, &["outside-dir", "linked-dir", "nested-unadopted"]);
}

#[test]
fn refuses_undeclared_state_and_priority_after_config_change() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let t = f.app.add("Config sensitive").unwrap();
    f.app.set_state(&t.key, "doing").unwrap();
    let cmd_move = TaskUid::generate();
    f.remote_edit(
        &cmd_move,
        &t.uid,
        |task| task.state = "done".into(),
        &["state"],
    );
    let preview = f.app.preview_remote_undo(&cmd_move).unwrap();

    let without_doing = DEFAULT_CONFIG.replace(
        "states = [\"todo\", \"doing\", \"done\"]",
        "states = [\"todo\", \"done\"]",
    );
    std::fs::write(f.vault.join("project.toml"), &without_doing).unwrap();
    let err = f
        .app
        .verify_remote_undo_preview(&cmd_move, &preview.op_id, &preview.preview_token)
        .unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::UndeclaredState(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);

    std::fs::write(f.vault.join("project.toml"), DEFAULT_CONFIG).unwrap();
    let p_task = f.app.add("Priority sensitive").unwrap();
    f.app
        .update(
            &p_task.key,
            TaskChanges {
                priority: Some(Priority::from("urgent")),
                ..Default::default()
            },
        )
        .unwrap();
    let cmd_prio = TaskUid::generate();
    f.remote_edit(
        &cmd_prio,
        &p_task.uid,
        |task| task.priority = Priority::Normal,
        &["priority"],
    );
    let without_urgent = DEFAULT_CONFIG.replace(
        "values = [\"urgent\", \"high\", \"normal\", \"low\"]",
        "values = [\"high\", \"normal\", \"low\"]",
    );
    std::fs::write(f.vault.join("project.toml"), &without_urgent).unwrap();
    let err = f.app.preview_remote_undo(&cmd_prio).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::UndeclaredPriority(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);
}

#[test]
fn accepts_co_created_hierarchy_and_refuses_external_child_dependency_or_cycle() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let cmd_bundle = TaskUid::generate();
    let bundle_parent = f.remote_create(&cmd_bundle, "Bundle parent", "", None);
    let _bundle_child = f.remote_create_with(
        &cmd_bundle,
        "Bundle child",
        "",
        Some(bundle_parent.uid.clone()),
        vec![bundle_parent.uid.as_str().to_string()],
        Priority::Normal,
    );
    let bundle_preview = f.app.preview_remote_undo(&cmd_bundle).unwrap();
    assert_eq!(bundle_preview.tasks.len(), 2);

    let cmd_parent = TaskUid::generate();
    let parent = f.remote_create(&cmd_parent, "New parent", "", None);
    let child_cmd = TaskUid::generate();
    let child = f.remote_create(&child_cmd, "New child", "", Some(parent.uid.clone()));
    let err = f.app.preview_remote_undo(&cmd_parent).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Hierarchy(_)), "{err:?}");
    assert!(err.to_string().contains(&child.key.to_string()), "{err}");
    f.assert_no_path_leak(&err, &[]);

    let cmd_dep_target = TaskUid::generate();
    let dep_target = f.remote_create(&cmd_dep_target, "Prereq", "", None);
    let dep_holder = f.app.add("Dependent").unwrap();
    f.app
        .change_dependency(&dep_holder.key, dep_target.uid.as_str(), true)
        .unwrap();
    let err = f.app.preview_remote_undo(&cmd_dep_target).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Dependency(_)), "{err:?}");
    assert!(
        err.to_string().contains(&dep_holder.key.to_string()),
        "{err}"
    );
    f.assert_no_path_leak(&err, &[]);

    let cyc_a = f.app.add("Cycle A").unwrap();
    let cyc_b = f.app.add("Cycle B").unwrap();
    f.app.set_parent(&cyc_b.key, &cyc_a.uid).unwrap();
    let cmd_unparent = TaskUid::generate();
    f.remote_edit(&cmd_unparent, &cyc_b.uid, |t| t.parent = None, &["parent"]);
    f.app.set_parent(&cyc_a.key, &cyc_b.uid).unwrap();
    let err = f.app.preview_remote_undo(&cmd_unparent).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Hierarchy(_)), "{err:?}");
    assert!(err.to_string().contains("cycle"), "{err}");
    f.assert_no_path_leak(&err, &[]);
}

#[test]
fn hierarchy_check_ignores_stale_cached_snapshot_after_disk_child_write() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let cmd_parent = TaskUid::generate();
    let parent = f.remote_create(&cmd_parent, "Fresh scan parent", "", None);

    // Populate cached_dependency_snapshot via reconcile before an external disk write.
    f.app.reconcile(2_000).unwrap();
    let child_uid = TaskUid::generate();
    std::fs::write(
        f.vault.join("external-child.md"),
        format!(
            "---\nuid: {}\nkey: DEM-77\ntitle: \"External child\"\nstate: todo\nparent: {}\ncreated: 2026-12-01T00:00:00Z\nupdated: 2026-12-01T00:00:00Z\n---\n",
            child_uid.as_str(),
            parent.uid.as_str()
        ),
    )
    .unwrap();

    let err = f.app.preview_remote_undo(&cmd_parent).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Hierarchy(_)), "{err:?}");
    assert!(err.to_string().contains("DEM-77"), "{err}");
    f.assert_no_path_leak(&err, &["external-child"]);
}

#[test]
fn multi_task_reopen_undo_evaluates_post_undo_child_state_without_force_hint() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let reopened_parent = f.app.add("Closed parent").unwrap();
    f.app.set_state(&reopened_parent.key, "done").unwrap();
    let cmd_reopen = TaskUid::generate();
    f.remote_edit(
        &cmd_reopen,
        &reopened_parent.uid,
        |t| t.state = "todo".into(),
        &["state"],
    );
    let open_child = f.remote_create(
        &TaskUid::generate(),
        "Open child",
        "",
        Some(reopened_parent.uid.clone()),
    );
    let err = f.app.preview_remote_undo(&cmd_reopen).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Hierarchy(_)), "{err:?}");
    assert!(
        err.to_string().contains(&open_child.key.to_string()),
        "{err}"
    );
    assert!(!err.to_string().contains("--force"), "{err}");
    f.assert_no_path_leak(&err, &[]);

    // Reopening parent + closing child in one command would restore parent=done and child=todo.
    let parent_a = f.app.add("Parent A").unwrap();
    let child_a = f.app.add("Child A").unwrap();
    f.app.set_parent(&child_a.key, &parent_a.uid).unwrap();
    f.app
        .move_task_with_force(&parent_a.key, "done", false, true)
        .unwrap();
    let cmd_swap = TaskUid::generate();
    f.remote_edit(
        &cmd_swap,
        &parent_a.uid,
        |t| t.state = "todo".into(),
        &["state"],
    );
    f.remote_edit(
        &cmd_swap,
        &child_a.uid,
        |t| t.state = "done".into(),
        &["state"],
    );
    let err = f.app.preview_remote_undo(&cmd_swap).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Hierarchy(_)), "{err:?}");
    assert!(err.to_string().contains(&child_a.key.to_string()), "{err}");
    assert!(!err.to_string().contains("--force"), "{err}");

    // Reopening parent + creating open child in one command removes the child together with closing the parent.
    let parent_b = f.app.add("Parent B").unwrap();
    f.app.set_state(&parent_b.key, "done").unwrap();
    let cmd_reopen_and_add = TaskUid::generate();
    f.remote_edit(
        &cmd_reopen_and_add,
        &parent_b.uid,
        |t| t.state = "todo".into(),
        &["state"],
    );
    let _co_child = f.remote_create(
        &cmd_reopen_and_add,
        "Co-created child",
        "",
        Some(parent_b.uid.clone()),
    );
    let preview = f.app.preview_remote_undo(&cmd_reopen_and_add).unwrap();
    assert_eq!(preview.tasks.len(), 2);
}

#[test]
fn plain_note_converted_to_task_enforces_dependency_and_peer_subtask_checks() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let note_path = f.vault.join("plain-note.md");
    std::fs::write(&note_path, "just a plain note without frontmatter\n").unwrap();

    let git = GitNet::new(f.repo.clone(), f.vault.clone());
    let cmd_convert = TaskUid::generate();
    let converted_uid = TaskUid::generate();
    let named = vec![note_path.display().to_string()];
    let w = git.begin("convert note to task", Ok(named.clone()), false);
    std::fs::write(
        &note_path,
        format!(
            "---\nuid: {}\nkey: DEM-55\ntitle: \"Converted note\"\nstate: todo\ncreated: 2026-12-01T00:00:00Z\nupdated: 2026-12-01T00:00:00Z\n---\n\nbody\n",
            converted_uid.as_str()
        ),
    )
    .unwrap();
    git.finish(w, "convert note to task", Ok(named), Some(&cmd_convert))
        .unwrap();
    f.app.reconcile(2_000).unwrap();

    let dep_holder = f.app.add("Depends on converted").unwrap();
    f.app
        .change_dependency(&dep_holder.key, converted_uid.as_str(), true)
        .unwrap();
    let err = f.app.preview_remote_undo(&cmd_convert).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Dependency(_)), "{err:?}");
    assert!(
        err.to_string().contains(&dep_holder.key.to_string()),
        "{err}"
    );
    f.assert_no_path_leak(&err, &["plain-note"]);

    f.app
        .change_dependency(&dep_holder.key, converted_uid.as_str(), false)
        .unwrap();
    let mut hidden_snap = empty_peer_snapshot();
    hidden_snap.tasks.push(peer_task(
        TaskUid::generate(),
        "SEC",
        7,
        Vec::new(),
        Some(converted_uid.clone()),
    ));
    let f = f.with_foreign_reader(Arc::new(MockForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "secret-peer".into(),
            prefix: Some("SEC".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: false,
        }],
        snaps: BTreeMap::from([("secret-peer".into(), hidden_snap)]),
    }));
    let err = f.app.preview_remote_undo(&cmd_convert).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Hierarchy(_)), "{err:?}");
    assert!(
        err.to_string()
            .contains("another project not shared by this server"),
        "{err}"
    );
    f.assert_no_path_leak(&err, &["secret-peer", "SEC-7", "plain-note"]);
}

#[test]
fn redacts_unadopted_notes_and_unserved_or_errored_peers() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let cmd_unadopted = TaskUid::generate();
    let unadopted_target = f.remote_create(&cmd_unadopted, "Target for unadopted", "", None);
    let secret_note = f.vault.join("private-draft-note.md");
    std::fs::write(
        &secret_note,
        format!(
            "---\nstate: todo\ndepends_on: [\"{}\"]\n---\n",
            unadopted_target.uid.as_str()
        ),
    )
    .unwrap();
    let err = f.app.preview_remote_undo(&cmd_unadopted).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Dependency(_)), "{err:?}");
    assert!(err.to_string().contains("an unadopted task"), "{err}");
    f.assert_no_path_leak(&err, &["private-draft-note"]);
    std::fs::remove_file(&secret_note).unwrap();

    let cmd_peer_dep = TaskUid::generate();
    let peer_dep_target = f.remote_create(&cmd_peer_dep, "Peer dep target", "", None);
    let cmd_peer_sub = TaskUid::generate();
    let peer_sub_target = f.remote_create(&cmd_peer_sub, "Peer sub target", "", None);

    let mut hidden_snap = empty_peer_snapshot();
    hidden_snap.tasks.push(peer_task(
        TaskUid::generate(),
        "SEC",
        42,
        vec![peer_dep_target.uid.as_str().to_string()],
        Some(peer_sub_target.uid.clone()),
    ));
    let f = f.with_foreign_reader(Arc::new(MockForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "secret-internal-project".into(),
            prefix: Some("SEC".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: false,
        }],
        snaps: BTreeMap::from([("secret-internal-project".into(), hidden_snap)]),
    }));

    let err_dep = f.app.preview_remote_undo(&cmd_peer_dep).unwrap_err();
    assert!(
        matches!(err_dep, RemoteUndoRefusal::Dependency(_)),
        "{err_dep:?}"
    );
    assert!(
        err_dep.to_string().contains("another task depends on it"),
        "{err_dep}"
    );
    f.assert_no_path_leak(&err_dep, &["secret-internal-project", "SEC-42"]);

    let err_sub = f.app.preview_remote_undo(&cmd_peer_sub).unwrap_err();
    assert!(
        matches!(err_sub, RemoteUndoRefusal::Hierarchy(_)),
        "{err_sub:?}"
    );
    assert!(
        err_sub
            .to_string()
            .contains("another project not shared by this server"),
        "{err_sub}"
    );
    f.assert_no_path_leak(&err_sub, &["secret-internal-project", "SEC-42"]);

    // Served peer read error omits raw server error path; unserved peer read error omits project id.
    let f_served_err = f.with_foreign_reader(Arc::new(MockForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "served-broken".into(),
            prefix: Some("SRV".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }],
        snaps: BTreeMap::new(),
    }));
    let err_srv = f_served_err
        .app
        .preview_remote_undo(&cmd_peer_dep)
        .unwrap_err();
    assert!(
        matches!(err_srv, RemoteUndoRefusal::Dependency(_)),
        "{err_srv:?}"
    );
    assert!(err_srv.to_string().contains("served-broken"), "{err_srv}");
    f_served_err.assert_no_path_leak(&err_srv, &["/srv/secret"]);

    // Incomplete served peer omits file paths; incomplete unserved peer omits project id and paths.
    let mut incomplete_snap = empty_peer_snapshot();
    incomplete_snap.complete = false;
    incomplete_snap.incomplete_paths = vec!["secret-file.md".into()];
    let f_inc_unserved = f_served_err.with_foreign_reader(Arc::new(MockForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "hidden-incomplete".into(),
            prefix: Some("HID".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: false,
        }],
        snaps: BTreeMap::from([("hidden-incomplete".into(), incomplete_snap.clone())]),
    }));
    let err_inc_u = f_inc_unserved
        .app
        .preview_remote_undo(&cmd_peer_dep)
        .unwrap_err();
    assert!(
        matches!(err_inc_u, RemoteUndoRefusal::Dependency(_)),
        "{err_inc_u:?}"
    );
    assert!(
        err_inc_u.to_string().contains("another project"),
        "{err_inc_u}"
    );
    f_inc_unserved.assert_no_path_leak(&err_inc_u, &["hidden-incomplete", "secret-file"]);

    let f_inc_served = f_inc_unserved.with_foreign_reader(Arc::new(MockForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "served-incomplete".into(),
            prefix: Some("SRV".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }],
        snaps: BTreeMap::from([("served-incomplete".into(), incomplete_snap)]),
    }));
    let err_inc_s = f_inc_served
        .app
        .preview_remote_undo(&cmd_peer_dep)
        .unwrap_err();
    assert!(
        matches!(err_inc_s, RemoteUndoRefusal::Dependency(_)),
        "{err_inc_s:?}"
    );
    assert!(
        err_inc_s.to_string().contains("served-incomplete"),
        "{err_inc_s}"
    );
    f_inc_served.assert_no_path_leak(&err_inc_s, &["secret-file"]);
}

#[test]
fn refuses_parent_cycle_peer_errors_without_leaking_paths_or_unserved_names() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let foreign_parent = TaskUid::generate();
    let task = f.app.add("Has foreign parent").unwrap();

    let git = GitNet::new(f.repo.clone(), f.vault.clone());
    let path = f.task_path(&task.uid);
    let orig = std::fs::read_to_string(&path).unwrap();
    let with_parent = orig.replace(
        "state: todo\n",
        &format!("state: todo\nparent: {}\n", foreign_parent.as_str()),
    );
    let named = vec![path.display().to_string()];
    let w = git.begin("seed foreign parent", Ok(named.clone()), false);
    std::fs::write(&path, &with_parent).unwrap();
    git.finish(w, "seed foreign parent", Ok(named), None)
        .unwrap();
    f.app.reconcile(2_000).unwrap();

    let cmd_clear = TaskUid::generate();
    f.remote_edit(&cmd_clear, &task.uid, |t| t.parent = None, &["parent"]);

    let f_unserved = f.with_foreign_reader(Arc::new(MockForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "hidden-cycle-peer".into(),
            prefix: Some("HID".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: false,
        }],
        snaps: BTreeMap::new(),
    }));
    let err = f_unserved.app.preview_remote_undo(&cmd_clear).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Hierarchy(_)), "{err:?}");
    assert!(
        err.to_string().contains("another project on this server"),
        "{err}"
    );
    f_unserved.assert_no_path_leak(&err, &["hidden-cycle-peer", "/srv/secret"]);

    let f_served = f_unserved.with_foreign_reader(Arc::new(MockForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "served-cycle-peer".into(),
            prefix: Some("SRV".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }],
        snaps: BTreeMap::new(),
    }));
    let err = f_served.app.preview_remote_undo(&cmd_clear).unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Hierarchy(_)), "{err:?}");
    assert!(err.to_string().contains("served-cycle-peer"), "{err}");
    f_served.assert_no_path_leak(&err, &["/srv/secret"]);
}

#[test]
fn refuses_already_undone_net_noop_transfer_root_and_unknown_commands() {
    let f = Fixture::new();

    let cmd_root = TaskUid::generate();
    let _first = f.remote_create(&cmd_root, "Root task", "", None);
    assert_eq!(
        f.app.preview_remote_undo(&cmd_root).unwrap_err(),
        RemoteUndoRefusal::StartsHistory
    );

    let _local = f.app.add("Local only").unwrap();
    assert_eq!(
        f.app.preview_remote_undo(&TaskUid::generate()).unwrap_err(),
        RemoteUndoRefusal::CommandNotFound
    );

    let cmd_noop = TaskUid::generate();
    let temp_task = f.remote_create(&cmd_noop, "Create then delete", "", None);
    f.remote_delete(&cmd_noop, &temp_task.uid);
    assert_eq!(
        f.app.preview_remote_undo(&cmd_noop).unwrap_err(),
        RemoteUndoRefusal::NoNetChange
    );

    let cmd_transfer = TaskUid::generate();
    let number = f.app.reserve_key("DEM").unwrap();
    let now = jiff::Timestamp::now();
    let transferred = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("DEM", number),
        title: "Transferred in".into(),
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
    };
    f.app
        .apply_client_write(ClientWrite {
            task: transferred,
            expected: None,
            operation: Some(WriteOperation::Edit),
            command: Some(cmd_transfer.clone()),
            actor: None,
            normalize_due_spelling: true,
            set: BTreeSet::new(),
            transfer_from: Some("other/OTH-1".into()),
            priority_from_client_name: true,
            parent_aware: true,
            allow_open_sub_tasks: false,
        })
        .unwrap();
    assert!(matches!(
        f.app.preview_remote_undo(&cmd_transfer).unwrap_err(),
        RemoteUndoRefusal::TransferCannotUndo { .. }
    ));

    let cmd_normal = TaskUid::generate();
    let _task = f.remote_create(&cmd_normal, "Normal task", "", None);
    assert!(f.app.preview_remote_undo(&cmd_normal).is_ok());

    let head = f.raw_git(&["rev-parse", "HEAD"]).trim().to_string();
    let tree = f
        .raw_git(&["rev-parse", &format!("{head}^{{tree}}")])
        .trim()
        .to_string();
    let commit_body = format!(
        "tree {tree}\nparent {head}\nauthor cadet <cadet@localhost> 1798533700 +0000\ncommitter cadet <cadet@localhost> 1798533700 +0000\ncadet-undoes {}\n\nundo remote change\n",
        cmd_normal.as_str()
    );
    let mut child = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .arg("--git-dir")
        .arg(&f.repo)
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(commit_body.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let undo_commit = String::from_utf8(out.stdout).unwrap().trim().to_string();
    f.raw_git(&["update-ref", "HEAD", &undo_commit, &head]);

    assert_eq!(
        f.app.preview_remote_undo(&cmd_normal).unwrap_err(),
        RemoteUndoRefusal::AlreadyUndone
    );
}

#[test]
fn refuses_unrecorded_write_after_command_but_allows_earlier_unrecorded_mark() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let git = GitNet::new(f.repo.clone(), f.vault.clone());
    let started = git.begin("early failed add", Ok(vec![]), true);
    let _ = git.finish(
        started,
        "early failed add",
        Err(cadet_app::GitError::NoFile("simulated failure".into())),
        None,
    );

    let cmd_after = TaskUid::generate();
    let _after_task = f.remote_create(&cmd_after, "After unrecorded", "", None);
    let preview = f.app.preview_remote_undo(&cmd_after).unwrap();
    assert_eq!(preview.tasks.len(), 1);

    let started_later = git.begin("later failed add", Ok(vec![]), true);
    let _ = git.finish(
        started_later,
        "later failed add",
        Err(cadet_app::GitError::NoFile("simulated failure".into())),
        None,
    );
    assert_eq!(
        f.app.preview_remote_undo(&cmd_after).unwrap_err(),
        RemoteUndoRefusal::UnrecordedIntervening
    );
}

#[test]
fn refuses_incomplete_scan_filesystem_obstacles_and_open_transfer() {
    let f = Fixture::new();
    let _seed = f.seed_history();

    let del_task = f.app.add("Dir obstacle").unwrap();
    let del_path = f.task_path(&del_task.uid);
    let cmd_del = TaskUid::generate();
    f.remote_delete(&cmd_del, &del_task.uid);
    std::fs::create_dir(&del_path).unwrap();
    let err = f.app.preview_remote_undo(&cmd_del).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::BlockedFilesystem(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);
    std::fs::remove_dir(&del_path).unwrap();

    std::fs::write(&del_path, "newer unrelated note\n").unwrap();
    let err = f.app.preview_remote_undo(&cmd_del).unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);
    std::fs::remove_file(&del_path).unwrap();

    #[cfg(unix)]
    {
        let cmd_sym = TaskUid::generate();
        let sym_task = f.remote_create(&cmd_sym, "Symlink target", "", None);
        let sym_path = f.task_path(&sym_task.uid);
        let outside = f._dir.path().join("outside.md");
        std::fs::copy(&sym_path, &outside).unwrap();
        std::fs::remove_file(&sym_path).unwrap();
        std::os::unix::fs::symlink(&outside, &sym_path).unwrap();
        let err = f.app.preview_remote_undo(&cmd_sym).unwrap_err();
        assert!(
            matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
            "{err:?}"
        );
        f.assert_no_path_leak(&err, &["outside"]);
        std::fs::remove_file(&sym_path).unwrap();
        std::fs::copy(&outside, &sym_path).unwrap();
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let cmd_clean = TaskUid::generate();
        let _clean = f.remote_create(&cmd_clean, "Clean task", "", None);
        let unreadable = f.vault.join("unreadable-secret.md");
        std::fs::write(&unreadable, "---\nstate: todo\n---\n").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err = f.app.preview_remote_undo(&cmd_clean).unwrap_err();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&unreadable).unwrap();
        assert_eq!(err, RemoteUndoRefusal::IncompleteScan);
        f.assert_no_path_leak(&err, &["unreadable-secret"]);
    }

    let cmd_tx = TaskUid::generate();
    let tx_task = f.remote_create(&cmd_tx, "Transfer blocked", "", None);
    save_open_transfer(
        &f.transfers_dir,
        &OpenTransfer {
            version: 1,
            uid: tx_task.uid.as_str().to_string(),
            source_project: "demo".into(),
            source_key: tx_task.key.to_string(),
            source_revision: revision(&tx_task).as_str().to_string(),
            target_project: "other".into(),
            target_is_remote: false,
            reserved_key: None,
            target_key: Some("OTH-1".into()),
            target_written_revision: None,
            target_written_text_hash: None,
            target_committed: false,
            source_path: None,
            source_text_hash: None,
            source_text: None,
            dropped_frontmatter_keys: Vec::new(),
            stage: TransferStage::Started,
            state_override: None,
            priority_override: None,
            drop_fields: false,
            with_sub_tasks: false,
            dropped_fields: Vec::new(),
            state_mapped_from: None,
            priority_mapped_from: None,
            batch_uids: Vec::new(),
            target_task: None,
            created_at: jiff::Timestamp::now().to_string(),
        },
    )
    .unwrap();
    assert_eq!(
        f.app.preview_remote_undo(&cmd_tx).unwrap_err(),
        RemoteUndoRefusal::OpenTransfer
    );
}

#[test]
fn refuses_local_db_storage_and_preserves_existing_local_undo_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ldb.db");
    std::fs::write(db_path.with_extension("toml"), DEFAULT_CONFIG).unwrap();
    let ldb = LocalDbBackend::open(&db_path).unwrap();
    let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
    let app = App::new(Box::new(ldb), index, None, "demo".into());
    assert_eq!(
        app.preview_remote_undo(&TaskUid::generate()).unwrap_err(),
        RemoteUndoRefusal::UnsupportedStorage
    );

    let f = Fixture::new();
    let _seed = f.seed_history();
    let cmd = TaskUid::generate();
    let remote_task = f.remote_create(&cmd, "Remote task", "", None);

    let preview = f.app.preview_remote_undo(&cmd).unwrap();
    assert_eq!(preview.keys, vec![remote_task.key.clone()]);

    let local_preview = f.app.next_undo(false).unwrap();
    assert_eq!(local_preview.keys, vec![remote_task.key.clone()]);
    let undone = f.app.undo().unwrap();
    assert_eq!(undone.keys, vec![remote_task.key]);
    assert!(f.app.get_by_uid(&remote_task.uid).unwrap().is_none());
}

#[test]
fn remote_undo_preview_and_verify_refuse_excluded_tasks_without_path_leak_and_recover_on_unfilter()
{
    let f = Fixture::new();
    let _seed = f.seed_history();
    let cmd_mine = TaskUid::generate();
    let mine = f.remote_create(&cmd_mine, "mine", "", None);
    let cmd_theirs = TaskUid::generate();
    let theirs = f.remote_create(&cmd_theirs, "theirs", "", None);

    let cmd_both = TaskUid::generate();
    f.remote_edit(
        &cmd_both,
        &mine.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    f.remote_edit(
        &cmd_both,
        &theirs.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );

    let preview_before = f.app.preview_remote_undo(&cmd_both).unwrap();
    let snap_before = f.vault_snapshot();

    std::fs::write(
        f.vault.join("project.toml"),
        format!("{DEFAULT_CONFIG}\n[tasks]\nexclude = [\"theirs.md\"]\n"),
    )
    .unwrap();

    for cmd in [&cmd_theirs, &cmd_both] {
        let err = f.app.preview_remote_undo(cmd).unwrap_err();
        assert!(
            matches!(err, RemoteUndoRefusal::ExcludedByFilter(_)),
            "{err:?}"
        );
        f.assert_no_path_leak(&err, &["theirs.md"]);
    }

    let verify_err = f
        .app
        .verify_remote_undo_preview(
            &cmd_both,
            &preview_before.op_id,
            &preview_before.preview_token,
        )
        .unwrap_err();
    assert!(
        matches!(verify_err, RemoteUndoRefusal::ExcludedByFilter(_)),
        "{verify_err:?}"
    );
    f.assert_no_path_leak(&verify_err, &["theirs.md"]);

    std::fs::write(f.vault.join("project.toml"), DEFAULT_CONFIG).unwrap();
    assert_eq!(f.vault_snapshot(), snap_before);
    let preview_after = f.app.preview_remote_undo(&cmd_both).unwrap();
    assert_eq!(preview_after.op_id, preview_before.op_id);
    assert_eq!(preview_after.preview_token, preview_before.preview_token);
}

struct SequenceForeignReader {
    peers: Vec<ForeignProjectInfo>,
    responses: std::sync::Mutex<
        std::collections::VecDeque<Result<ForeignProjectSnapshot, cadet_app::AppError>>,
    >,
}

impl ForeignProjectReader for SequenceForeignReader {
    fn other_projects(&self) -> Result<Vec<ForeignProjectInfo>, cadet_app::AppError> {
        Ok(self.peers.clone())
    }

    fn read_project_fresh(
        &self,
        _project_id: &str,
    ) -> Result<ForeignProjectSnapshot, cadet_app::AppError> {
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected extra peer read")
    }
}

#[test]
fn preview_remote_undo_marks_transient_peer_unavailable_as_unavailable_without_touching_vault() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let cmd = TaskUid::generate();
    let created = f.remote_create(&cmd, "Transient peer check", "", None);
    let before = f.vault_snapshot();

    let f = f.with_foreign_reader(Arc::new(SequenceForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "base".into(),
            prefix: Some("BAS".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }],
        responses: std::sync::Mutex::new(std::collections::VecDeque::from([
            Err(cadet_core::BackendError::Unavailable(
                "database file /srv/secret/base.db changed during inspection, retry the command"
                    .into(),
            )
            .into()),
            Ok(empty_peer_snapshot()),
        ])),
    }));

    let err = f.app.preview_remote_undo(&cmd).unwrap_err();
    assert_eq!(
        err,
        RemoteUndoRefusal::Unavailable(
            "project dependencies could not be verified for undo".into()
        )
    );
    f.assert_no_path_leak(&err, &["/srv/secret", "base.db"]);
    assert_eq!(f.vault_snapshot(), before);

    let preview = f.app.preview_remote_undo(&cmd).unwrap();
    assert_eq!(preview.keys, vec![created.key]);
    assert_eq!(f.vault_snapshot(), before);
}

#[test]
fn preview_remote_undo_refuses_real_peer_dependency_after_transient_unavailable() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let cmd = TaskUid::generate();
    let created = f.remote_create(&cmd, "Referenced task", "", None);
    let before = f.vault_snapshot();

    let mut dep_snap = empty_peer_snapshot();
    dep_snap.tasks.push(peer_task(
        TaskUid::generate(),
        "BAS",
        1,
        vec![created.uid.as_str().to_string()],
        None,
    ));

    let f = f.with_foreign_reader(Arc::new(SequenceForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "base".into(),
            prefix: Some("BAS".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }],
        responses: std::sync::Mutex::new(std::collections::VecDeque::from([
            Err(cadet_core::BackendError::Unavailable(
                "database file /srv/secret/base.db changed during inspection, retry the command"
                    .into(),
            )
            .into()),
            Ok(dep_snap),
        ])),
    }));

    let first = f.app.preview_remote_undo(&cmd).unwrap_err();
    assert_eq!(
        first,
        RemoteUndoRefusal::Unavailable(
            "project dependencies could not be verified for undo".into()
        )
    );
    assert_eq!(f.vault_snapshot(), before);

    let second = f.app.preview_remote_undo(&cmd).unwrap_err();
    assert_eq!(
        second,
        RemoteUndoRefusal::Dependency(format!(
            "cannot delete {}: BAS-1 (in base) depends on it; remove the prerequisite first",
            created.key
        ))
    );
    assert_eq!(f.vault_snapshot(), before);
}

fn actor(id: &str, kind: WriteActorKind) -> WriteActor {
    WriteActor::new(id, kind).unwrap()
}

#[test]
fn actor_provenance_headers_auto_mint_command_and_never_attribute_legacy_or_local_writes() {
    let f = Fixture::new();
    let seed = f.seed_history();
    let local_raw = f.raw_git(&["cat-file", "commit", "HEAD"]);
    assert!(!local_raw.contains("cadet-actor "));
    assert!(!local_raw.contains("cadet-actor-kind "));

    let legacy_cmd = TaskUid::generate();
    let _legacy = f.remote_create(&legacy_cmd, "Legacy task", "", None);
    let legacy_raw = f.raw_git(&["cat-file", "commit", "HEAD"]);
    assert!(!legacy_raw.contains("cadet-actor "));
    assert!(!legacy_raw.contains("cadet-actor-kind "));

    assert_eq!(
        f.app.preview_remote_undo_for_actor("alice").unwrap_err(),
        RemoteUndoRefusal::CommandNotFound
    );

    let alice_task = f.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        None,
        "Alice auto command",
        "",
        None,
    );
    let alice_raw = f.raw_git(&["cat-file", "commit", "HEAD"]);
    assert!(alice_raw.contains("cadet-actor alice\n"), "{alice_raw}");
    assert!(
        alice_raw.contains("cadet-actor-kind individual\n"),
        "{alice_raw}"
    );
    assert!(alice_raw.contains("cadet-command "), "{alice_raw}");

    let preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(preview.keys, vec![alice_task.key.clone()]);
    assert_eq!(preview.tasks.len(), 1);
    assert_eq!(preview.tasks[0].effect, UndoEffect::Removed);

    let bot_cmd = TaskUid::generate();
    f.remote_edit_as(
        actor("sync-bot", WriteActorKind::Automated),
        Some(&bot_cmd),
        &seed.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    let bot_raw = f.raw_git(&["cat-file", "commit", "HEAD"]);
    assert!(bot_raw.contains("cadet-actor sync-bot\n"), "{bot_raw}");
    assert!(
        bot_raw.contains("cadet-actor-kind automated\n"),
        "{bot_raw}"
    );
    assert_eq!(
        f.app.preview_remote_undo_for_actor("sync-bot").unwrap_err(),
        RemoteUndoRefusal::AutomatedNotEligible
    );
}

#[test]
fn multi_actor_forward_compensating_undo_preserves_other_actor_and_raw_markdown() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let task_a = f.app.add("Task A").unwrap();
    let task_b = f.app.add("Task B").unwrap();

    let path_a = f.task_path(&task_a.uid);
    let original_a = std::fs::read_to_string(&path_a).unwrap();
    let with_comment_a = format!("{original_a}\n<!-- keep raw comment -->\n");
    std::fs::write(&path_a, &with_comment_a).unwrap();
    f.app.reconcile(2_000).unwrap();
    let before_alice_bytes = std::fs::read(&path_a).unwrap();

    let alice_cmd = TaskUid::generate();
    f.remote_delete_as(
        actor("alice", WriteActorKind::Individual),
        Some(&alice_cmd),
        &task_a.uid,
    );
    assert!(f.app.get_by_uid(&task_a.uid).unwrap().is_none());

    let bob_cmd = TaskUid::generate();
    f.remote_edit_as(
        actor("bob", WriteActorKind::Individual),
        Some(&bob_cmd),
        &task_b.uid,
        |t| {
            t.state = "doing".into();
            t.title = "Task B by Bob".into();
        },
        &["state", "title"],
    );

    let head_before_undo = f.raw_git(&["rev-parse", "HEAD"]).trim().to_string();
    let alice_preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(alice_preview.command_id, alice_cmd);
    assert_eq!(alice_preview.keys, vec![task_a.key.clone()]);
    assert_eq!(alice_preview.tasks[0].effect, UndoEffect::Restored);

    let alice_outcome = f
        .app
        .execute_remote_undo_for_actor(
            "alice",
            &alice_preview.command_id,
            &alice_preview.op_id,
            &alice_preview.preview_token,
            3_000,
        )
        .unwrap();
    let head_after_alice = f.raw_git(&["rev-parse", "HEAD"]).trim().to_string();
    assert_eq!(alice_outcome.undo_commit_id, head_after_alice);
    assert_ne!(head_after_alice, head_before_undo);
    let undo_raw = f.raw_git(&["cat-file", "commit", &head_after_alice]);
    assert!(
        undo_raw.contains(&format!("parent {head_before_undo}\n")),
        "{undo_raw}"
    );
    assert!(
        undo_raw.contains(&format!("cadet-undoes {}\n", alice_cmd.as_str())),
        "{undo_raw}"
    );
    assert!(undo_raw.contains("cadet-undo-actor alice\n"), "{undo_raw}");
    assert!(
        undo_raw.contains(&format!("cadet-undo-op {}\n", alice_preview.op_id)),
        "{undo_raw}"
    );
    assert!(
        undo_raw.contains(&format!(
            "cadet-undo-preview {}\n",
            alice_preview.preview_token
        )),
        "{undo_raw}"
    );
    assert!(!undo_raw.contains("cadet-actor "), "{undo_raw}");
    assert!(!undo_raw.contains("cadet-actor-kind "), "{undo_raw}");
    assert!(!undo_raw.contains("cadet-command "), "{undo_raw}");

    assert_eq!(std::fs::read(&path_a).unwrap(), before_alice_bytes);
    let restored_a = f.app.get_by_uid(&task_a.uid).unwrap().unwrap();
    assert_eq!(restored_a.key, task_a.key);
    assert!(
        f.app
            .list(true)
            .unwrap()
            .iter()
            .any(|row| row.uid == task_a.uid.as_str())
    );
    let live_b = f.app.get_by_uid(&task_b.uid).unwrap().unwrap();
    assert_eq!(live_b.state, "doing");
    assert_eq!(live_b.title, "Task B by Bob");

    let bob_preview = f.app.preview_remote_undo_for_actor("bob").unwrap();
    assert_eq!(bob_preview.command_id, bob_cmd);
    let bob_outcome = f
        .app
        .execute_remote_undo_for_actor(
            "bob",
            &bob_preview.command_id,
            &bob_preview.op_id,
            &bob_preview.preview_token,
            4_000,
        )
        .unwrap();
    assert_ne!(bob_outcome.undo_commit_id, head_after_alice);
    let restored_b = f.app.get_by_uid(&task_b.uid).unwrap().unwrap();
    assert_eq!(restored_b.state, "todo");
    assert_eq!(restored_b.title, "Task B");
    assert_eq!(std::fs::read(&path_a).unwrap(), before_alice_bytes);
}

#[test]
fn second_undo_refuses_already_undone_without_fallback_or_redo_and_new_write_can_undo() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let task_old = f.app.add("Older task").unwrap();
    let task_new = f.app.add("Newer task").unwrap();

    let cmd1 = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd1),
        &task_old.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    let cmd2 = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd2),
        &task_new.uid,
        |t| t.state = "done".into(),
        &["state"],
    );

    let preview2 = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(preview2.command_id, cmd2);
    f.app
        .execute_remote_undo_for_actor(
            "alice",
            &preview2.command_id,
            &preview2.op_id,
            &preview2.preview_token,
            2_000,
        )
        .unwrap();
    assert_eq!(
        f.app.get_by_uid(&task_new.uid).unwrap().unwrap().state,
        "todo"
    );

    assert_eq!(
        f.app.preview_remote_undo_for_actor("alice").unwrap_err(),
        RemoteUndoRefusal::AlreadyUndone
    );
    assert_eq!(
        f.app
            .execute_remote_undo_for_actor(
                "alice",
                &preview2.command_id,
                &preview2.op_id,
                &preview2.preview_token,
                2_100,
            )
            .unwrap_err(),
        RemoteUndoRefusal::AlreadyUndone
    );
    assert_eq!(
        f.app.get_by_uid(&task_old.uid).unwrap().unwrap().state,
        "doing"
    );

    let cmd3 = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd3),
        &task_new.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    let preview3 = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(preview3.command_id, cmd3);
    f.app
        .execute_remote_undo_for_actor(
            "alice",
            &preview3.command_id,
            &preview3.op_id,
            &preview3.preview_token,
            3_000,
        )
        .unwrap();
    assert_eq!(
        f.app.get_by_uid(&task_new.uid).unwrap().unwrap().state,
        "todo"
    );
}

#[test]
fn cross_actor_command_collision_and_malformed_headers_fail_closed() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let task_a = f.app.add("Task A").unwrap();
    let task_b = f.app.add("Task B").unwrap();

    let shared_cmd = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&shared_cmd),
        &task_a.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    f.remote_edit_as(
        actor("bob", WriteActorKind::Individual),
        Some(&shared_cmd),
        &task_b.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    assert!(matches!(
        f.app.preview_remote_undo_for_actor("alice").unwrap_err(),
        RemoteUndoRefusal::AmbiguousAuthorship(_)
    ));
    assert!(matches!(
        f.app.preview_remote_undo_for_actor("bob").unwrap_err(),
        RemoteUndoRefusal::AmbiguousAuthorship(_)
    ));

    let f2 = Fixture::new();
    let _seed2 = f2.seed_history();
    let task_c = f2.app.add("Task C").unwrap();
    let task_d = f2.app.add("Task D").unwrap();
    let mixed_cmd = TaskUid::generate();
    f2.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&mixed_cmd),
        &task_c.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    f2.remote_edit(
        &mixed_cmd,
        &task_d.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    assert!(matches!(
        f2.app.preview_remote_undo_for_actor("alice").unwrap_err(),
        RemoteUndoRefusal::AmbiguousAuthorship(_)
    ));

    let f3 = Fixture::new();
    let _seed3 = f3.seed_history();
    let cmd_clean = TaskUid::generate();
    let _t = f3.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_clean),
        "Before corrupt header",
        "",
        None,
    );
    let head = f3.raw_git(&["rev-parse", "HEAD"]).trim().to_string();
    let tree = f3
        .raw_git(&["rev-parse", &format!("{head}^{{tree}}")])
        .trim()
        .to_string();
    let bad_commit = format!(
        "tree {tree}\nparent {head}\nauthor cadet <cadet@localhost> 1798533700 +0000\ncommitter cadet <cadet@localhost> 1798533700 +0000\ncadet-actor bob\ncadet-actor alice\ncadet-actor-kind individual\ncadet-command {}\n\nbad duplicate header\n",
        TaskUid::generate().as_str()
    );
    let mut child = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .arg("--git-dir")
        .arg(&f3.repo)
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(bad_commit.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let bad_id = String::from_utf8(out.stdout).unwrap().trim().to_string();
    f3.raw_git(&["update-ref", "HEAD", &bad_id, &head]);
    assert!(matches!(
        f3.app.preview_remote_undo_for_actor("alice").unwrap_err(),
        RemoteUndoRefusal::AmbiguousAuthorship(_)
    ));
}

#[test]
fn attributed_unrecorded_marks_block_partial_multi_task_and_post_undo_failures() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let git = GitNet::new(f.repo.clone(), f.vault.clone());

    let partial_cmd = TaskUid::generate();
    let started_part1 = git.begin_with_origin(
        "part 1 failed",
        Ok(vec![]),
        true,
        Some("alice"),
        Some(&partial_cmd),
    );
    let _ = git.finish_with_actor(
        started_part1,
        "part 1 failed",
        Err(GitError::NoFile("simulated partial failure".into())),
        Some(&partial_cmd),
        Some(&actor("alice", WriteActorKind::Individual)),
    );
    let _part2 = f.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        Some(&partial_cmd),
        "Part 2 succeeded",
        "",
        None,
    );
    assert_eq!(
        f.app.preview_remote_undo_for_actor("alice").unwrap_err(),
        RemoteUndoRefusal::UnrecordedIntervening
    );

    let f2 = Fixture::new();
    let _seed2 = f2.seed_history();
    let git2 = GitNet::new(f2.repo.clone(), f2.vault.clone());
    let cmd_ok = TaskUid::generate();
    let _created = f2.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_ok),
        "Undone cleanly",
        "",
        None,
    );
    let preview = f2.app.preview_remote_undo_for_actor("alice").unwrap();
    f2.app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            2_000,
        )
        .unwrap();
    assert_eq!(
        f2.app.preview_remote_undo_for_actor("alice").unwrap_err(),
        RemoteUndoRefusal::AlreadyUndone
    );

    let next_cmd = TaskUid::generate();
    let started_next = git2.begin_with_origin(
        "alice next unrecorded",
        Ok(vec![]),
        true,
        Some("alice"),
        Some(&next_cmd),
    );
    let _ = git2.finish_with_actor(
        started_next,
        "alice next unrecorded",
        Err(GitError::NoFile("simulated failure".into())),
        Some(&next_cmd),
        Some(&actor("alice", WriteActorKind::Individual)),
    );
    assert_eq!(
        f2.app.preview_remote_undo_for_actor("alice").unwrap_err(),
        RemoteUndoRefusal::UnrecordedIntervening
    );
}

#[test]
fn transfer_by_actor_refuses_without_falling_back_to_earlier_edit() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let task_a = f.app.add("Earlier edit").unwrap();

    let cmd_edit = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_edit),
        &task_a.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );

    let cmd_transfer = TaskUid::generate();
    let number = f.app.reserve_key("DEM").unwrap();
    let now = jiff::Timestamp::now();
    let transferred = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("DEM", number),
        title: "Transferred by Alice".into(),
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
    };
    f.app
        .apply_client_write(ClientWrite {
            task: transferred,
            expected: None,
            operation: Some(WriteOperation::Edit),
            command: Some(cmd_transfer),
            actor: Some(actor("alice", WriteActorKind::Individual)),
            normalize_due_spelling: true,
            set: BTreeSet::new(),
            transfer_from: Some("other/OTH-1".into()),
            priority_from_client_name: true,
            parent_aware: true,
            allow_open_sub_tasks: false,
        })
        .unwrap();

    assert!(matches!(
        f.app.preview_remote_undo_for_actor("alice").unwrap_err(),
        RemoteUndoRefusal::TransferCannotUndo { .. }
    ));
}

#[test]
fn post_preview_concurrent_edits_device2_write_and_unrelated_edits() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let task_a = f.app.add("Task A").unwrap();
    let task_b = f.app.add("Task B").unwrap();
    let task_c = f.app.add("Task C").unwrap();

    let cmd_a = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_a),
        &task_a.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    let preview_a = f.app.preview_remote_undo_for_actor("alice").unwrap();

    let bob_unrelated = TaskUid::generate();
    f.remote_edit_as(
        actor("bob", WriteActorKind::Individual),
        Some(&bob_unrelated),
        &task_b.uid,
        |t| t.state = "done".into(),
        &["state"],
    );
    assert_eq!(
        f.app
            .execute_remote_undo_for_actor(
                "bob",
                &preview_a.command_id,
                &preview_a.op_id,
                &preview_a.preview_token,
                2_000,
            )
            .unwrap_err(),
        RemoteUndoRefusal::PreviewChanged
    );
    let outcome = f
        .app
        .execute_remote_undo_for_actor(
            "alice",
            &preview_a.command_id,
            &preview_a.op_id,
            &preview_a.preview_token,
            2_100,
        )
        .unwrap();
    assert_eq!(outcome.command_id, cmd_a);
    assert_eq!(
        f.app.get_by_uid(&task_a.uid).unwrap().unwrap().state,
        "todo"
    );
    assert_eq!(
        f.app.get_by_uid(&task_b.uid).unwrap().unwrap().state,
        "done"
    );

    let cmd_device1 = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_device1),
        &task_a.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    let preview_device1 = f.app.preview_remote_undo_for_actor("alice").unwrap();

    let cmd_device2 = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_device2),
        &task_c.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    assert_eq!(
        f.app
            .execute_remote_undo_for_actor(
                "alice",
                &preview_device1.command_id,
                &preview_device1.op_id,
                &preview_device1.preview_token,
                3_000,
            )
            .unwrap_err(),
        RemoteUndoRefusal::PreviewChanged
    );

    let preview_device2 = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(preview_device2.command_id, cmd_device2);

    let bob_aba1 = TaskUid::generate();
    f.remote_edit_as(
        actor("bob", WriteActorKind::Individual),
        Some(&bob_aba1),
        &task_c.uid,
        |t| t.state = "done".into(),
        &["state"],
    );
    let bob_aba2 = TaskUid::generate();
    f.remote_edit_as(
        actor("bob", WriteActorKind::Individual),
        Some(&bob_aba2),
        &task_c.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    let err = f
        .app
        .execute_remote_undo_for_actor(
            "alice",
            &preview_device2.command_id,
            &preview_device2.op_id,
            &preview_device2.preview_token,
            4_000,
        )
        .unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);
}

#[test]
fn remote_undo_updates_parent_links_and_read_only_status_confirms_lost_reply() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let parent = f.app.add("Parent").unwrap();

    let cmd_child = TaskUid::generate();
    let child = f.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_child),
        "Child task",
        "",
        Some(parent.uid.clone()),
    );
    let preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(
        f.app
            .remote_undo_status_for_actor(
                "alice",
                &preview.command_id,
                &preview.op_id,
                &preview.preview_token,
            )
            .unwrap(),
        RemoteUndoStatus::NotApplied
    );

    let outcome = f
        .app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            2_000,
        )
        .unwrap();
    assert!(f.app.get_by_uid(&child.uid).unwrap().is_none());
    f.app.set_state(&parent.key, "done").unwrap();

    assert_eq!(
        f.app
            .remote_undo_status_for_actor(
                "alice",
                &preview.command_id,
                &preview.op_id,
                &preview.preview_token,
            )
            .unwrap(),
        RemoteUndoStatus::Applied {
            undo_commit_id: outcome.undo_commit_id.clone(),
        }
    );
    assert_eq!(
        f.app
            .remote_undo_status_for_actor(
                "bob",
                &preview.command_id,
                &preview.op_id,
                &preview.preview_token,
            )
            .unwrap(),
        RemoteUndoStatus::NotApplied
    );
    assert_eq!(
        f.app
            .remote_undo_status_for_actor(
                "alice",
                &preview.command_id,
                &preview.op_id,
                "wrong-preview-token",
            )
            .unwrap(),
        RemoteUndoStatus::NotApplied
    );

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ldb.db");
    std::fs::write(db_path.with_extension("toml"), DEFAULT_CONFIG).unwrap();
    let ldb = LocalDbBackend::open(&db_path).unwrap();
    let index = SqliteIndex::open(&dir.path().join("index.db")).unwrap();
    let ldb_app = App::new(Box::new(ldb), index, None, "demo".into());
    assert_eq!(
        ldb_app.preview_remote_undo_for_actor("alice").unwrap_err(),
        RemoteUndoRefusal::UnsupportedStorage
    );
    assert_eq!(
        ldb_app
            .execute_remote_undo_for_actor("alice", &cmd_child, "op", "tok", 0)
            .unwrap_err(),
        RemoteUndoRefusal::UnsupportedStorage
    );
    assert_eq!(
        ldb_app
            .remote_undo_status_for_actor("alice", &cmd_child, "op", "tok")
            .unwrap_err(),
        RemoteUndoRefusal::UnsupportedStorage
    );
}

#[test]
fn local_undo_refuses_remote_compensating_commit_even_with_force_and_allows_later_local_undo() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let task = f.app.add("Task").unwrap();

    let cmd = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd),
        &task.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    let preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    f.app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            2_000,
        )
        .unwrap();

    assert!(!f.app.can_undo());
    for force in [false, true] {
        let next_err = f.app.next_undo(force).unwrap_err();
        assert!(matches!(
            next_err,
            AppError::Git(GitError::RemoteUndoCannotUndo)
        ));
        assert!(!next_err.yields_to_force());
        let undo_err = f.app.undo_change(None, force).unwrap_err();
        assert!(matches!(
            undo_err,
            AppError::Git(GitError::RemoteUndoCannotUndo)
        ));
        assert!(!undo_err.yields_to_force());
    }

    let local_task = f.app.add("Local after remote undo").unwrap();
    assert!(f.app.can_undo());
    let undone_local = f.app.undo().unwrap();
    assert_eq!(undone_local.keys, vec![local_task.key]);
    assert!(!f.app.can_undo());
    assert!(matches!(
        f.app.undo_change(None, true).unwrap_err(),
        AppError::Git(GitError::RemoteUndoCannotUndo)
    ));
}

#[test]
fn multi_task_remote_undo_restores_all_or_refuses_when_one_member_changed() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let t1 = f.app.add("Batch 1").unwrap();
    let t2 = f.app.add("Batch 2").unwrap();
    let t3 = f.app.add("Unrelated").unwrap();

    let batch_cmd = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&batch_cmd),
        &t1.uid,
        |t| t.state = "done".into(),
        &["state"],
    );
    f.remote_edit_as(
        actor("bob", WriteActorKind::Individual),
        Some(&TaskUid::generate()),
        &t3.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&batch_cmd),
        &t2.uid,
        |t| t.state = "done".into(),
        &["state"],
    );

    let preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(preview.command_id, batch_cmd);
    assert_eq!(preview.keys, vec![t1.key.clone(), t2.key.clone()]);
    f.app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            2_000,
        )
        .unwrap();
    assert_eq!(f.app.get_by_uid(&t1.uid).unwrap().unwrap().state, "todo");
    assert_eq!(f.app.get_by_uid(&t2.uid).unwrap().unwrap().state, "todo");
    assert_eq!(f.app.get_by_uid(&t3.uid).unwrap().unwrap().state, "doing");

    let batch2 = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&batch2),
        &t1.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&batch2),
        &t2.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    f.remote_edit_as(
        actor("bob", WriteActorKind::Individual),
        Some(&TaskUid::generate()),
        &t2.uid,
        |t| t.title = "Edited by Bob".into(),
        &["title"],
    );
    let err = f.app.preview_remote_undo_for_actor("alice").unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::InterveningEdit(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &[]);
    assert_eq!(f.app.get_by_uid(&t1.uid).unwrap().unwrap().state, "doing");
    assert_eq!(
        f.app.get_by_uid(&t2.uid).unwrap().unwrap().title,
        "Edited by Bob"
    );
}

#[test]
fn restoring_deleted_sub_task_updates_parent_links_and_status_reports_unrecorded_crash() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let parent = f.app.add("Parent").unwrap();
    let child = f.remote_create_as(
        actor("bob", WriteActorKind::Individual),
        Some(&TaskUid::generate()),
        "Child",
        "",
        Some(parent.uid.clone()),
    );

    let cmd_del = TaskUid::generate();
    f.remote_delete_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_del),
        &child.uid,
    );
    let preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    f.app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            2_000,
        )
        .unwrap();

    let restored = f.app.get_by_uid(&child.uid).unwrap().unwrap();
    assert_eq!(restored.parent, Some(parent.uid.clone()));
    let close_err = f.app.set_state(&parent.key, "done").unwrap_err();
    assert!(
        close_err.to_string().contains(&child.key.to_string()),
        "{close_err}"
    );

    let crashed_cmd = TaskUid::generate();
    let git = GitNet::new(f.repo.clone(), f.vault.clone());
    let started = git.begin_with_origin(
        "remote undo crash",
        Ok(vec![]),
        true,
        Some("alice"),
        Some(&crashed_cmd),
    );
    let _ = git.finish_with_actor(
        started,
        "remote undo crash",
        Err(GitError::NoFile("simulated crash".into())),
        Some(&crashed_cmd),
        Some(&actor("alice", WriteActorKind::Individual)),
    );
    assert_eq!(
        f.app
            .remote_undo_status_for_actor("alice", &crashed_cmd, "op-x", "tok-x")
            .unwrap_err(),
        RemoteUndoRefusal::UnrecordedIntervening
    );
}

#[test]
fn pre_history_unrecorded_mark_does_not_brick_later_actor_remote_undo() {
    let f = Fixture::new();
    let git = GitNet::new(f.repo.clone(), f.vault.clone());
    let early_local = git.begin("early local before commit 0", Ok(vec![]), true);
    let _ = git.finish(
        early_local,
        "early local before commit 0",
        Err(GitError::NoFile("simulated failure".into())),
        None,
    );
    let early_alice_cmd = TaskUid::generate();
    let early_alice = git.begin_with_origin(
        "early alice before commit 0",
        Ok(vec![]),
        true,
        Some("alice"),
        Some(&early_alice_cmd),
    );
    let _ = git.finish_with_actor(
        early_alice,
        "early alice before commit 0",
        Err(GitError::NoFile("simulated failure".into())),
        Some(&early_alice_cmd),
        Some(&actor("alice", WriteActorKind::Individual)),
    );

    let _seed = f.seed_history();
    let alice_cmd = TaskUid::generate();
    let task = f.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        Some(&alice_cmd),
        "After pre-history marks",
        "",
        None,
    );
    let preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(preview.command_id, alice_cmd);
    f.app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            2_000,
        )
        .unwrap();
    assert!(f.app.get_by_uid(&task.uid).unwrap().is_none());
}

#[test]
fn same_path_uid_replacement_updates_both_parent_links_cleanly() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let parent1 = f.app.add("Parent One").unwrap();
    let parent2 = f.app.add("Parent Two").unwrap();

    let old_child = f.remote_create_as(
        actor("bob", WriteActorKind::Individual),
        Some(&TaskUid::generate()),
        "Shared Slug",
        "",
        Some(parent1.uid.clone()),
    );
    let shared_path = f.task_path(&old_child.uid);

    let replace_cmd = TaskUid::generate();
    f.remote_delete_as(
        actor("alice", WriteActorKind::Individual),
        Some(&replace_cmd),
        &old_child.uid,
    );
    let new_child = f.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        Some(&replace_cmd),
        "Shared Slug",
        "",
        Some(parent2.uid.clone()),
    );
    assert_eq!(f.task_path(&new_child.uid), shared_path);

    let preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(preview.command_id, replace_cmd);
    f.app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            3_000,
        )
        .unwrap();

    assert!(f.app.get_by_uid(&new_child.uid).unwrap().is_none());
    let restored_old = f.app.get_by_uid(&old_child.uid).unwrap().unwrap();
    assert_eq!(restored_old.parent, Some(parent1.uid.clone()));

    f.app.set_state(&parent2.key, "done").unwrap();
    let close_p1 = f.app.set_state(&parent1.key, "done").unwrap_err();
    assert!(
        close_p1.to_string().contains(&old_child.key.to_string()),
        "{close_p1}"
    );
}

#[test]
fn status_and_preview_fail_closed_on_malformed_snapshot_or_duplicate_undo_headers() {
    let cases = [
        (
            "snapshot-with-actor",
            "cadet-snapshot 1\ncadet-actor alice\n",
        ),
        (
            "duplicate-undoes",
            "cadet-undoes 01ARZ3NDEKTSV4RRFFQ69G5FAV\ncadet-undoes 01ARZ3NDEKTSV4RRFFQ69G5FAW\n",
        ),
        (
            "mixed-undoes-and-actor",
            "cadet-undoes 01ARZ3NDEKTSV4RRFFQ69G5FAV\ncadet-actor alice\n",
        ),
        ("orphan-undo-actor", "cadet-undo-actor alice\n"),
    ];
    for (name, extra_headers) in cases {
        let f = Fixture::new();
        let _seed = f.seed_history();
        let cmd = TaskUid::generate();
        let _task = f.remote_create_as(
            actor("alice", WriteActorKind::Individual),
            Some(&cmd),
            "Status check",
            "",
            None,
        );
        let preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
        f.append_raw_commit(extra_headers, name);

        assert!(
            matches!(
                f.app.preview_remote_undo_for_actor("alice").unwrap_err(),
                RemoteUndoRefusal::AmbiguousAuthorship(_)
            ),
            "{name}: preview should fail closed"
        );
        assert!(
            matches!(
                f.app
                    .remote_undo_status_for_actor(
                        "alice",
                        &preview.command_id,
                        &preview.op_id,
                        &preview.preview_token,
                    )
                    .unwrap_err(),
                RemoteUndoRefusal::AmbiguousAuthorship(_)
            ),
            "{name}: status should fail closed"
        );
    }
}

#[cfg(unix)]
#[test]
fn preview_rejects_restoring_symlink_and_unwritable_pending_refuses_without_mutating_disk() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let _seed = f.seed_history();
    let task = f.app.add("Regular task").unwrap();
    let path = f.task_path(&task.uid);
    let original_text = std::fs::read_to_string(&path).unwrap();
    let outside = f._dir.path().join("outside-target.md");
    std::fs::write(&outside, &original_text).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&outside, &path).unwrap();

    let git = GitNet::new(f.repo.clone(), f.vault.clone());
    let cmd = TaskUid::generate();
    let started = git.begin_with_origin(
        "replace link",
        Ok(vec![path.display().to_string()]),
        false,
        Some("alice"),
        Some(&cmd),
    );
    std::fs::remove_file(&path).unwrap();
    let updated_text = original_text.replace("state: todo\n", "state: doing\n");
    std::fs::write(&path, &updated_text).unwrap();
    git.finish_with_actor(
        started,
        "replace link",
        Ok(vec![path.display().to_string()]),
        Some(&cmd),
        Some(&actor("alice", WriteActorKind::Individual)),
    )
    .unwrap();
    f.app.reconcile(2_000).unwrap();

    let err = f.app.preview_remote_undo_for_actor("alice").unwrap_err();
    assert!(
        matches!(err, RemoteUndoRefusal::BlockedFilesystem(_)),
        "{err:?}"
    );
    f.assert_no_path_leak(&err, &["outside-target"]);

    let dir2 = tempfile::tempdir().unwrap();
    let vault2 = dir2.path().join("vault");
    let repos_dir = dir2.path().join("repos");
    let repo2 = repos_dir.join("demo.git");
    std::fs::create_dir_all(&vault2).unwrap();
    std::fs::create_dir_all(&repos_dir).unwrap();
    std::fs::write(vault2.join("project.toml"), DEFAULT_CONFIG).unwrap();
    let index2 = SqliteIndex::open(&dir2.path().join("index.db")).unwrap();
    let app2 = App::new(
        Box::new(MarkdownBackend::new(vault2.clone())),
        index2,
        Some(GitNet::new(repo2.clone(), vault2.clone())),
        "demo".into(),
    );
    app2.reconcile(1_000).unwrap();
    let _seed2 = app2.add("Baseline").unwrap();
    let t2 = app2.add("Readonly pending").unwrap();
    let t2_path = PathBuf::from(app2.load_detail_by_uid(&t2.uid).unwrap().2.unwrap());
    let cmd2 = TaskUid::generate();
    let mut edited = t2.clone();
    edited.state = "doing".into();
    edited.updated = jiff::Timestamp::now();
    app2.apply_client_write(ClientWrite {
        task: edited,
        expected: Some(revision(&t2)),
        operation: Some(WriteOperation::Edit),
        command: Some(cmd2),
        actor: Some(actor("alice", WriteActorKind::Individual)),
        normalize_due_spelling: false,
        set: BTreeSet::from(["state".to_string()]),
        transfer_from: None,
        priority_from_client_name: true,
        parent_aware: true,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let before_bytes = std::fs::read(&t2_path).unwrap();
    let preview = app2.preview_remote_undo_for_actor("alice").unwrap();

    std::fs::set_permissions(&repo2, std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::set_permissions(&repos_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let exec_err = app2
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            3_000,
        )
        .unwrap_err();
    std::fs::set_permissions(&repos_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&repo2, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        matches!(exec_err, RemoteUndoRefusal::Unavailable(_)),
        "{exec_err:?}"
    );
    let msg = exec_err.to_string();
    assert!(!msg.contains(".md") && !msg.contains(".git"), "{msg}");
    assert_eq!(std::fs::read(&t2_path).unwrap(), before_bytes);
    let warnings = app2.drain_warnings();
    assert!(
        warnings.iter().any(|w| w.contains("remote undo failed:")),
        "{warnings:?}"
    );
}

#[test]
fn actor_remote_undo_preview_and_apply_refuse_excluded_and_unincluded_paths_without_mutating_disk()
{
    let f = Fixture::new();
    let _seed = f.seed_history();
    let visible = f.app.add("visible").unwrap();
    let hidden = f.app.add("hidden").unwrap();
    let hidden_path = f.task_path(&hidden.uid);

    let cmd = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd),
        &visible.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd),
        &hidden.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );

    let preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(preview.command_id, cmd);
    let hidden_bytes = std::fs::read(&hidden_path).unwrap();
    let hidden_mtime = std::fs::metadata(&hidden_path).unwrap().modified().unwrap();
    let snap_before = f.vault_snapshot();

    for filter_toml in [
        "[tasks]\nexclude = [\"hidden.md\"]\n",
        "[tasks]\ninclude = [\"visible.md\"]\n",
    ] {
        std::fs::write(
            f.vault.join("project.toml"),
            format!("{DEFAULT_CONFIG}\n{filter_toml}"),
        )
        .unwrap();

        let preview_err = f.app.preview_remote_undo_for_actor("alice").unwrap_err();
        assert!(
            matches!(preview_err, RemoteUndoRefusal::ExcludedByFilter(_)),
            "{filter_toml}: {preview_err:?}"
        );
        f.assert_no_path_leak(&preview_err, &["hidden.md"]);

        let apply_err = f
            .app
            .execute_remote_undo_for_actor(
                "alice",
                &preview.command_id,
                &preview.op_id,
                &preview.preview_token,
                2_000,
            )
            .unwrap_err();
        assert!(
            matches!(apply_err, RemoteUndoRefusal::ExcludedByFilter(_)),
            "{filter_toml}: {apply_err:?}"
        );
        f.assert_no_path_leak(&apply_err, &["hidden.md"]);
        assert_eq!(std::fs::read(&hidden_path).unwrap(), hidden_bytes);
        assert_eq!(
            std::fs::metadata(&hidden_path).unwrap().modified().unwrap(),
            hidden_mtime
        );
    }

    std::fs::write(f.vault.join("project.toml"), DEFAULT_CONFIG).unwrap();
    assert_eq!(f.vault_snapshot(), snap_before);

    let outcome = f
        .app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            3_000,
        )
        .unwrap();
    assert_eq!(outcome.command_id, cmd);
    assert_eq!(
        f.app.get_by_uid(&visible.uid).unwrap().unwrap().state,
        "todo"
    );
    assert_eq!(
        f.app.get_by_uid(&hidden.uid).unwrap().unwrap().state,
        "todo"
    );

    let parent = f.app.add("parent").unwrap();
    let child_cmd = TaskUid::generate();
    let child = f.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        Some(&child_cmd),
        "secret-child",
        "",
        Some(parent.uid.clone()),
    );
    let child_path = f.task_path(&child.uid);
    let child_bytes = std::fs::read(&child_path).unwrap();
    let child_mtime = std::fs::metadata(&child_path).unwrap().modified().unwrap();
    let child_preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    std::fs::write(
        f.vault.join("project.toml"),
        format!("{DEFAULT_CONFIG}\n[tasks]\nexclude = [\"secret-child.md\"]\n"),
    )
    .unwrap();
    let child_err = f
        .app
        .execute_remote_undo_for_actor(
            "alice",
            &child_preview.command_id,
            &child_preview.op_id,
            &child_preview.preview_token,
            4_000,
        )
        .unwrap_err();
    assert!(
        matches!(child_err, RemoteUndoRefusal::ExcludedByFilter(_)),
        "{child_err:?}"
    );
    f.assert_no_path_leak(&child_err, &["secret-child.md"]);
    assert_eq!(std::fs::read(&child_path).unwrap(), child_bytes);
    assert_eq!(
        std::fs::metadata(&child_path).unwrap().modified().unwrap(),
        child_mtime
    );
}

#[test]
fn same_path_uid_replacement_refuses_closing_parent_of_restored_open_child() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let parent1 = f.app.add("Parent One").unwrap();
    let parent2 = f.app.add("Parent Two").unwrap();
    f.app.set_state(&parent1.key, "done").unwrap();

    let old_child = f.remote_create_as(
        actor("bob", WriteActorKind::Individual),
        Some(&TaskUid::generate()),
        "Shared Slug",
        "",
        Some(parent1.uid.clone()),
    );
    let shared_path = f.task_path(&old_child.uid);

    let cmd = TaskUid::generate();
    f.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd),
        &parent1.uid,
        |t| t.state = "todo".into(),
        &["state"],
    );
    f.remote_delete_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd),
        &old_child.uid,
    );
    let new_child = f.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd),
        "Shared Slug",
        "",
        Some(parent2.uid.clone()),
    );
    assert_eq!(f.task_path(&new_child.uid), shared_path);

    let err = f.app.preview_remote_undo_for_actor("alice").unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Hierarchy(_)), "{err:?}");
    assert!(
        err.to_string().contains(&old_child.key.to_string()),
        "{err}"
    );
}

#[test]
fn same_path_uid_replacement_detects_parent_cycle_with_shared_parent() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let foreign_parent = TaskUid::generate();

    let mut clean_snap = empty_peer_snapshot();
    clean_snap.tasks.push(peer_task(
        foreign_parent.clone(),
        "PER",
        1,
        Vec::new(),
        None,
    ));
    let f = f.with_foreign_reader(Arc::new(MockForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "peer".into(),
            prefix: Some("PER".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }],
        snaps: BTreeMap::from([("peer".into(), clean_snap)]),
    }));

    let old_child = f.remote_create_as(
        actor("bob", WriteActorKind::Individual),
        Some(&TaskUid::generate()),
        "Shared Slug",
        "",
        Some(foreign_parent.clone()),
    );
    let shared_path = f.task_path(&old_child.uid);

    let cmd = TaskUid::generate();
    f.remote_delete_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd),
        &old_child.uid,
    );
    let new_child = f.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd),
        "Shared Slug",
        "",
        Some(foreign_parent.clone()),
    );
    assert_eq!(f.task_path(&new_child.uid), shared_path);

    let mut cycle_snap = empty_peer_snapshot();
    cycle_snap.tasks.push(peer_task(
        foreign_parent,
        "PER",
        1,
        Vec::new(),
        Some(old_child.uid.clone()),
    ));
    let f = f.with_foreign_reader(Arc::new(MockForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "peer".into(),
            prefix: Some("PER".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }],
        snaps: BTreeMap::from([("peer".into(), cycle_snap)]),
    }));

    let err = f.app.preview_remote_undo_for_actor("alice").unwrap_err();
    assert!(matches!(err, RemoteUndoRefusal::Hierarchy(_)), "{err:?}");
    assert!(err.to_string().contains("cycle"), "{err}");
}

#[test]
fn cross_path_same_uid_replacement_preserves_parent_links_and_rolls_back() {
    let f = Fixture::new();
    let _seed = f.seed_history();
    let parent1 = f.app.add("Parent One").unwrap();
    let parent2 = f.app.add("Parent Two").unwrap();

    let moved = f.remote_create_as(
        actor("bob", WriteActorKind::Individual),
        Some(&TaskUid::generate()),
        "Old Path Name",
        "",
        Some(parent1.uid.clone()),
    );
    let old_path = f.task_path(&moved.uid);

    let move_cmd = TaskUid::generate();
    f.remote_delete_as(
        actor("alice", WriteActorKind::Individual),
        Some(&move_cmd),
        &moved.uid,
    );
    let new_key = TaskKey::new("DEM", f.app.reserve_key("DEM").unwrap());
    let mut recreated = moved.clone();
    recreated.key = new_key.clone();
    recreated.title = "New Path Name".into();
    recreated.parent = Some(parent2.uid.clone());
    recreated.updated = jiff::Timestamp::now();
    f.app
        .apply_client_write(ClientWrite {
            task: recreated,
            expected: None,
            operation: Some(WriteOperation::Edit),
            command: Some(move_cmd.clone()),
            actor: Some(actor("alice", WriteActorKind::Individual)),
            normalize_due_spelling: true,
            set: BTreeSet::new(),
            transfer_from: None,
            priority_from_client_name: true,
            parent_aware: true,
            allow_open_sub_tasks: false,
        })
        .unwrap();
    let new_path = f.task_path(&moved.uid);
    assert_ne!(new_path, old_path);

    let _sub = f.remote_create_as(
        actor("bob", WriteActorKind::Individual),
        Some(&TaskUid::generate()),
        "Sub of moved",
        "",
        Some(moved.uid.clone()),
    );

    let preview = f.app.preview_remote_undo_for_actor("alice").unwrap();
    assert_eq!(preview.command_id, move_cmd);
    assert_eq!(preview.keys, vec![moved.key.clone(), new_key]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&f.repo, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = f
            .app
            .execute_remote_undo_for_actor(
                "alice",
                &preview.command_id,
                &preview.op_id,
                &preview.preview_token,
                2_000,
            )
            .unwrap_err();
        std::fs::set_permissions(&f.repo, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(err, RemoteUndoRefusal::Unavailable(_)), "{err:?}");
        let links = SqliteIndex::open(&f.index_path)
            .unwrap()
            .all_cached_parent_links()
            .unwrap();
        assert!(
            links.contains(&("demo".into(), moved.uid.clone(), parent2.uid.clone())),
            "rollback should keep parent2 link: {links:?}"
        );
    }

    f.app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            3_000,
        )
        .unwrap();
    assert!(old_path.exists());
    assert!(!new_path.exists());
    assert_eq!(
        f.app.get_by_uid(&moved.uid).unwrap().unwrap().parent,
        Some(parent1.uid.clone())
    );
    let links = SqliteIndex::open(&f.index_path)
        .unwrap()
        .all_cached_parent_links()
        .unwrap();
    assert!(
        links.contains(&("demo".into(), moved.uid.clone(), parent1.uid.clone())),
        "parent1 link should remain after undo: {links:?}"
    );
    f.app.set_state(&parent2.key, "done").unwrap();
    let close_p1 = f.app.set_state(&parent1.key, "done").unwrap_err();
    assert!(
        close_p1.to_string().contains(&moved.key.to_string()),
        "{close_p1}"
    );
}

#[test]
fn transient_peer_busy_during_hierarchy_checks_returns_unavailable() {
    let f_del = Fixture::new();
    let _seed = f_del.seed_history();
    let cmd_del = TaskUid::generate();
    let created = f_del.remote_create_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_del),
        "Delete check busy",
        "",
        None,
    );
    let preview = f_del.app.preview_remote_undo_for_actor("alice").unwrap();
    let snap_before = f_del.vault_snapshot();
    let f_del = f_del.with_foreign_reader(Arc::new(SequenceForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "base".into(),
            prefix: Some("BAS".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }],
        responses: std::sync::Mutex::new(std::collections::VecDeque::from([
            Ok(empty_peer_snapshot()),
            Err(cadet_core::BackendError::ProjectBusy.into()),
            Ok(empty_peer_snapshot()),
            Ok(empty_peer_snapshot()),
        ])),
    }));
    let err = f_del
        .app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            2_000,
        )
        .unwrap_err();
    assert_eq!(
        err,
        RemoteUndoRefusal::Unavailable("project hierarchy could not be verified for undo".into())
    );
    assert_eq!(f_del.vault_snapshot(), snap_before);
    f_del
        .app
        .execute_remote_undo_for_actor(
            "alice",
            &preview.command_id,
            &preview.op_id,
            &preview.preview_token,
            3_000,
        )
        .unwrap();
    assert!(f_del.app.get_by_uid(&created.uid).unwrap().is_none());

    let f_close = Fixture::new();
    let _seed = f_close.seed_history();
    let parent = f_close.app.add("Reopened parent").unwrap();
    f_close.app.set_state(&parent.key, "done").unwrap();
    let cmd_reopen = TaskUid::generate();
    f_close.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_reopen),
        &parent.uid,
        |t| t.state = "todo".into(),
        &["state"],
    );
    SqliteIndex::open(&f_close.index_path)
        .unwrap()
        .upsert_parent_link("base", &TaskUid::generate(), Some(&parent.uid))
        .unwrap();
    let f_close = f_close.with_foreign_reader(Arc::new(SequenceForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "base".into(),
            prefix: Some("BAS".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }],
        responses: std::sync::Mutex::new(std::collections::VecDeque::from([
            Err(cadet_core::BackendError::Unavailable(
                "database file /srv/secret/base.db busy".into(),
            )
            .into()),
            Ok(empty_peer_snapshot()),
        ])),
    }));
    let err = f_close
        .app
        .preview_remote_undo_for_actor("alice")
        .unwrap_err();
    assert_eq!(
        err,
        RemoteUndoRefusal::Unavailable("project hierarchy could not be verified for undo".into())
    );
    f_close.assert_no_path_leak(&err, &["/srv/secret", "base.db"]);
    assert!(f_close.app.preview_remote_undo_for_actor("alice").is_ok());

    let f_cycle = Fixture::new();
    let _seed = f_cycle.seed_history();
    let foreign_parent = TaskUid::generate();
    let task = f_cycle.app.add("Has foreign parent").unwrap();
    let git = GitNet::new(f_cycle.repo.clone(), f_cycle.vault.clone());
    let path = f_cycle.task_path(&task.uid);
    let orig = std::fs::read_to_string(&path).unwrap();
    let with_parent = orig.replace(
        "state: todo\n",
        &format!("state: todo\nparent: {}\n", foreign_parent.as_str()),
    );
    let named = vec![path.display().to_string()];
    let w = git.begin("seed foreign parent", Ok(named.clone()), false);
    std::fs::write(&path, &with_parent).unwrap();
    git.finish(w, "seed foreign parent", Ok(named), None)
        .unwrap();
    f_cycle.app.reconcile(2_000).unwrap();

    let cmd_clear = TaskUid::generate();
    f_cycle.remote_edit_as(
        actor("alice", WriteActorKind::Individual),
        Some(&cmd_clear),
        &task.uid,
        |t| t.parent = None,
        &["parent"],
    );
    let f_cycle = f_cycle.with_foreign_reader(Arc::new(SequenceForeignReader {
        peers: vec![ForeignProjectInfo {
            id: "base".into(),
            prefix: Some("BAS".into()),
            prefix_aliases: Vec::new(),
            is_local: true,
            is_served: true,
        }],
        responses: std::sync::Mutex::new(std::collections::VecDeque::from([
            Err(cadet_core::BackendError::ProjectBusy.into()),
            Ok(empty_peer_snapshot()),
        ])),
    }));
    let err = f_cycle
        .app
        .preview_remote_undo_for_actor("alice")
        .unwrap_err();
    assert_eq!(
        err,
        RemoteUndoRefusal::Unavailable("project hierarchy could not be verified for undo".into())
    );
    assert!(f_cycle.app.preview_remote_undo_for_actor("alice").is_ok());
}

#[test]
fn invalid_actor_inputs_headers_and_automated_execute_fail_closed() {
    let f = Fixture::new();
    let seed = f.seed_history();
    let dummy_cmd = TaskUid::generate();

    for bad_actor in ["", "Alice", "alice bob"] {
        assert!(
            matches!(
                f.app.preview_remote_undo_for_actor(bad_actor).unwrap_err(),
                RemoteUndoRefusal::AmbiguousAuthorship(_)
            ),
            "{bad_actor:?}: preview"
        );
        assert!(
            matches!(
                f.app
                    .remote_undo_status_for_actor(bad_actor, &dummy_cmd, "op", "tok")
                    .unwrap_err(),
                RemoteUndoRefusal::AmbiguousAuthorship(_)
            ),
            "{bad_actor:?}: status"
        );
        assert!(
            matches!(
                f.app
                    .execute_remote_undo_for_actor(bad_actor, &dummy_cmd, "op", "tok", 2_000)
                    .unwrap_err(),
                RemoteUndoRefusal::AmbiguousAuthorship(_)
            ),
            "{bad_actor:?}: execute"
        );
    }

    let bot_cmd = TaskUid::generate();
    f.remote_edit_as(
        actor("sync-bot", WriteActorKind::Automated),
        Some(&bot_cmd),
        &seed.uid,
        |t| t.state = "doing".into(),
        &["state"],
    );
    assert_eq!(
        f.app
            .execute_remote_undo_for_actor("sync-bot", &bot_cmd, "op", "tok", 2_000)
            .unwrap_err(),
        RemoteUndoRefusal::AutomatedNotEligible
    );

    for (name, extra_headers) in [
        (
            "missing-actor-kind",
            format!(
                "cadet-actor alice\ncadet-command {}\n",
                TaskUid::generate().as_str()
            ),
        ),
        (
            "invalid-actor-kind",
            format!(
                "cadet-actor alice\ncadet-actor-kind bogus\ncadet-command {}\n",
                TaskUid::generate().as_str()
            ),
        ),
    ] {
        let f_bad = Fixture::new();
        let _seed = f_bad.seed_history();
        f_bad.append_raw_commit(&extra_headers, name);
        assert!(
            matches!(
                f_bad
                    .app
                    .preview_remote_undo_for_actor("alice")
                    .unwrap_err(),
                RemoteUndoRefusal::AmbiguousAuthorship(_)
            ),
            "{name}: should fail closed"
        );
    }
}
