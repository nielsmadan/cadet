use crate::shared;

use crate::shared::last_change;
use assert_cmd::Command;
use cadet_backend_remote::RemoteBackend;
use cadet_core::{
    Backend, BackendError, ChangeSet, FieldValue, PutOptions, Task, TaskKey, TaskUid,
    WriteOperation, revision,
};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_server::storage::sqlite::SqliteStorage;
use cadet_server::storage::{Storage, StorageError};
use predicates::prelude::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, mpsc};
use tokio::sync::oneshot;

const TOKEN: &str = "configured-test-token";
const BACKENDS: [&str; 2] = ["markdown", "local-db"];

struct Server {
    url: String,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(storage: Arc<dyn Storage>) -> Self {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let router = build_router(AppState::new(storage, TOKEN.into(), 2 * 1024 * 1024));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                ready_tx.send(listener.local_addr().unwrap()).unwrap();
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
        });
        Self {
            url: format!("http://{}", ready_rx.recv().unwrap()),
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        let _ = self.thread.take().unwrap().join();
    }
}

fn cadet(home: &Path) -> Command {
    Command::from_std(shared::cadet(home))
}

fn ok(home: &Path, args: &[&str]) -> String {
    let out = cadet(home).args(args).assert().success();
    String::from_utf8(out.get_output().stdout.clone()).unwrap()
}

fn undo(home: &Path, force: &[&str]) {
    let shown = cadet(home).arg("undo").args(force).output().unwrap();
    ok(
        home,
        &[&["undo", "--op", &last_change(&shown)], force].concat(),
    );
}

fn refused(home: &Path, args: &[&str], message: &str) {
    cadet(home)
        .args(args)
        .assert()
        .failure()
        .stderr(predicate::str::contains(message));
}

struct Fixture {
    dir: tempfile::TempDir,
    backend: &'static str,
    server: Server,
}

impl Fixture {
    fn new(backend: &'static str) -> Self {
        Self::with_allowed(backend, None)
    }

    fn with_allowed(backend: &'static str, allowed: Option<&[String]>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let studio = dir.path().join("studio");
        add_local(&studio, "work", backend, &dir.path().join("work"));
        let storage = ConfiguredStorage::open(studio, allowed).unwrap();
        let server = Server::start(Arc::new(storage));
        let fixture = Self {
            dir,
            backend,
            server,
        };
        fixture
            .edit_config(|toml| format!("{toml}\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n"));
        fixture.attach("work").success();
        fixture
    }

    fn studio(&self) -> PathBuf {
        self.dir.path().join("studio")
    }

    fn mac(&self) -> PathBuf {
        self.dir.path().join("mac")
    }

    fn store(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    fn attach(&self, id: &str) -> assert_cmd::assert::Assert {
        cadet(&self.mac())
            .args(["project", "add", id, "--backend", "remote"])
            .args(["--url", &self.server.url, "--token", TOKEN])
            .assert()
    }

    fn config_path(&self) -> PathBuf {
        match self.backend {
            "markdown" => self.store().join("project.toml"),
            _ => self.store().with_extension("toml"),
        }
    }

    fn edit_config(&self, edit: impl FnOnce(&str) -> String) {
        let path = self.config_path();
        let toml = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, edit(&toml)).unwrap();
    }

    fn remote(&self) -> RemoteBackend {
        self.remote_for("work")
    }

    fn remote_for(&self, id: &str) -> RemoteBackend {
        RemoteBackend::new(&self.server.url, id, TOKEN).unwrap()
    }

    fn uid(&self, key: &str) -> TaskUid {
        let shown: Value =
            serde_json::from_str(&ok(&self.studio(), &["show", key, "--json"])).unwrap();
        TaskUid::parse(shown["task"]["uid"].as_str().unwrap()).unwrap()
    }

    fn fetch(&self, key: &str) -> Task {
        self.remote().get(self.uid(key)).unwrap().unwrap()
    }

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent();
        let request = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}/v1{path}", self.server.url))
            .header("Authorization", format!("Bearer {TOKEN}"))
            .header("Content-Type", "application/json")
            .body(body.map(Value::to_string).unwrap_or_default())
            .unwrap();
        let mut response = agent.run(request).unwrap();
        let status = response.status().as_u16();
        let text = response.body_mut().read_to_string().unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
}

fn add_local(home: &Path, id: &str, backend: &str, path: &Path) {
    let path = path.to_str().unwrap();
    ok(
        home,
        &[
            "project",
            "add",
            id,
            "--backend",
            backend,
            "--path",
            path,
            "--prefix",
            &id[..3].to_uppercase(),
        ],
    );
}

fn claimed(task: &Task, owner: &str) -> Task {
    let mut task = task.clone();
    task.state = "doing".into();
    task.fields
        .insert("owner".into(), FieldValue::Str(owner.into()));
    task
}

fn put(
    remote: &RemoteBackend,
    base: &Task,
    next: Task,
    operation: WriteOperation,
) -> Result<(), BackendError> {
    let options = PutOptions {
        operation,
        ..Default::default()
    };
    remote.put(next, Some(revision(base)), options).map(|_| ())
}

fn listed(remote: &RemoteBackend) -> Vec<Task> {
    match remote.scan(None).unwrap() {
        ChangeSet::Snapshot {
            snapshot, tasks, ..
        } => {
            assert!(snapshot.complete);
            tasks.into_values().collect()
        }
        ChangeSet::Delta { .. } | ChangeSet::Partial { .. } => {
            panic!("a configured project is served as full snapshots")
        }
    }
}

#[test]
fn both_sides_edit_the_same_store() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "from the studio"]);
        ok(&f.mac(), &["add", "from the mac"]);
        ok(&f.mac(), &["set", "WOR-1", "body=first line\nsecond line"]);
        ok(&f.studio(), &["set", "WOR-2", "title=renamed"]);
        ok(&f.mac(), &["depends", "add", "WOR-2", "WOR-1"]);

        let on_studio = ok(&f.studio(), &["show", "WOR-1"]);
        assert!(on_studio.contains("first line\nsecond line"), "{on_studio}");
        let on_mac = ok(&f.mac(), &["show", "WOR-2"]);
        assert!(on_mac.contains("renamed"), "{on_mac}");
        assert!(on_mac.contains("waiting for WOR-1"), "{on_mac}");
        refused(&f.mac(), &["rm", "WOR-1"], "WOR-2 depends on it");

        ok(&f.studio(), &["depends", "remove", "WOR-2", "WOR-1"]);
        ok(&f.mac(), &["rm", "WOR-1"]);
        refused(&f.studio(), &["show", "WOR-1"], "no task with key WOR-1");
        assert_eq!(listed(&f.remote()).len(), 1);
    }
}

#[test]
fn local_and_remote_adds_never_share_a_key() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        let start = Barrier::new(4);
        std::thread::scope(|scope| {
            for (home, name) in [
                (f.studio(), "studio-a"),
                (f.studio(), "studio-b"),
                (f.mac(), "mac-a"),
                (f.mac(), "mac-b"),
            ] {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for n in 0..3 {
                        ok(&home, &["add", &format!("{name} {n}")]);
                    }
                });
            }
        });
        let mut keys: Vec<u32> = listed(&f.remote()).iter().map(|t| t.key.number).collect();
        keys.sort_unstable();
        assert_eq!(keys, (1..=12).collect::<Vec<_>>());
    }
}

#[test]
fn only_one_of_two_racing_claimants_wins() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        for round in 1..=3 {
            let key = format!("WOR-{round}");
            ok(&f.studio(), &["add", "contested"]);
            let uid = f.uid(&key);
            let start = Barrier::new(2);
            let wins: Vec<bool> = std::thread::scope(|scope| {
                [(f.studio(), "studio"), (f.mac(), "mac")]
                    .map(|(home, owner)| {
                        let (start, key, uid) = (&start, &key, &uid);
                        scope.spawn(move || {
                            start.wait();
                            cadet(&home)
                                .args(["claim", key, "--uid", uid.as_str(), "--owner", owner])
                                .args(["--from", "todo", "--to", "doing"])
                                .output()
                                .unwrap()
                                .status
                                .success()
                        })
                    })
                    .map(|claim| claim.join().unwrap())
                    .to_vec()
            });
            assert_eq!(wins.iter().filter(|won| **won).count(), 1, "{wins:?}");
            let winner = if wins[0] { "studio" } else { "mac" };
            assert_eq!(
                f.fetch(&key).fields["owner"],
                FieldValue::Str(winner.into())
            );
        }
    }
}

#[test]
fn a_write_based_on_an_old_revision_is_refused() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "original"]);
        let read = f.fetch("WOR-1");
        ok(&f.studio(), &["set", "WOR-1", "title=changed here"]);

        let mut next = read.clone();
        next.title = "changed there".into();
        assert!(matches!(
            put(&f.remote(), &read, next, WriteOperation::Edit),
            Err(BackendError::RevisionMismatch)
        ));
        assert!(matches!(
            f.remote().delete(read.uid.clone(), Some(revision(&read))),
            Err(BackendError::RevisionMismatch)
        ));
        assert!(matches!(
            f.remote().delete(read.uid.clone(), None),
            Err(BackendError::Refused(_))
        ));
        assert_eq!(f.fetch("WOR-1").title, "changed here");
    }
}

#[test]
fn a_claim_rechecks_a_prerequisite_reopened_after_the_read() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "first"]);
        ok(&f.studio(), &["add", "second"]);
        ok(&f.studio(), &["depends", "add", "WOR-2", "WOR-1"]);
        ok(&f.studio(), &["done", "WOR-1"]);
        let read = f.fetch("WOR-2");
        ok(&f.studio(), &["mv", "WOR-1", "todo"]);

        let remote = f.remote();
        match put(&remote, &read, claimed(&read, "mac"), WriteOperation::Claim) {
            Err(BackendError::Refused(message)) => {
                assert!(message.contains("WOR-2 is waiting for WOR-1"), "{message}");
            }
            other => panic!("expected a refused claim, got {other:?}"),
        }
        assert_eq!(f.fetch("WOR-2").state, "todo");

        put(&remote, &read, claimed(&read, "mac"), WriteOperation::Edit).unwrap();
        assert_eq!(f.fetch("WOR-2").state, "doing");
    }
}

#[test]
fn claim_and_release_check_the_owner_they_change() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "owned"]);
        ok(&f.studio(), &["add", "unfinished"]);
        let (free, other) = (f.fetch("WOR-1"), f.fetch("WOR-2"));
        let remote = f.remote();
        for not_a_claim in [
            Task {
                state: "doing".into(),
                ..free.clone()
            },
            Task {
                state: "todo".into(),
                ..claimed(&free, "mac")
            },
            claimed(&free, " "),
            Task {
                depends_on: vec![other.uid.as_str().to_string()],
                ..claimed(&free, "mac")
            },
        ] {
            assert!(matches!(
                put(&remote, &free, not_a_claim, WriteOperation::Claim),
                Err(BackendError::Refused(_))
            ));
        }
        put(&remote, &free, claimed(&free, "mac"), WriteOperation::Claim).unwrap();
        let held = f.fetch("WOR-1");
        assert!(matches!(
            put(
                &remote,
                &held,
                claimed(&held, "other"),
                WriteOperation::Claim
            ),
            Err(BackendError::Refused(_))
        ));
        let uid = held.uid.as_str();
        ok(
            &f.mac(),
            &[
                "release", "WOR-1", "--uid", uid, "--owner", "mac", "--from", "doing", "--to",
                "todo",
            ],
        );
        assert!(!f.fetch("WOR-1").fields.contains_key("owner"));
    }
}

#[test]
fn links_are_checked_against_the_tasks_that_exist_now() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        for title in ["first", "second", "third"] {
            ok(&f.studio(), &["add", title]);
        }
        let (first, second) = (f.fetch("WOR-1"), f.fetch("WOR-2"));
        let gone = f.fetch("WOR-3");
        ok(&f.studio(), &["rm", "WOR-3"]);
        let remote = f.remote();
        let linked = |task: &Task, to: &Task| Task {
            depends_on: vec![to.uid.as_str().to_string()],
            ..task.clone()
        };
        let refusal = |result| match result {
            Err(BackendError::Refused(message)) => message,
            other => panic!("expected a refusal, got {other:?}"),
        };

        let missing = put(&remote, &first, linked(&first, &gone), WriteOperation::Edit);
        assert!(refusal(missing).contains("does not identify a unique task"));
        let itself = put(
            &remote,
            &first,
            linked(&first, &first),
            WriteOperation::Edit,
        );
        assert!(refusal(itself).contains("cannot depend on itself"));

        ok(&f.studio(), &["depends", "add", "WOR-2", "WOR-1"]);
        let cycle = put(
            &remote,
            &first,
            linked(&first, &second),
            WriteOperation::Edit,
        );
        assert!(refusal(cycle).contains("cycle"));
        let referenced = remote.delete(first.uid.clone(), Some(revision(&first)));
        assert!(refusal(referenced).contains("WOR-2 depends on it"));
    }
}

#[test]
fn the_server_applies_the_projects_workflow_and_field_rules() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "ruled"]);
        f.edit_config(|toml| {
            format!(
                "{toml}\n[[fields]]\nname = \"hold_reason\"\ntype = \"text\"\n\n[rules]\nrequire_hold_reason = true\n"
            )
            .replace("states = [", "states = [\"blocked\", ")
        });
        let task = f.fetch("WOR-1");
        let attempts = [
            Task {
                state: "blocked".into(),
                ..task.clone()
            },
            Task {
                state: "nowhere".into(),
                ..task.clone()
            },
            Task {
                due: Some("someday".into()),
                ..task.clone()
            },
            Task {
                title: " ".into(),
                ..task.clone()
            },
        ];
        for next in attempts {
            assert!(matches!(
                put(&f.remote(), &task, next, WriteOperation::Edit),
                Err(BackendError::Refused(_))
            ));
        }
        assert_eq!(revision(&f.fetch("WOR-1")), revision(&task));
    }
}

#[test]
fn a_config_edit_reaches_the_client_under_a_new_version() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.mac(), &["add", "mover"]);
        let remote = f.remote();
        let (original, first) = remote.load_project_toml().unwrap();
        f.edit_config(|toml| toml.replace("states = [", "states = [\"review\", "));

        let (edited, second) = remote.load_project_toml().unwrap();
        assert_ne!(first, second);
        assert!(edited.contains("review"));
        ok(&f.mac(), &["mv", "WOR-1", "review"]);

        f.edit_config(|_| original.clone());
        assert_eq!(remote.load_project_toml().unwrap(), (original, first));
    }
}

#[test]
fn moving_a_project_to_another_store_replaces_what_clients_see() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "old store"]);
        ok(&f.studio(), &["add", "old store too"]);
        ok(&f.mac(), &["ls"]);
        let (toml, before) = f.remote().load_project_toml().unwrap();

        let elsewhere = tempfile::tempdir().unwrap();
        let moved = elsewhere.path().join("moved");
        let other_home = elsewhere.path().join("home");
        add_local(&other_home, "work", backend, &moved);
        ok(&other_home, &["add", "new store"]);
        let config = match backend {
            "markdown" => moved.join("project.toml"),
            _ => moved.with_extension("toml"),
        };
        std::fs::write(config, &toml).unwrap();
        let registry = f.studio().join("config.toml");
        let edited = std::fs::read_to_string(&registry)
            .unwrap()
            .replace(f.store().to_str().unwrap(), moved.to_str().unwrap());
        std::fs::write(&registry, edited).unwrap();

        let (same_toml, after) = f.remote().load_project_toml().unwrap();
        assert_eq!(same_toml, toml);
        assert_ne!(before, after);
        let titles: Vec<String> = listed(&f.remote()).into_iter().map(|t| t.title).collect();
        assert_eq!(titles, ["new store"]);
        assert!(ok(&f.studio(), &["ls"]).contains("new store"));
        assert!(ok(&f.mac(), &["add", "after the move"]).starts_with("WOR-3"));
    }
}

#[test]
fn a_database_swapped_in_at_the_same_path_is_read_afresh() {
    let f = Fixture::new("local-db");
    ok(&f.studio(), &["add", "old database"]);
    ok(&f.mac(), &["ls"]);

    let elsewhere = tempfile::tempdir().unwrap();
    let other = elsewhere.path().join("other");
    let other_home = elsewhere.path().join("home");
    add_local(&other_home, "work", "local-db", &other);
    for n in 0..4 {
        ok(&other_home, &["add", &format!("new database {n}")]);
    }
    std::fs::copy(&other, f.store()).unwrap();

    assert_eq!(listed(&f.remote()).len(), 4);
    assert!(!ok(&f.studio(), &["ls"]).contains("old database"));
}

#[test]
fn a_briefly_missing_database_is_refused_without_losing_tasks() {
    let f = Fixture::new("local-db");
    ok(&f.studio(), &["add", "first"]);
    ok(&f.studio(), &["add", "second"]);
    let before = ok(&f.studio(), &["ls"]);
    assert_eq!(ok(&f.mac(), &["ls"]), before);
    let aside = f.dir.path().join("aside");
    std::fs::rename(f.store(), &aside).unwrap();

    refused(&f.studio(), &["ls"], "is missing");
    assert!(!f.store().exists());
    assert!(matches!(
        f.remote().scan(None),
        Err(BackendError::ProjectUnavailable(_))
    ));
    assert_eq!(ok(&f.mac(), &["ls"]), before);
    std::fs::rename(&aside, f.store()).unwrap();
    assert_eq!(ok(&f.studio(), &["ls"]), before);
    assert_eq!(ok(&f.mac(), &["ls"]), before);
}

#[test]
fn a_reservation_made_before_a_move_does_not_reach_the_new_store() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "old store"]);
        let template = f.fetch("WOR-1");
        let reserved = f
            .remote()
            .allocate_key_number("WOR".into())
            .unwrap()
            .unwrap();
        let moved = f.dir.path().join("moved");
        add_local(&f.dir.path().join("other-home"), "work", backend, &moved);
        let registry = f.studio().join("config.toml");
        let edited = std::fs::read_to_string(&registry)
            .unwrap()
            .replace(f.store().to_str().unwrap(), moved.to_str().unwrap());
        std::fs::write(&registry, edited).unwrap();

        let late = Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("WOR", reserved),
            ..template
        };
        assert!(matches!(
            f.remote().put(late, None, PutOptions::default()),
            Err(BackendError::Refused(message)) if message.contains("not reserved")
        ));
        assert!(ok(&f.studio(), &["add", "new store"]).starts_with("WOR-3"));
    }
}

#[test]
fn an_empty_database_swapped_in_replaces_the_old_tasks() {
    let f = Fixture::new("local-db");
    ok(&f.studio(), &["add", "old database"]);
    ok(&f.mac(), &["ls"]);
    let template = f.fetch("WOR-1");
    let reserved = f
        .remote()
        .allocate_key_number("WOR".into())
        .unwrap()
        .unwrap();

    let empty = f.dir.path().join("empty");
    add_local(&f.dir.path().join("other-home"), "work", "local-db", &empty);
    std::fs::copy(&empty, f.store()).unwrap();

    assert_eq!(listed(&f.remote()), vec![]);
    assert_eq!(f.remote().get(template.uid.clone()).unwrap(), None);
    assert!(!ok(&f.studio(), &["ls"]).contains("old database"));
    let late = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("WOR", reserved),
        ..template
    };
    assert!(matches!(
        f.remote().put(late, None, PutOptions::default()),
        Err(BackendError::Refused(_))
    ));
}

#[test]
fn a_stand_in_database_is_not_served_as_the_missing_one() {
    let f = Fixture::new("local-db");
    ok(&f.studio(), &["add", "kept"]);
    let uid = f.uid("WOR-1");
    let aside = f.dir.path().join("aside");
    std::fs::rename(f.store(), &aside).unwrap();
    refused(&f.studio(), &["ls"], "is missing");

    assert!(matches!(
        f.remote().scan(None),
        Err(BackendError::ProjectUnavailable(_))
    ));
    assert!(matches!(
        f.remote().get(uid.clone()),
        Err(BackendError::ProjectUnavailable(_))
    ));
    std::fs::rename(&aside, f.store()).unwrap();
    assert_eq!(listed(&f.remote()).len(), 1);
    assert!(f.remote().get(uid).unwrap().is_some());
}

#[test]
fn a_claim_or_release_under_an_outdated_key_is_refused() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "one"]);
        let free = f.fetch("WOR-1");
        let remote = f.remote();
        let renumbered = |task: Task| Task {
            key: TaskKey::new("WOR", 7),
            ..task
        };
        assert!(matches!(
            put(
                &remote,
                &free,
                renumbered(claimed(&free, "mac")),
                WriteOperation::Claim
            ),
            Err(BackendError::Refused(_))
        ));
        assert_eq!(f.fetch("WOR-1").state, "todo");
        put(&remote, &free, claimed(&free, "mac"), WriteOperation::Claim).unwrap();
        let held = f.fetch("WOR-1");
        let mut freed = held.clone();
        freed.state = "todo".into();
        freed.fields.remove("owner");
        assert!(matches!(
            put(
                &remote,
                &held,
                renumbered(freed.clone()),
                WriteOperation::Release
            ),
            Err(BackendError::Refused(_))
        ));
        put(&remote, &held, freed, WriteOperation::Release).unwrap();

        let current = f.fetch("WOR-1");
        let mut edited = renumbered(current.clone());
        edited.title = "edited".into();
        put(&remote, &current, edited, WriteOperation::Edit).unwrap();
        assert_eq!(f.fetch("WOR-1").title, "edited");
    }
}

#[test]
fn a_field_type_change_reaches_values_already_cached() {
    let f = Fixture::new("local-db");
    f.edit_config(|toml| format!("{toml}\n[[fields]]\nname = \"size\"\ntype = \"int\"\n"));
    ok(&f.studio(), &["add", "sized", "--set", "size=3"]);
    assert_eq!(listed(&f.remote())[0].fields["size"], FieldValue::Int(3));

    f.edit_config(|toml| toml.replace("type = \"int\"", "type = \"str\""));
    assert_eq!(
        listed(&f.remote())[0].fields["size"],
        f.fetch("WOR-1").fields["size"]
    );
}

#[test]
fn a_file_edited_outside_cadet_is_not_overwritten() {
    let f = Fixture::new("markdown");
    ok(&f.studio(), &["add", "note"]);
    let read = f.fetch("WOR-1");
    let file = f.store().join("note.md");
    let edited = std::fs::read_to_string(&file).unwrap() + "\nwritten in an editor\n";
    std::fs::write(&file, &edited).unwrap();

    let mut next = read.clone();
    next.body = "written remotely".into();
    assert!(matches!(
        put(&f.remote(), &read, next, WriteOperation::Edit),
        Err(BackendError::RevisionMismatch)
    ));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);
    assert!(ok(&f.mac(), &["show", "WOR-1"]).contains("written in an editor"));
}

#[test]
fn one_undo_on_the_studio_reverts_one_remote_command() {
    for args in [
        &["set", "WOR-2", "body=changed"][..],
        &["rm", "WOR-2"],
        &["rm", "WOR-2", "WOR-3"],
        &["done", "WOR-2", "WOR-3"],
    ] {
        for edited_first in [true, false] {
            let f = Fixture::new("markdown");
            for title in ["one", "two", "three"] {
                ok(&f.studio(), &["add", title]);
            }
            std::fs::remove_file(f.studio().join("repos/work.git/cadet-source")).unwrap();
            let read = |name: &str| std::fs::read(f.store().join(name)).ok();
            let uid = |key: &str| {
                let shown: Value =
                    serde_json::from_str(&ok(&f.studio(), &["show", key, "--json"])).unwrap();
                shown["task"]["uid"].clone()
            };
            let one = read("one.md");
            if edited_first {
                ok(&f.mac(), &["set", "WOR-1", "body=changed"]);
            }
            let written = || ["two.md", "three.md"].map(read);
            let before = written();
            let uids = ["WOR-2", "WOR-3"].map(uid);

            ok(&f.mac(), args);
            assert_ne!(written(), before);
            let by_hand = [read("one.md").unwrap(), b"by hand  \r\n".to_vec()].concat();
            std::fs::write(f.store().join("one.md"), &by_hand).unwrap();
            std::fs::write(f.store().join("mine.md"), "not a task\n").unwrap();

            undo(&f.studio(), &[]);
            assert_eq!(written(), before, "{args:?}, edited first: {edited_first}");
            assert_eq!(["WOR-2", "WOR-3"].map(uid), uids, "{args:?}");
            assert_eq!(read("one.md").unwrap(), by_hand, "{args:?}");
            assert_eq!(read("mine.md").unwrap(), b"not a task\n");

            if edited_first {
                undo(&f.studio(), &["--force"]);
                assert_eq!(read("one.md"), one, "{args:?}");
            } else {
                refused(&f.studio(), &["undo"], "earlier history is kept in");
            }
            assert_eq!(written(), before, "{args:?}");
        }
    }
}

#[test]
fn library_writes_are_undone_one_by_one_unless_they_name_a_command() {
    let f = Fixture::new("markdown");
    for title in ["one", "two", "three"] {
        ok(&f.studio(), &["add", title]);
    }
    let read = || ["one.md", "two.md", "three.md"].map(|name| std::fs::read(f.store().join(name)));
    let states = || {
        read().map(|text| {
            let text = String::from_utf8(text.unwrap()).unwrap();
            let state = text.lines().find_map(|line| line.strip_prefix("state: "));
            state.unwrap().to_owned()
        })
    };
    let start = |backend: &RemoteBackend, key: &str| {
        let task = backend.get(f.uid(key)).unwrap().unwrap();
        let expected = revision(&task);
        let next = Task {
            state: "doing".into(),
            ..task
        };
        backend
            .put(next, Some(expected), PutOptions::default())
            .unwrap();
    };
    let undo = || undo(&f.studio(), &[]);

    let backend = f.remote();
    start(&backend, "WOR-1");
    start(&backend, "WOR-2");
    undo();
    assert_eq!(states(), ["doing", "todo", "todo"]);
    undo();
    assert_eq!(states(), ["todo", "todo", "todo"]);

    let batch = f.remote().for_command(TaskUid::generate());
    start(&batch, "WOR-1");
    start(&batch, "WOR-2");
    undo();
    assert_eq!(states(), ["todo", "todo", "todo"]);

    start(&batch, "WOR-1");
    start(&backend, "WOR-2");
    start(&batch, "WOR-3");
    undo();
    assert_eq!(states(), ["doing", "doing", "todo"]);
    undo();
    assert_eq!(states(), ["doing", "todo", "todo"]);
}

#[test]
fn a_stand_in_for_an_empty_database_is_not_served() {
    let f = Fixture::new("local-db");
    let db = f.store();
    let away = f.dir.path().join("away.db");
    ok(&f.mac(), &["ls"]);
    std::fs::rename(&db, &away).unwrap();
    refused(&f.studio(), &["ls"], "is missing");
    assert!(!db.exists());
    std::fs::write(&db, "").unwrap();
    refused(&f.studio(), &["ls"], "is empty");
    let refusal = "the project's store is unavailable";
    refused(&f.mac(), &["add", "lost"], refusal);
    assert!(f.remote().scan(None).is_err());

    std::fs::rename(&away, &db).unwrap();
    ok(&f.mac(), &["add", "kept"]);
    assert!(ok(&f.studio(), &["ls"]).contains("kept"));
}

#[test]
fn a_remote_edit_leaves_unmanaged_frontmatter_and_due_spelling_alone() {
    let f = Fixture::new("markdown");
    ok(&f.studio(), &["add", "note"]);
    let file = f.store().join("note.md");
    let raw = std::fs::read_to_string(&file).unwrap().replace(
        "state: todo",
        "state: todo\ndue: Dec 31, 2026\nmood: bright",
    );
    std::fs::write(&file, raw).unwrap();

    ok(&f.mac(), &["set", "WOR-1", "priority=high"]);
    let kept = std::fs::read_to_string(&file).unwrap();
    assert!(kept.contains("due: Dec 31, 2026"), "{kept}");
    assert!(kept.contains("mood: bright"), "{kept}");

    let unreadable = kept.replace("due: Dec 31, 2026", "due: [soon]");
    std::fs::write(&file, unreadable).unwrap();
    ok(&f.mac(), &["set", "WOR-1", "priority=low"]);
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("due: [soon]")
    );
    ok(&f.mac(), &["set", "WOR-1", "due="]);
    assert!(!std::fs::read_to_string(&file).unwrap().contains("due:"));
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_makes_only_its_project_unavailable() {
    use std::os::unix::fs::PermissionsExt;
    let set_mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for seen_before in [true, false] {
        let f = Fixture::new("markdown");
        ok(&f.studio(), &["add", "readable"]);
        ok(&f.studio(), &["add", "locked"]);
        ok(&f.mac(), &["ls"]);
        let file = if seen_before {
            f.store().join("locked.md")
        } else {
            let stranger = f.store().join("stranger.md");
            std::fs::write(&stranger, "---\ntitle: new\nstate: todo\n---\n").unwrap();
            stranger
        };
        set_mode(&file, 0o000);

        let ChangeSet::Snapshot {
            snapshot, tasks, ..
        } = f.remote().scan(None).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert!(!snapshot.complete);
        assert!(tasks.values().any(|t| t.title == "readable"));
        assert!(tasks.values().any(|t| t.title == "locked"));

        let ls = cadet(&f.mac()).args(["ls"]).assert().success();
        let stdout = String::from_utf8_lossy(&ls.get_output().stdout);
        let stderr = String::from_utf8_lossy(&ls.get_output().stderr);
        assert!(stdout.contains("readable") && stdout.contains("locked"));
        assert!(
            stderr.contains("the server could not read every task file"),
            "expected server incomplete warning in stderr: {stderr}"
        );

        let uid1 = f.uid("WOR-1");
        ok(
            &f.mac(),
            &[
                "claim",
                "--uid",
                uid1.as_str(),
                "--owner",
                "alice",
                "--from",
                "todo",
                "--to",
                "doing",
                "WOR-1",
            ],
        );
        ok(&f.mac(), &["set", "WOR-1", "title=updated"]);
        ok(&f.mac(), &["mv", "WOR-1", "done"]);
        ok(&f.mac(), &["add", "added while unreadable"]);
        let rm = cadet(&f.mac()).args(["rm", "WOR-1"]).assert().failure();
        let rm_err = String::from_utf8_lossy(&rm.get_output().stderr);
        assert!(
            rm_err.contains("the server's log names the files"),
            "rm error must point to the server log: {rm_err}"
        );
        assert!(f.remote().load_project().is_ok());

        set_mode(&file, 0o644);
        assert_eq!(listed(&f.remote()).len(), 3);
    }
}

#[test]
fn a_mass_disappearance_is_not_passed_on_to_clients() {
    let f = Fixture::new("markdown");
    for n in 0..12 {
        ok(&f.studio(), &["add", &format!("task {n}")]);
    }
    ok(&f.mac(), &["ls"]);
    let aside = f.dir.path().join("aside");
    std::fs::create_dir(&aside).unwrap();
    for n in 0..12 {
        let name = format!("task-{n}.md");
        std::fs::rename(f.store().join(&name), aside.join(&name)).unwrap();
    }

    cadet(&f.mac())
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("WOR-1 ").and(predicate::str::contains("WOR-12")))
        .stderr(
            predicate::str::contains("none of the 12 task files is there")
                .and(predicate::str::contains("nothing was deleted")),
        );
}

#[test]
fn deletion_grace_and_pending_notes_look_the_same_from_both_sides() {
    let f = Fixture::new("markdown");
    ok(&f.studio(), &["add", "stays"]);
    ok(&f.studio(), &["add", "vanishes"]);
    ok(&f.studio(), &["ls"]);
    std::fs::remove_file(f.store().join("vanishes.md")).unwrap();
    std::fs::write(
        f.store().join("loose.md"),
        "---\ntitle: loose\nstate: todo\n---\n",
    )
    .unwrap();

    let local = ok(&f.studio(), &["ls"]);
    let remote = ok(&f.mac(), &["ls"]);
    assert_eq!(local, remote);
    assert!(remote.contains("vanishes"));
    assert_eq!(listed(&f.remote()).len(), 2);
}

#[test]
fn a_waiting_renumber_is_shown_but_not_written_early() {
    let f = Fixture::new("markdown");
    ok(&f.studio(), &["add", "original"]);
    let copy = std::fs::read_to_string(f.store().join("original.md"))
        .unwrap()
        .replace(f.uid("WOR-1").as_str(), TaskUid::generate().as_str())
        .replace("original", "duplicate");
    let duplicate = f.store().join("duplicate.md");
    std::fs::write(&duplicate, copy).unwrap();

    let tasks = listed(&f.remote());
    let moving = tasks.iter().find(|t| t.title == "duplicate").unwrap();
    let staying = tasks.iter().find(|t| t.title == "original").unwrap();
    assert_ne!(moving.key, staying.key);

    let loser = if moving.renumbered_from.is_some() {
        moving
    } else {
        staying
    };
    let mut next = loser.clone();
    next.body = "edited while waiting".into();
    put(&f.remote(), loser, next, WriteOperation::Edit).unwrap();
    let stored = f.remote().get(loser.uid.clone()).unwrap().unwrap();
    assert_eq!(stored.key, TaskKey::new("WOR", 1));
    assert_eq!(stored.renumbered_from, None);
    assert!(stored.body.contains("edited while waiting"));
}

#[test]
fn unexposed_projects_look_unknown_on_every_route() {
    let allowed = ["work".to_string()];
    let f = Fixture::with_allowed("markdown", Some(&allowed));
    add_local(
        &f.studio(),
        "hidden",
        "markdown",
        &f.dir.path().join("hidden"),
    );
    ok(&f.studio(), &["--project", "hidden", "add", "secret"]);
    let uid = TaskUid::generate();
    let task = json!({
        "uid": uid.as_str(), "key": "HID-1", "title": "x", "state": "todo",
        "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z", "due": null,
        "priority": "normal", "tags": [], "renumbered_from": null,
        "possible_duplicate_of": null, "depends_on": [], "fields": {}, "body": "",
    });
    let config = json!({ "config_toml": "", "expected_version": null });
    let write = json!({ "task": task, "expected_revision": null });
    let task_path = format!("/tasks/{}", uid.as_str());
    let routes = [
        ("GET", "/config", None),
        ("PUT", "/config", Some(&config)),
        ("POST", "/next-key", Some(&json!({ "prefix": "HID" }))),
        ("GET", "/scan", None),
        ("GET", "/unowned", None),
        ("GET", task_path.as_str(), None),
        ("PUT", task_path.as_str(), Some(&write)),
        ("DELETE", task_path.as_str(), None),
    ]
    .map(|(method, path, body)| (method, path.to_string(), body.cloned()));
    for (method, path, body) in routes {
        let answers = ["hidden", "unknown"].map(|id| {
            let (status, answer) =
                f.request(method, &format!("/projects/{id}{path}"), body.as_ref());
            (status, answer.to_string().replace(id, "<id>"))
        });
        assert_eq!(answers[0].0, 404, "{method} {path}");
        assert!(answers[0].1.contains("project_not_found"), "{answers:?}");
        assert_eq!(answers[0], answers[1], "{method} {path}");
    }
    let (_, projects) = f.request("GET", "/projects", None);
    let ids: Vec<_> = projects
        .as_array()
        .unwrap()
        .iter()
        .map(|p| &p["id"])
        .collect();
    assert_eq!(ids, ["work"]);
    f.attach("hidden")
        .failure()
        .stderr(predicate::str::contains("no such project is served here"));
}

#[test]
fn projects_added_and_removed_follow_the_filter_without_a_restart() {
    let f = Fixture::new("markdown");
    add_local(
        &f.studio(),
        "later",
        "markdown",
        &f.dir.path().join("later"),
    );
    assert!(f.remote_for("later").scan(None).is_ok());
    ok(&f.studio(), &["project", "rm", "work"]);
    assert!(matches!(f.remote().scan(None), Err(BackendError::NotFound)));

    let filtered = Fixture::new("markdown");
    let filter = cadet_registry::ProjectFilter::parse(
        Some(&["work".into(), "*-team".into()]),
        Some(&["sec-team".into()]),
    )
    .unwrap();
    let storage = Arc::new(ConfiguredStorage::open_with_filter(filtered.studio(), filter).unwrap());
    let server = Server::start(storage);
    let client = |id: &str| RemoteBackend::new(&server.url, id, TOKEN).unwrap();

    add_local(
        &filtered.studio(),
        "new-team",
        "markdown",
        &filtered.dir.path().join("new-team"),
    );
    add_local(
        &filtered.studio(),
        "sec-team",
        "markdown",
        &filtered.dir.path().join("sec-team"),
    );
    add_local(
        &filtered.studio(),
        "other",
        "markdown",
        &filtered.dir.path().join("other"),
    );

    assert!(client("new-team").scan(None).is_ok());
    assert!(matches!(
        client("sec-team").scan(None),
        Err(BackendError::NotFound)
    ));
    assert!(matches!(
        client("other").scan(None),
        Err(BackendError::NotFound)
    ));

    ok(&filtered.studio(), &["project", "rm", "new-team"]);
    assert!(matches!(
        client("new-team").scan(None),
        Err(BackendError::NotFound)
    ));
}

#[test]
fn only_local_projects_can_be_selected() {
    let f = Fixture::new("markdown");
    let select = |ids: &[&str]| {
        let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
        ConfiguredStorage::open(f.mac(), Some(&ids)).err().unwrap()
    };
    assert!(select(&["work"]).contains("it is a remote project"));
    assert!(select(&["absent"]).contains("no such project"));
    let everything = ConfiguredStorage::open(f.mac(), None).unwrap();
    assert_eq!(everything.served().count(), 0);
}

#[test]
fn project_management_stays_on_the_machine_that_stores_it() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "waiting"]);
        ok(&f.studio(), &["mv", "WOR-1", "doing"]);
        let config = std::fs::read_to_string(f.config_path()).unwrap();
        let before = revision(&f.fetch("WOR-1"));
        for args in [
            &["project", "state", "add", "extra", "work"][..],
            &["project", "state", "rename", "doing", "later", "work"],
            &[
                "project",
                "state",
                "rm",
                "doing",
                "work",
                "--move-to",
                "done",
            ],
            &["doctor", "repair-state", "doing", "done"],
        ] {
            cadet(&f.mac())
                .args(args)
                .assert()
                .failure()
                .stderr(predicate::str::contains("machine"));
        }
        assert_eq!(std::fs::read_to_string(f.config_path()).unwrap(), config);
        assert_eq!(revision(&f.fetch("WOR-1")), before);

        refused(
            &f.mac(),
            &[
                "project",
                "add",
                "typo",
                "--backend",
                "remote",
                "--url",
                &f.server.url,
                "--token",
                TOKEN,
            ],
            "no such project is served here",
        );
        assert!(!ok(&f.mac(), &["project"]).contains("typo"));
    }
}

#[test]
fn a_client_that_does_not_name_its_operation_can_read_and_add_but_not_change() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "existing"]);
        let path = format!("/projects/work/tasks/{}", f.uid("WOR-1").as_str());
        let (status, read) = f.request("GET", &path, None);
        assert_eq!(status, 200);
        let mut change = read["task"].clone();
        change["state"] = json!("doing");
        change["fields"]["owner"] = json!({ "kind": "str", "value": "old client" });
        let body = json!({ "task": change, "expected_revision": read["revision"] });
        let (status, answer) = f.request("PUT", &path, Some(&body));
        assert_eq!(status, 409);
        assert!(
            answer["message"]
                .as_str()
                .unwrap()
                .contains("upgrade cadet")
        );
        assert_eq!(f.fetch("WOR-1").state, "todo");

        let (_, next) = f.request(
            "POST",
            "/projects/work/next-key",
            Some(&json!({"prefix": "WOR"})),
        );
        let uid = TaskUid::generate();
        let mut added = read["task"].clone();
        added["uid"] = json!(uid.as_str());
        added["key"] = json!(format!("WOR-{}", next["number"]));
        let body = json!({ "task": added, "expected_revision": null });
        let path = format!("/projects/work/tasks/{}", uid.as_str());
        assert_eq!(f.request("PUT", &path, Some(&body)).0, 200);
        assert_eq!(f.request("PUT", &path, Some(&body)).0, 200);
        assert_eq!(listed(&f.remote()).len(), 2);
    }
}

#[test]
fn a_new_task_needs_a_number_reserved_for_it() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "one"]);
        ok(&f.studio(), &["add", "two"]);
        ok(&f.studio(), &["add", "three"]);
        let template = f.fetch("WOR-1");
        ok(&f.studio(), &["rm", "WOR-2"]);
        let remote = f.remote();
        let create = |number| {
            let task = Task {
                uid: TaskUid::generate(),
                key: TaskKey::new("WOR", number),
                ..template.clone()
            };
            remote.put(task, None, PutOptions::default())
        };
        for number in [2, 3, 9] {
            assert!(matches!(create(number), Err(BackendError::Refused(_))));
        }
        let reserved = remote.allocate_key_number("WOR".into()).unwrap().unwrap();
        assert_eq!(reserved, 4);
        assert!(ok(&f.studio(), &["add", "local"]).starts_with("WOR-5"));
        create(reserved).unwrap();
        assert!(matches!(create(reserved), Err(BackendError::Refused(_))));
        assert!(matches!(
            remote.allocate_key_number("ELSE".into()),
            Err(BackendError::Refused(_))
        ));
    }
}

#[test]
fn a_missing_store_is_reported_and_not_created() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        let aside = f.dir.path().join("aside");
        std::fs::rename(f.store(), &aside).unwrap();

        assert_eq!(f.request("GET", "/projects", None), (200, json!([])));
        let (status, answer) = f.request("GET", "/projects/work/scan", None);
        assert_eq!(status, 503);
        let answer = answer.to_string();
        assert!(!answer.contains(f.dir.path().to_str().unwrap()), "{answer}");
        assert!(!f.store().exists());
    }
}

#[test]
fn a_busy_project_answers_unavailable_without_blocking_others() {
    let f = Fixture::new("markdown");
    let _held = cadet_registry::lock_project(&f.studio(), "work", |_| {}).unwrap();
    assert!(matches!(
        f.remote().scan(None),
        Err(BackendError::ProjectUnavailable(message)) if message.contains("busy")
    ));
}

#[test]
fn a_claim_warns_when_the_server_cannot_recheck_prerequisites() {
    let claim = |home: &Path| {
        ok(home, &["add", "first"]);
        ok(home, &["add", "second"]);
        ok(home, &["depends", "add", "WOR-2", "WOR-1"]);
        ok(home, &["done", "WOR-1"]);
        let shown: Value = serde_json::from_str(&ok(home, &["show", "WOR-2", "--json"])).unwrap();
        let uid = shown["task"]["uid"].as_str().unwrap().to_string();
        let out = cadet(home)
            .args(["claim", "WOR-2", "--uid", &uid, "--owner", "me"])
            .args(["--from", "todo", "--to", "doing"])
            .assert()
            .success();
        String::from_utf8(out.get_output().stderr.clone()).unwrap()
    };
    let f = Fixture::new("local-db");
    assert_eq!(claim(&f.mac()), "");

    let standalone = Server::start(Arc::new(SqliteStorage::open_in_memory(60).unwrap()));
    let home = tempfile::tempdir().unwrap();
    cadet(home.path())
        .args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--prefix",
            "WOR",
        ])
        .args(["--url", &standalone.url, "--token", TOKEN])
        .assert()
        .success();
    let remote = RemoteBackend::new(&standalone.url, "work", TOKEN).unwrap();
    let (toml, version) = remote.load_project_toml().unwrap();
    let toml = format!("{toml}\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n");
    remote.save_project_toml(&toml, Some(version)).unwrap();
    assert!(claim(home.path()).contains("does not recheck prerequisites"));
}

#[test]
fn health_follows_the_registry() {
    let f = Fixture::new("markdown");
    let storage = ConfiguredStorage::open(f.studio(), None).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    assert!(rt.block_on(storage.health_check()).is_ok());
    std::fs::remove_file(f.studio().join("config.toml")).unwrap();
    assert!(matches!(
        rt.block_on(storage.health_check()),
        Err(StorageError::Unavailable(_))
    ));
}

fn note_with_unreadable_values(f: &Fixture) -> (PathBuf, String) {
    ok(&f.studio(), &["add", "note"]);
    let file = f.store().join("note.md");
    let text = std::fs::read_to_string(&file).unwrap().replace(
        "priority: normal\n",
        "priority: High\ntags:\n- home\n- work\n",
    );
    let created = text.lines().find(|l| l.starts_with("created: ")).unwrap();
    let text = text.replace(created, "created: 2026-12-01");
    std::fs::write(&file, &text).unwrap();
    (file, text)
}

fn without_updated(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| !line.starts_with("updated: "))
        .collect()
}

#[test]
fn a_remote_write_changes_only_what_it_was_asked_to_change() {
    let f = Fixture::new("markdown");
    let (file, text) = note_with_unreadable_values(&f);
    ok(&f.mac(), &["mv", "WOR-1", "doing"]);
    let moved = std::fs::read_to_string(&file).unwrap();
    let expected = text.replace("state: todo", "state: doing");
    assert_eq!(without_updated(&moved), without_updated(&expected));

    ok(&f.mac(), &["set", "WOR-1", "priority=normal"]);
    let set = std::fs::read_to_string(&file).unwrap();
    let expected = expected.replace("priority: High", "priority: normal");
    assert_eq!(without_updated(&set), without_updated(&expected));
}

#[test]
fn a_client_that_cannot_say_it_sets_a_priority_leaves_an_unreadable_one() {
    let f = Fixture::new("markdown");
    let (file, text) = note_with_unreadable_values(&f);
    let read = f.fetch("WOR-1");
    let mut next = cadet_remote_protocol::TaskDto::from_task_legacy(&read).unwrap();
    next.state = "doing".into();
    let sent = json!({
        "task": next,
        "expected_revision": revision(&read).as_str(),
        "operation": "edit",
    });
    let answer = ureq::put(format!(
        "{}/v1/projects/work/tasks/{}",
        f.server.url,
        read.uid.as_str()
    ))
    .header("Authorization", format!("Bearer {TOKEN}"))
    .send_json(sent)
    .unwrap();
    assert_eq!(answer.status(), 200);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        text.replace("state: todo", "state: doing")
    );
}

#[test]
fn a_remote_removal_the_index_missed_is_caught_up_by_the_next_command() {
    for backend in BACKENDS {
        let f = Fixture::new(backend);
        ok(&f.studio(), &["add", "one"]);
        ok(&f.studio(), &["add", "two"]);
        ok(&f.mac(), &["ls"]);
        let index = rusqlite::Connection::open(f.mac().join("index.db")).unwrap();
        index
            .execute_batch(
                "CREATE TRIGGER stuck BEFORE DELETE ON entries
                 BEGIN SELECT RAISE(ABORT, 'stuck'); END",
            )
            .unwrap();
        cadet(&f.mac())
            .args(["rm", "WOR-1"])
            .assert()
            .success()
            .stdout("WOR-1 removed\n")
            .stderr(predicate::str::contains(
                "WOR-1 was removed, but the task list could not be updated",
            ));
        index.execute_batch("DROP TRIGGER stuck").unwrap();

        let listed = ok(&f.mac(), &["ls"]);
        assert!(
            listed.contains("two") && !listed.contains("one"),
            "{listed}"
        );
        let state = ok(&f.mac(), &["doctor"]);
        assert!(state.contains("pending deletions: 0"), "{state}");
    }
}

#[test]
fn a_field_named_in_a_command_is_written_whatever_the_file_holds() {
    let f = Fixture::new("markdown");
    ok(&f.studio(), &["add", "note"]);
    let file = f.store().join("note.md");
    let clean = std::fs::read_to_string(&file).unwrap();
    for home in [f.studio(), f.mac()] {
        for (unreadable, args, written) in [
            ("tags: {a: 1}\n", "tags=", ""),
            ("owner:\n  - a\n", "owner=", ""),
            ("title: |\n  one\n", "title=|", "title: \"|\"\n"),
        ] {
            let base = match unreadable.starts_with("title") {
                true => clean.replace("title: \"note\"\n", ""),
                false => clean.clone(),
            };
            std::fs::write(
                &file,
                base.replace("state: ", &format!("{unreadable}state: ")),
            )
            .unwrap();
            ok(&home, &["set", "WOR-1", args]);
            let text = std::fs::read_to_string(&file).unwrap();
            let expected = base.replace("state: ", &format!("{written}state: "));
            assert_eq!(without_updated(&text), without_updated(&expected), "{args}");
        }
    }
}

#[test]
fn a_client_can_only_name_fields_that_a_command_can_set() {
    let f = Fixture::new("markdown");
    ok(&f.studio(), &["add", "note"]);
    let file = f.store().join("note.md");
    let text = std::fs::read_to_string(&file)
        .unwrap()
        .replace("state: ", "mine: kept\nstate: ");
    let text: String = text
        .split_inclusive('\n')
        .map(|line| match line.split_once(": ") {
            Some((key @ ("created" | "updated"), _)) => format!("{key}: someday\n"),
            Some((key @ ("uid" | "key"), value)) => format!("{key}:   {value}"),
            _ => line.to_string(),
        })
        .collect();
    std::fs::write(&file, &text).unwrap();
    let read = f.fetch("WOR-1");
    let options = PutOptions {
        set: ["mine", "uid", "key", "created", "updated", "tags"]
            .map(String::from)
            .into(),
        ..Default::default()
    };
    f.remote()
        .put(read.clone(), Some(revision(&read)), options)
        .unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
}

#[test]
fn a_client_hears_that_the_server_could_not_record_its_write() {
    let f = Fixture::new("markdown");
    for title in ["one", "two"] {
        ok(&f.studio(), &["add", title]);
    }
    // Stops the branch from moving to the new commit.
    let lock = f.studio().join("repos/work.git/refs/heads/main.lock");
    for args in [
        &["set", "WOR-1", "body=changed"][..],
        &["add", "three"],
        &["rm", "WOR-2"],
    ] {
        std::fs::write(&lock, "").unwrap();
        cadet(&f.mac())
            .args(args)
            .assert()
            .success()
            .stderr(predicate::str::contains("the server could not record it"));
        std::fs::remove_file(&lock).unwrap();
        refused(&f.studio(), &["undo"], "was not recorded");
    }
    cadet(&f.mac())
        .args(["set", "WOR-1", "body=again"])
        .assert()
        .success()
        .stderr("");
    undo(&f.studio(), &[]);
    let one = std::fs::read_to_string(f.store().join("one.md")).unwrap();
    assert!(one.contains("changed"), "{one}");
}

#[test]
fn write_whose_client_left_while_waiting_for_lock_is_not_started() {
    use std::io::Write;
    let f = Fixture::new("markdown");
    ok(&f.studio(), &["add", "stay untouched"]);
    let before = f.fetch("WOR-1");
    let rev = revision(&before);
    let addr = f.server.url.strip_prefix("http://").unwrap().to_string();

    let lock = cadet_registry::lock_project(&f.studio(), "work", |_| {}).unwrap();
    let mut put_task = before.clone();
    put_task.title = "should never land".into();
    let put_body = serde_json::to_vec(&cadet_remote_protocol::PutTaskRequest {
        task: cadet_remote_protocol::TaskDto::from_task_legacy(&put_task).unwrap(),
        expected_revision: Some(rev.as_str().to_string()),
        operation: Some(cadet_remote_protocol::WriteOperationDto::from(
            WriteOperation::Edit,
        )),
        normalize_due_spelling: false,
        set: std::collections::BTreeSet::from(["title".to_string()]),
        transfer_from: None,
        parent_aware: true,
        allow_open_sub_tasks: false,
    })
    .unwrap();
    let put_req = format!(
        "PUT /v1/projects/work/tasks/{} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        before.uid.as_str(),
        put_body.len()
    );
    let mut put_stream = std::net::TcpStream::connect(&addr).unwrap();
    put_stream.write_all(put_req.as_bytes()).unwrap();
    put_stream.write_all(&put_body).unwrap();
    put_stream.flush().unwrap();

    let del_req = format!(
        "DELETE /v1/projects/work/tasks/{}?expected_revision={} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n",
        before.uid.as_str(),
        rev.as_str()
    );
    let mut del_stream = std::net::TcpStream::connect(&addr).unwrap();
    del_stream.write_all(del_req.as_bytes()).unwrap();
    del_stream.flush().unwrap();

    std::thread::sleep(std::time::Duration::from_millis(200));
    drop(put_stream);
    drop(del_stream);
    std::thread::sleep(std::time::Duration::from_millis(200));
    drop(lock);

    std::thread::sleep(std::time::Duration::from_millis(300));
    let after = f.fetch("WOR-1");
    assert_eq!(after.title, "stay untouched");
    assert_eq!(revision(&after), rev);
}

#[test]
fn unserved_project_dependency_hides_details_on_list_and_blocks_claim_on_server() {
    let dir = tempfile::tempdir().unwrap();
    let server_home = dir.path().join("server");
    let client_home = dir.path().join("client");
    let served_dir = dir.path().join("served");
    let unserved_dir = dir.path().join("unserved");

    ok(
        &server_home,
        &[
            "project",
            "add",
            "served",
            "--backend",
            "markdown",
            "--path",
            served_dir.to_str().unwrap(),
            "--prefix",
            "SRV",
        ],
    );
    ok(
        &server_home,
        &[
            "project",
            "add",
            "unserved",
            "--backend",
            "markdown",
            "--path",
            unserved_dir.to_str().unwrap(),
            "--prefix",
            "UNS",
        ],
    );
    for p in [&served_dir, &unserved_dir] {
        let cfg_p = p.join("project.toml");
        let mut cfg = std::fs::read_to_string(&cfg_p).unwrap();
        cfg.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n");
        std::fs::write(&cfg_p, cfg).unwrap();
    }

    ok(
        &server_home,
        &["--project", "unserved", "add", "Secret unserved title"],
    );
    ok(&server_home, &["--project", "served", "add", "Served task"]);
    ok(
        &server_home,
        &["--project", "served", "depends", "add", "SRV-1", "UNS-1"],
    );

    let storage =
        ConfiguredStorage::open(server_home.clone(), Some(&["served".to_string()])).unwrap();
    let server = Server::start(Arc::new(storage));

    ok(
        &client_home,
        &[
            "project",
            "add",
            "served",
            "--backend",
            "remote",
            "--url",
            &server.url,
            "--token",
            TOKEN,
        ],
    );

    let shown = ok(
        &client_home,
        &["--project", "served", "show", "SRV-1", "--json"],
    );
    let val: Value = serde_json::from_str(&shown).unwrap();
    let wait = &val["task"]["waits"][0];
    assert!(wait["reason"].as_str().is_some());
    assert!(wait["key"].is_null());
    assert!(wait["title"].is_null());
    assert!(wait["state"].is_null());
    assert!(wait["project"].is_null());

    let uid = val["task"]["uid"].as_str().unwrap();
    let claim_out = cadet(&client_home)
        .args([
            "--project",
            "served",
            "claim",
            "SRV-1",
            "--uid",
            uid,
            "--owner",
            "bob",
            "--from",
            "todo",
            "--to",
            "doing",
        ])
        .output()
        .unwrap();
    assert!(!claim_out.status.success());
    let err = String::from_utf8_lossy(&claim_out.stderr);
    assert!(err.contains("unfinished"), "{err}");
    assert!(!err.contains("unserved"), "{err}");
    assert!(!err.contains("UNS-1"), "{err}");
    assert!(!err.contains("Secret unserved title"), "{err}");

    ok(
        &server_home,
        &["--project", "unserved", "mv", "UNS-1", "done"],
    );
    ok(
        &client_home,
        &[
            "--project",
            "served",
            "claim",
            "SRV-1",
            "--uid",
            uid,
            "--owner",
            "bob",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
    );
}

#[test]
fn delete_refused_for_unserved_dependent_without_leaking_details() {
    let server_home_dir = tempfile::TempDir::new().unwrap();
    let client_home_dir = tempfile::TempDir::new().unwrap();
    let server_home = server_home_dir.path().to_path_buf();
    let client_home = client_home_dir.path().to_path_buf();
    let served_dir = server_home.join("served-md");
    let unserved_dir = server_home.join("unserved-md");

    ok(
        &server_home,
        &[
            "project",
            "add",
            "served",
            "--backend",
            "markdown",
            "--path",
            served_dir.to_str().unwrap(),
            "--prefix",
            "SRV",
        ],
    );
    ok(
        &server_home,
        &[
            "project",
            "add",
            "unserved",
            "--backend",
            "markdown",
            "--path",
            unserved_dir.to_str().unwrap(),
            "--prefix",
            "UNS",
        ],
    );
    ok(
        &server_home,
        &["--project", "served", "add", "Served prerequisite"],
    );
    ok(
        &server_home,
        &["--project", "unserved", "add", "Secret unserved dependent"],
    );
    ok(
        &server_home,
        &["--project", "unserved", "depends", "add", "UNS-1", "SRV-1"],
    );

    let storage =
        ConfiguredStorage::open(server_home.clone(), Some(&["served".to_string()])).unwrap();
    let server = Server::start(Arc::new(storage));

    ok(
        &client_home,
        &[
            "project",
            "add",
            "served",
            "--backend",
            "remote",
            "--url",
            &server.url,
            "--token",
            TOKEN,
        ],
    );

    let out = cadet(&client_home)
        .args(["--project", "served", "rm", "SRV-1"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("cannot delete SRV-1"), "{err}");
    assert!(!err.contains("unserved"), "{err}");
    assert!(!err.contains("UNS-1"), "{err}");
}

#[test]
fn claim_passes_through_when_served_prereq_waits_for_unserved_prereq() {
    let server_home_dir = tempfile::TempDir::new().unwrap();
    let client_home_dir = tempfile::TempDir::new().unwrap();
    let server_home = server_home_dir.path().to_path_buf();
    let client_home = client_home_dir.path().to_path_buf();
    let served_dir = server_home.join("served-md");
    let unserved_dir = server_home.join("unserved-md");

    ok(
        &server_home,
        &[
            "project",
            "add",
            "served",
            "--backend",
            "markdown",
            "--path",
            served_dir.to_str().unwrap(),
            "--prefix",
            "SRV",
        ],
    );
    ok(
        &server_home,
        &[
            "project",
            "add",
            "unserved",
            "--backend",
            "markdown",
            "--path",
            unserved_dir.to_str().unwrap(),
            "--prefix",
            "UNS",
        ],
    );
    let cfg_p = served_dir.join("project.toml");
    let mut cfg = std::fs::read_to_string(&cfg_p).unwrap();
    cfg.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n");
    std::fs::write(&cfg_p, cfg).unwrap();

    ok(
        &server_home,
        &["--project", "unserved", "add", "Unserved prereq"],
    );
    ok(
        &server_home,
        &["--project", "served", "add", "Served middle"],
    );
    ok(&server_home, &["--project", "served", "add", "Served leaf"]);
    ok(
        &server_home,
        &["--project", "served", "depends", "add", "SRV-1", "UNS-1"],
    );
    ok(
        &server_home,
        &["--project", "served", "depends", "add", "SRV-2", "SRV-1"],
    );
    ok(
        &server_home,
        &["--project", "served", "mv", "SRV-1", "done"],
    );
    ok(
        &server_home,
        &["--project", "unserved", "mv", "UNS-1", "done"],
    );

    let storage =
        ConfiguredStorage::open(server_home.clone(), Some(&["served".to_string()])).unwrap();
    let server = Server::start(Arc::new(storage));

    ok(
        &client_home,
        &[
            "project",
            "add",
            "served",
            "--backend",
            "remote",
            "--url",
            &server.url,
            "--token",
            TOKEN,
        ],
    );

    let shown = ok(
        &client_home,
        &["--project", "served", "show", "SRV-2", "--json"],
    );
    let uid = serde_json::from_str::<Value>(&shown).unwrap()["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();

    ok(
        &client_home,
        &[
            "--project",
            "served",
            "claim",
            "SRV-2",
            "--uid",
            &uid,
            "--owner",
            "bob",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
    );
}

#[test]
fn configured_server_allows_edits_on_odd_bad_and_missing_required_fields() {
    let f = Fixture::new("markdown");
    f.edit_config(|toml| {
        format!(
            "{toml}\n\
[[fields]]\nname = \"estimate\"\ntype = \"int\"\n\
[[fields]]\nname = \"size\"\ntype = \"enum\"\nvalues = [\"s\", \"m\", \"l\"]\n\
[[fields]]\nname = \"flag\"\ntype = \"bool\"\n\
[[fields]]\nname = \"score\"\ntype = \"float\"\n\
[[fields]]\nname = \"note\"\ntype = \"str\"\n\
[[fields]]\nname = \"req\"\ntype = \"str\"\nrequired = true\n"
        )
    });

    ok(&f.studio(), &["add", "prereq", "--set", "req=ok"]);
    ok(&f.studio(), &["mv", "WOR-1", "done"]);
    ok(&f.studio(), &["add", "target", "--set", "req=ok"]);

    let path = f.store().join("target.md");
    let raw = std::fs::read_to_string(&path).unwrap();
    let odd_lines = "estimate: 3h\n\
size: xxl\n\
flag: True # reviewed\n\
score: null # unset\n\
note:\n";
    let edited = raw
        .replace("req: \"ok\"\n", "")
        .replace("state: todo\n", &format!("state: todo\n{odd_lines}"));
    std::fs::write(&path, &edited).unwrap();

    let uid = f.uid("WOR-2");
    let uid_str = uid.as_str().to_string();

    ok(
        &f.mac(),
        &[
            "claim", "WOR-2", "--uid", &uid_str, "--owner", "bob", "--from", "todo", "--to",
            "doing",
        ],
    );
    ok(
        &f.mac(),
        &[
            "release", "WOR-2", "--uid", &uid_str, "--owner", "bob", "--from", "doing", "--to",
            "todo",
        ],
    );
    ok(&f.mac(), &["mv", "WOR-2", "doing"]);
    ok(&f.mac(), &["depends", "add", "WOR-2", "WOR-1"]);
    ok(&f.mac(), &["depends", "remove", "WOR-2", "WOR-1"]);
    ok(&f.mac(), &["set", "WOR-2", "priority=high"]);

    cadet(&f.mac())
        .args(["set", "WOR-2", "estimate=4h"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("estimate").and(predicate::str::contains("4h")));

    ok(&f.mac(), &["set", "WOR-2", "estimate=5"]);
    ok(&f.mac(), &["set", "WOR-2", "req=filled"]);
    cadet(&f.mac())
        .args(["set", "WOR-2", "req="])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("req"));

    ok(&f.mac(), &["done", "WOR-2"]);

    let disk = std::fs::read_to_string(&path).unwrap();
    assert!(disk.contains("state: done\n"), "{disk}");
    assert!(disk.contains("req: \"filled\"\n"), "{disk}");
    assert!(disk.contains("estimate: 5\n"), "{disk}");
    assert!(disk.contains("size: xxl\n"), "{disk}");
    assert!(disk.contains("flag: True # reviewed\n"), "{disk}");
    assert!(disk.contains("score: null # unset\n"), "{disk}");
    assert!(disk.contains("note:\n"), "{disk}");
}

#[test]
fn configured_server_lists_healthy_projects_when_one_has_a_bad_due_default() {
    let dir = tempfile::tempdir().unwrap();
    let studio = dir.path().join("studio");
    add_local(&studio, "good", "markdown", &dir.path().join("good"));
    add_local(&studio, "broken", "markdown", &dir.path().join("broken"));
    let broken_cfg = dir.path().join("broken").join("project.toml");
    let raw = std::fs::read_to_string(&broken_cfg).unwrap();
    std::fs::write(&broken_cfg, format!("{raw}\n[defaults]\ndue = \"10é\"\n")).unwrap();

    let storage = ConfiguredStorage::open(studio, None).unwrap();
    let server = Server::start(Arc::new(storage));
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let req = ureq::http::Request::builder()
        .method("GET")
        .uri(format!("{}/v1/projects", server.url))
        .header("Authorization", format!("Bearer {TOKEN}"))
        .body("")
        .unwrap();
    let mut resp = agent.run(req).unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body: Value = serde_json::from_str(&resp.body_mut().read_to_string().unwrap()).unwrap();
    let list = body.as_array().unwrap();
    assert_eq!(list.len(), 1, "{body}");
    assert_eq!(list[0]["id"], "good");
}

const REQUIRED_SIZE: &str = "\n[[fields]]\nname = \"size\"\ntype = \"enum\"\nvalues = [\"s\", \"m\"]\nrequired = true\ndefault = \"m\"\n";

#[test]
fn a_new_task_stores_the_default_of_a_required_field_and_existing_tasks_keep_their_text() {
    let f = Fixture::new("markdown");
    ok(&f.studio(), &["add", "before"]);
    f.edit_config(|toml| format!("{toml}{REQUIRED_SIZE}"));
    let text = |slug: &str| std::fs::read_to_string(f.store().join(slug)).unwrap();

    ok(&f.studio(), &["add", "here"]);
    ok(&f.mac(), &["add", "there"]);
    ok(&f.mac(), &["add", "chosen", "--set", "size=s"]);
    ok(&f.mac(), &["set", "WOR-1", "priority=high"]);

    assert!(
        text("here.md").contains("size: \"m\"\n"),
        "{}",
        text("here.md")
    );
    assert!(
        text("there.md").contains("size: \"m\"\n"),
        "{}",
        text("there.md")
    );
    assert!(
        text("chosen.md").contains("size: \"s\"\n"),
        "{}",
        text("chosen.md")
    );
    assert!(!text("before.md").contains("size"), "{}", text("before.md"));
}

#[test]
fn a_transfer_without_the_required_field_is_refused_although_it_has_a_default() {
    let f = Fixture::new("markdown");
    f.edit_config(|toml| format!("{toml}{REQUIRED_SIZE}"));
    for home in [f.studio(), f.mac()] {
        let store = home.join("notes-store");
        add_local(&home, "notes", "markdown", &store);
        ok(&home, &["--project", "notes", "add", "moving"]);
        cadet(&home)
            .args(["--project", "notes", "transfer", "NOT-1", "--to", "work"])
            .assert()
            .failure()
            .stdout(predicate::str::contains("missing required field `size`"));
        assert!(store.join("moving.md").exists());
    }
}

#[test]
fn the_server_fills_field_defaults_for_a_plain_create_but_not_for_a_transfer() {
    let f = Fixture::new("markdown");
    f.edit_config(|toml| format!("{toml}{REQUIRED_SIZE}"));

    let (path, body) = create_without_fields(&f, "plain", None);
    let first = f.request("PUT", &path, Some(&body));
    assert_eq!(first.0, 200, "{}", first.1);
    let stored = std::fs::read_to_string(f.store().join("plain.md")).unwrap();
    assert!(stored.contains("size: \"m\"\n"), "{stored}");

    let (path, body) = create_without_fields(&f, "moved", Some("laptop/LAP-1"));
    let (status, answer) = f.request("PUT", &path, Some(&body));
    assert_eq!(status, 400, "{answer}");
    assert!(answer.to_string().contains("size"), "{answer}");
    assert!(!f.store().join("moved.md").exists());
}

#[test]
fn a_repeated_create_is_recognised_after_the_server_filled_a_default() {
    let f = Fixture::new("markdown");
    f.edit_config(|toml| format!("{toml}{REQUIRED_SIZE}"));
    let (path, body) = create_without_fields(&f, "plain", None);

    let first = f.request("PUT", &path, Some(&body));
    let second = f.request("PUT", &path, Some(&body));

    assert_eq!(first.0, 200, "{}", first.1);
    assert_eq!(second.0, 200, "{}", second.1);
    assert_eq!(second.1["revision"], first.1["revision"]);
}

#[test]
fn an_adopted_note_gets_no_field_default() {
    let f = Fixture::new("markdown");
    f.edit_config(|toml| format!("{toml}{REQUIRED_SIZE}"));
    let note = f.store().join("note.md");
    std::fs::write(&note, "---\nstate: todo\ntitle: By hand\n---\n").unwrap();

    ok(&f.studio(), &["adopt"]);

    let text = std::fs::read_to_string(&note).unwrap();
    assert!(text.contains("uid:"), "{text}");
    assert!(!text.contains("size"), "{text}");
}

fn create_without_fields(f: &Fixture, title: &str, transfer_from: Option<&str>) -> (String, Value) {
    let (_, reserved) = f.request(
        "POST",
        "/projects/work/next-key",
        Some(&serde_json::json!({ "prefix": "WOR" })),
    );
    let uid = TaskUid::generate();
    let body = serde_json::json!({
        "task": {
            "uid": uid.as_str(),
            "key": format!("WOR-{}", reserved["number"]),
            "title": title,
            "state": "todo",
            "created": "2026-01-02T03:04:05Z",
            "updated": "2026-01-02T03:04:05Z",
            "due": null,
            "priority": "normal",
            "tags": [],
            "renumbered_from": null,
            "possible_duplicate_of": null,
            "depends_on": [],
            "fields": {},
            "body": ""
        },
        "expected_revision": null,
        "transfer_from": transfer_from
    });
    (format!("/projects/work/tasks/{}", uid.as_str()), body)
}
