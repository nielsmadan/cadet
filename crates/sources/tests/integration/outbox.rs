use cadet_app::outbox::{
    ChangeId, EditOperation, EditOptions, Outbox, OutboxProject, ProblemResolution, SyncStep,
    TaskChange,
};
use cadet_backend_local_db::{LocalDbBackend, Place};
use cadet_core::{Backend, FieldValue, Priority, PutOptions, Task, TaskKey, TaskUid, revision};
use cadet_registry::{BackendKind, CadetSource, Project, ProjectRename, Registry};
use cadet_server::auth::{ActorKind, AuthRegistry, IdentitiesPolicy, IdentityRule};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_sources::{ProjectNames, RemoteBackend, credentials, outbox};
use jiff::Timestamp;
use socket2::SockRef;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const TOKEN: &str = "synthetic-outbox-token";
const SOURCE: &str = "example";
const DEADLINE: Duration = Duration::from_secs(8);
const MAX_REQUEST_BODY: usize = 32 * 1024;

struct Server {
    address: SocketAddr,
    projects: Mutex<BTreeMap<String, RemoteBackend>>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Server {
    fn start(home: &Path) -> Self {
        Self::start_with_auth(home, AuthRegistry::from_legacy_raw(TOKEN.into()))
    }

    fn start_with_auth(home: &Path, auth: AuthRegistry) -> Self {
        let storage = ConfiguredStorage::open(home.to_path_buf(), None).unwrap();
        let router = build_router(AppState::with_auth(
            Arc::new(storage),
            auth,
            MAX_REQUEST_BODY,
        ));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (stop, closed) = oneshot::channel();
        let worker = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    axum::serve(listener, router)
                        .with_graceful_shutdown(async {
                            let _ = closed.await;
                        })
                        .await
                        .unwrap();
                });
        });
        Self {
            address,
            projects: Mutex::default(),
            stop: Some(stop),
            worker: Some(worker),
        }
    }

    fn project(&self, id: &str) -> RemoteBackend {
        self.projects
            .lock()
            .unwrap()
            .entry(id.into())
            .or_insert_with(|| {
                RemoteBackend::new(format!("http://{}", self.address), id, TOKEN).unwrap()
            })
            .clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.projects.get_mut().unwrap().clear();
        let _ = self.stop.take().unwrap().send(());
        self.worker.take().unwrap().join().unwrap();
    }
}

struct Gate {
    method: &'static str,
    path_suffix: String,
    after_reply: bool,
    reached: mpsc::Sender<()>,
    proceed: mpsc::Receiver<bool>,
}

struct GatewayState {
    server: Option<SocketAddr>,
    writes: Vec<String>,
    scans: usize,
    requests: usize,
    lose: Option<&'static str>,
    busy: bool,
    busy_delete: bool,
    fail_reply: bool,
    reset_put: Option<TaskUid>,
    resets: usize,
    warn_unrecorded: bool,
    gate: Option<Gate>,
    stop: bool,
}

struct Gateway {
    address: SocketAddr,
    state: Arc<Mutex<GatewayState>>,
    worker: Option<JoinHandle<()>>,
}

impl Gateway {
    fn new() -> Self {
        Self::listen(TcpListener::bind("127.0.0.1:0").unwrap())
    }

    fn listen(listener: TcpListener) -> Self {
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(GatewayState {
            server: None,
            writes: Vec::new(),
            scans: 0,
            requests: 0,
            lose: None,
            busy: false,
            busy_delete: false,
            fail_reply: false,
            reset_put: None,
            resets: 0,
            warn_unrecorded: false,
            gate: None,
            stop: false,
        }));
        let shared = state.clone();
        let worker = thread::spawn(move || {
            let mut connections = Vec::new();
            let upstream = Arc::new(Mutex::new(Vec::new()));
            while !shared.lock().unwrap().stop {
                match listener.accept() {
                    Ok((socket, _)) => {
                        let state = shared.clone();
                        let upstream = upstream.clone();
                        connections.push(thread::spawn(move || relay(socket, &state, &upstream)));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::park_timeout(Duration::from_millis(2));
                    }
                    Err(err) => panic!("test gateway could not accept: {err}"),
                }
            }
            drop(listener);
            for connection in connections {
                connection.join().unwrap();
            }
        });
        Self {
            address,
            state,
            worker: Some(worker),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn route(&self, server: &Server) {
        self.state.lock().unwrap().server = Some(server.address);
    }

    fn writes(&self) -> Vec<String> {
        self.state.lock().unwrap().writes.clone()
    }

    fn lose_answer(&self, method: &'static str) {
        self.state.lock().unwrap().lose = Some(method);
    }

    fn stop_listening(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stop = true;
        self.worker.as_ref().unwrap().thread().unpark();
    }

    fn gate(
        &self,
        method: &'static str,
        path_suffix: &str,
        after_reply: bool,
    ) -> (mpsc::Receiver<()>, mpsc::Sender<bool>) {
        let (reached, observed) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        self.state.lock().unwrap().gate = Some(Gate {
            method,
            path_suffix: path_suffix.to_string(),
            after_reply,
            reached,
            proceed,
        });
        (observed, release)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop_listening();
        let worker = self.worker.take().unwrap();
        let joined = worker.join();
        if !thread::panicking() {
            joined.unwrap();
        }
    }
}

fn relay(
    mut socket: TcpStream,
    shared: &Mutex<GatewayState>,
    upstream: &Mutex<Vec<(SocketAddr, BufReader<TcpStream>)>>,
) {
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(DEADLINE)).unwrap();
    socket.set_write_timeout(Some(DEADLINE)).unwrap();
    let mut reader = BufReader::new(&socket);
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or_default() == 0 {
        return;
    }
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap();
    let path = parts.next().unwrap();
    let mut request = first.as_bytes().to_vec();
    let mut len = 0;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) if line == "\r\n" => break,
            Ok(_) => {}
        }
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            len = value.trim().parse::<usize>().unwrap();
        }
        if !lower.starts_with("connection:") {
            request.extend_from_slice(line.as_bytes());
        }
    }
    let oversized = len > MAX_REQUEST_BODY;
    if oversized {
        request.extend_from_slice(b"Connection: close\r\n");
    }
    request.extend_from_slice(b"\r\n");
    let header_len = request.len();
    let mut body = vec![0; len];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    request.extend(body);
    let (address, gate, lose, busy, fail_reply, reset, warn_unrecorded) = {
        let mut state = shared.lock().unwrap();
        state.requests += 1;
        let Some(address) = state.server else { return };
        let gate = if state.gate.as_ref().is_some_and(|gate| {
            gate.method == method && path.split('?').next().unwrap().ends_with(&gate.path_suffix)
        }) {
            state.gate.take()
        } else {
            None
        };
        let lose = state.lose == Some(method);
        if lose {
            state.lose = None;
        }
        let busy = (method == "PUT" && std::mem::take(&mut state.busy))
            || (method == "DELETE" && std::mem::take(&mut state.busy_delete));
        let fail_reply = method == "PUT" && std::mem::take(&mut state.fail_reply);
        let reset = method == "PUT"
            && state
                .reset_put
                .as_ref()
                .is_some_and(|uid| path.ends_with(uid.as_str()));
        if reset {
            state.resets += 1;
        }
        let warn_unrecorded = method == "PUT" && std::mem::take(&mut state.warn_unrecorded);
        (
            address,
            gate,
            lose,
            busy,
            fail_reply,
            reset,
            warn_unrecorded,
        )
    };
    if busy {
        error_response(&mut socket, 503, "the project is busy — try again");
        return;
    }
    if reset {
        SockRef::from(&socket)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        return;
    }
    if let Some(gate) = &gate
        && !gate.after_reply
        && !pass_gate(gate)
    {
        return;
    }
    let pooled = upstream.lock().unwrap().pop();
    let mut server = match pooled {
        Some((previous, server)) if previous == address => server,
        _ => {
            let stream = TcpStream::connect_timeout(&address, DEADLINE)
                .unwrap_or_else(|error| panic!("test server connect for {method} {path}: {error}"));
            stream.set_read_timeout(Some(DEADLINE)).unwrap();
            stream.set_write_timeout(Some(DEADLINE)).unwrap();
            BufReader::new(stream)
        }
    };
    {
        let mut state = shared.lock().unwrap();
        if method != "GET" {
            state.writes.push(format!("{method} {path}"));
        } else if path.split('?').next().unwrap().ends_with("/scan") {
            state.scans += 1;
        }
    }
    // The oversized request's Content-Length is enough to get the server's 413.
    let forwarded = if oversized {
        &request[..header_len]
    } else {
        &request
    };
    server
        .get_mut()
        .write_all(forwarded)
        .unwrap_or_else(|error| panic!("test server write for {method} {path}: {error}"));
    let mut replied = Vec::new();
    let reuse = read_reply(&mut server, &mut replied)
        .unwrap_or_else(|error| panic!("test server reply for {method} {path}: {error}"));
    if reuse && !oversized {
        upstream.lock().unwrap().push((address, server));
        append_header(&mut replied, b"Connection: close\r\n");
    }
    if warn_unrecorded {
        append_header(&mut replied, b"x-cadet-unrecorded: true\r\n");
    }
    if lose || fail_reply {
        assert!(
            replied.starts_with(b"HTTP/1.1 2"),
            "the test must replace an accepted answer"
        );
        if fail_reply {
            error_response(&mut socket, 500, "temporarily unavailable after writing");
        } else {
            shared.lock().unwrap().server = None;
            socket.shutdown(Shutdown::Both).unwrap();
        }
        return;
    }
    if let Some(gate) = &gate
        && gate.after_reply
    {
        assert!(
            replied.starts_with(b"HTTP/1.1 2"),
            "the gate must follow a saved write"
        );
        if !pass_gate(gate) {
            return;
        }
    }
    let _ = socket.write_all(&replied);
}

fn append_header(response: &mut Vec<u8>, line: &[u8]) {
    let end = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap()
        + 2;
    response.splice(end..end, line.iter().copied());
}

fn read_reply(reader: &mut BufReader<TcpStream>, response: &mut Vec<u8>) -> std::io::Result<bool> {
    let mut length = None;
    let mut closes = false;
    loop {
        let start = response.len();
        if reader.read_until(b'\n', response)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let line = &response[start..];
        if line == b"\r\n" {
            break;
        }
        let lower = String::from_utf8_lossy(line).to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            length = value.trim().parse::<u64>().ok();
        }
        if lower.trim_end() == "connection: close" {
            closes = true;
        }
    }
    if let Some(length) = length {
        if reader.take(length).read_to_end(response)? as u64 != length {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    } else if !response.starts_with(b"HTTP/1.1 204") && !response.starts_with(b"HTTP/1.1 304") {
        reader.read_to_end(response)?;
        closes = true;
    }
    Ok(!closes)
}

fn error_response(socket: &mut TcpStream, status: u16, message: &str) {
    let body = serde_json::json!({ "code": "internal", "message": message }).to_string();
    write!(
        socket,
        "HTTP/1.1 {status} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn pass_gate(gate: &Gate) -> bool {
    gate.reached.send(()).unwrap();
    gate.proceed.recv_timeout(DEADLINE).unwrap_or(false)
}

struct Fixture {
    gateway: Gateway,
    server: Server,
    client: tempfile::TempDir,
    storage: tempfile::TempDir,
}

impl Fixture {
    fn new(backend: BackendKind) -> Self {
        Self::with_backends(backend, backend)
    }

    fn with_backends(work: BackendKind, other: BackendKind) -> Self {
        let storage = tempfile::tempdir().unwrap();
        let client = tempfile::tempdir().unwrap();
        let mut config = String::new();
        for (id, backend) in [("work", work), ("other", other)] {
            let toml = format!(
                r#"[project]
id = "{id}"
prefix = "TASK"

[workflow]
states = ["todo", "working", "blocked", "done"]
initial = "todo"
terminal = ["done"]

[rules]
require_hold_reason = true

[[fields]]
name = "hold_reason"
type = "text"

[[fields]]
name = "owner"
type = "str"

[[fields]]
name = "steps"
type = "list<string>"
"#
            );
            let path = match backend {
                BackendKind::Markdown => {
                    let path = storage.path().join(id);
                    fs::create_dir(&path).unwrap();
                    fs::write(path.join("project.toml"), &toml).unwrap();
                    path
                }
                BackendKind::LocalDb => {
                    let path = storage
                        .path()
                        .canonicalize()
                        .unwrap()
                        .join(format!("{id}.db"));
                    let config = path.with_extension("toml");
                    fs::write(&config, &toml).unwrap();
                    LocalDbBackend::initialize(&Place::new(path.clone(), config)).unwrap();
                    path
                }
                BackendKind::Remote => unreachable!(),
            };
            config += &format!(
                "[projects.{id}]\nbackend = {:?}\npath = {:?}\n",
                backend.as_str(),
                path
            );
        }
        fs::write(storage.path().join("config.toml"), config).unwrap();
        let server = Server::start(storage.path());
        let gateway = Gateway::new();
        let mut reg = Registry::load_from(client.path().to_path_buf()).unwrap();
        reg.update(|reg| reg.put_source(SOURCE, &source(&gateway.url()), false))
            .unwrap();
        credentials::save_source_token(client.path(), SOURCE, &gateway.url(), TOKEN).unwrap();
        Self {
            client,
            storage,
            server,
            gateway,
        }
    }

    fn queue(&self) -> Outbox {
        Outbox::open(self.client.path()).unwrap()
    }

    fn project(&self, id: &str) -> Project {
        Registry::load_from(self.client.path().to_path_buf())
            .unwrap()
            .source_project(SOURCE, id)
            .unwrap()
    }

    fn target(&self, id: &str) -> OutboxProject {
        outbox::target(&self.project(id)).unwrap()
    }

    fn step(&self, id: &str, now: Timestamp) -> SyncStep {
        outbox::sync_project(&self.queue(), &self.target(id), now, &|_| {}).unwrap()
    }

    fn enqueue(&self, project: &str, change: TaskChange) -> ChangeId {
        self.queue().enqueue(&self.target(project), change).unwrap()
    }

    fn token(&self, token: &str) {
        credentials::save_source_token(self.client.path(), SOURCE, &self.gateway.url(), token)
            .unwrap();
    }

    fn hide_work(&self) -> String {
        let path = self.storage.path().join("config.toml");
        let config = fs::read_to_string(&path).unwrap();
        let (_, other) = config.split_once("[projects.other]").unwrap();
        fs::write(path, format!("[projects.other]{other}")).unwrap();
        config
    }

    fn refuse_write_connection(&mut self, method: &'static str, path: &str, now: Timestamp) {
        let (arrived, proceed) = self.gateway.gate(method, path, true);
        let mut sender = Sender::start(self, now);
        arrived.recv_timeout(DEADLINE).unwrap();
        let address = self.gateway.address;
        self.gateway.stop_listening();
        until(|| {
            TcpStream::connect_timeout(&address, Duration::from_millis(100))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionRefused)
        });
        proceed.send(true).unwrap();
        sender.asserts_step(SyncStep::Progress);
        self.gateway = Gateway::listen(TcpListener::bind(address).unwrap());
        self.gateway.route(&self.server);
    }

    fn task(&self, uid: &TaskUid) -> Task {
        self.server
            .project("work")
            .get(uid.clone())
            .unwrap()
            .unwrap()
    }

    fn create(&self, project: &str, task: Task) -> Task {
        let uid = task.uid.clone();
        self.enqueue(project, TaskChange::create(task));
        assert_eq!(
            self.step(project, later(0)),
            SyncStep::Progress,
            "{:?}",
            self.gateway.writes()
        );
        self.server
            .project(project)
            .get(uid)
            .unwrap()
            .unwrap_or_else(|| {
                panic!(
                    "could not create fixture task: {:?}",
                    self.queue().problems().unwrap()
                )
            })
    }
}

fn source(url: &str) -> CadetSource {
    CadetSource::cadet(url)
}

fn later(seconds: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000 + seconds).unwrap()
}

fn draft(title: &str) -> Task {
    Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("TASK", 0),
        title: title.into(),
        state: "todo".into(),
        created: later(0),
        updated: later(0),
        due: None,
        priority: Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: BTreeMap::new(),
        body: String::new(),
    }
}

fn edit(base: &Task, modify: impl FnOnce(&mut Task)) -> TaskChange {
    let mut next = base.clone();
    modify(&mut next);
    TaskChange::edit(base.clone(), next, EditOptions::default())
}

fn external_edit(fixture: &Fixture, original: &Task, modify: impl FnOnce(&mut Task)) {
    let mut next = original.clone();
    next.updated = later(120);
    modify(&mut next);
    fixture
        .server
        .project("work")
        .put(next, Some(revision(original)), PutOptions::default())
        .unwrap();
}

#[test]
fn offline_task_work_survives_index_removal_and_syncs_in_order() {
    for kind in [BackendKind::Markdown, BackendKind::LocalDb] {
        let fixture = Fixture::new(kind);
        let first = draft("offline task");
        let prerequisite = draft("prerequisite");
        let later_task = draft("discard me");
        fixture.enqueue("work", TaskChange::create(first.clone()));
        let first_retry = later(1).as_millisecond();
        assert_eq!(
            fixture.step("work", later(0)),
            SyncStep::RetryAt(first_retry)
        );
        let requests = fixture.gateway.state.lock().unwrap().requests;
        fixture.gateway.route(&fixture.server);
        assert_eq!(
            fixture.step("work", later(0)),
            SyncStep::RetryAt(first_retry)
        );
        assert_eq!(fixture.gateway.state.lock().unwrap().requests, requests);
        fixture.gateway.state.lock().unwrap().server = None;
        assert_eq!(
            fixture.step("work", later(1)),
            SyncStep::RetryAt(later(3).as_millisecond())
        );
        fixture.enqueue("other", TaskChange::create(prerequisite.clone()));
        fixture.enqueue("work", TaskChange::create(later_task.clone()));
        let mut edited = first.clone();
        edited.body = "typed offline\n".into();
        edited.depends_on = vec![prerequisite.uid.as_str().into()];
        edited.parent = Some(prerequisite.uid.clone());
        fixture.enqueue(
            "work",
            TaskChange::edit(first.clone(), edited.clone(), EditOptions::default()),
        );
        fixture.enqueue("work", edit(&edited, |task| task.state = "working".into()));
        edited.state = "working".into();
        fixture.enqueue("work", edit(&edited, |task| task.state = "done".into()));
        fixture.enqueue("work", TaskChange::delete(later_task.clone()));

        let index = fixture.client.path().join("index.db");
        drop(cadet_store_sqlite::SqliteIndex::open(&index).unwrap());
        fs::remove_file(index).unwrap();
        let projected = outbox::read_project(&fixture.queue(), &fixture.project("work")).unwrap();
        assert_eq!(projected.tasks.len(), 1);
        let pending = &projected.tasks[0];
        assert_eq!(
            (pending.key(), pending.waiting, pending.task.state.as_str()),
            (None, true, "done")
        );
        assert_eq!(pending.task.parent, Some(prerequisite.uid.clone()));
        assert_eq!(pending.task.body, "typed offline\n");

        fixture.gateway.route(&fixture.server);
        assert_eq!(fixture.step("work", later(3)), SyncStep::Progress);
        let accepted = fixture.task(&first.uid);
        let projected = outbox::read_project(&fixture.queue(), &fixture.project("work")).unwrap();
        assert_eq!(projected.tasks[0].key(), Some(&accepted.key));
        assert_eq!(fixture.step("work", later(3)), SyncStep::Progress);
        assert_eq!(fixture.step("work", later(3)), SyncStep::Progress);
        assert_eq!(fixture.step("work", later(3)), SyncStep::Progress);
        assert_eq!(fixture.step("work", later(3)), SyncStep::WaitingForLink);
        assert_eq!(fixture.step("other", later(3)), SyncStep::Progress);
        for _ in 0..3 {
            assert_eq!(fixture.step("work", later(3)), SyncStep::Progress);
        }
        let saved = fixture.task(&first.uid);
        assert_eq!(saved.state, "done");
        assert_eq!(saved.body.trim_end(), "typed offline");
        assert_eq!(saved.depends_on, [prerequisite.uid.as_str()]);
        assert_eq!(saved.parent, Some(prerequisite.uid));
        assert_eq!(
            fixture.server.project("work").get(later_task.uid).unwrap(),
            None
        );
        let projected = outbox::read_project(&fixture.queue(), &fixture.project("work")).unwrap();
        assert_eq!(projected.tasks[0].key(), Some(&saved.key));
        assert_eq!(projected.synced_ms, Some(later(3).as_millisecond()));
        assert_eq!(fixture.step("work", later(3)), SyncStep::Idle);
    }
}

fn lose_once(fixture: &Fixture, change: TaskChange, method: &'static str, observed: impl FnOnce()) {
    let creates_task = change.before().is_none();
    fixture.enqueue("work", change);
    let before = fixture.gateway.writes().len();
    fixture.gateway.lose_answer(method);
    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    observed();
    fixture.gateway.route(&fixture.server);
    assert_eq!(fixture.step("work", later(20)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(20)), SyncStep::Idle);
    let writes = fixture.gateway.writes();
    let methods: Vec<_> = writes[before..]
        .iter()
        .map(|event| event.split_whitespace().next().unwrap())
        .collect();
    let expected = if creates_task {
        vec!["POST", method]
    } else {
        vec![method]
    };
    assert_eq!(methods, expected, "{writes:?}");
    assert!(fixture.queue().problems().unwrap().is_empty());
}

#[test]
fn a_lost_answer_never_writes_a_task_twice() {
    for kind in [BackendKind::Markdown, BackendKind::LocalDb] {
        let fixture = Fixture::new(kind);
        fixture.gateway.route(&fixture.server);
        let anchor = fixture.create("other", draft("linked task"));
        let task = draft("created");
        let uid = task.uid.clone();
        lose_once(&fixture, TaskChange::create(task), "PUT", || {
            assert_eq!(fixture.task(&uid).key.number, 1);
        });
        let base = fixture.task(&uid);
        lose_once(
            &fixture,
            edit(&base, |task| task.title = "edited".into()),
            "PUT",
            || {
                let changed = fixture.task(&uid);
                assert_eq!(changed.title, "edited");
                external_edit(&fixture, &changed, |task| task.tags.push("external".into()));
            },
        );
        let base = fixture.task(&uid);
        assert_eq!(base.tags, ["external"]);
        lose_once(
            &fixture,
            edit(&base, |task| task.body = "hard break  \ntext\n".into()),
            "PUT",
            || {
                assert_eq!(fixture.task(&uid).body, "hard break  \ntext\n");
            },
        );
        let base = fixture.task(&uid);
        lose_once(
            &fixture,
            edit(&base, |task| {
                task.depends_on.push(anchor.uid.as_str().into());
                task.parent = Some(anchor.uid.clone());
            }),
            "PUT",
            || {
                let saved = fixture.task(&uid);
                assert_eq!(saved.depends_on, [anchor.uid.as_str()]);
                assert_eq!(saved.parent, Some(anchor.uid.clone()));
            },
        );
        let base = fixture.task(&uid);
        lose_once(
            &fixture,
            edit(&base, |task| {
                task.depends_on.clear();
                task.parent = None;
            }),
            "PUT",
            || {
                let saved = fixture.task(&uid);
                assert_eq!(saved.depends_on, Vec::<String>::new());
                assert_eq!(saved.parent, None);
            },
        );
        let base = fixture.task(&uid);
        let mut claimed = base.clone();
        claimed.state = "working".into();
        claimed
            .fields
            .insert("owner".into(), FieldValue::Str("worker".into()));
        lose_once(
            &fixture,
            TaskChange::edit(
                base,
                claimed,
                EditOptions {
                    operation: EditOperation::Claim,
                    ..EditOptions::default()
                },
            ),
            "PUT",
            || {
                let saved = fixture.task(&uid);
                assert_eq!(saved.state, "working");
                assert_eq!(
                    saved.fields.get("owner"),
                    Some(&FieldValue::Str("worker".into()))
                );
            },
        );
        let base = fixture.task(&uid);
        let mut released = base.clone();
        released.fields.remove("owner");
        released.state = "todo".into();
        lose_once(
            &fixture,
            TaskChange::edit(
                base,
                released,
                EditOptions {
                    operation: EditOperation::Release,
                    ..EditOptions::default()
                },
            ),
            "PUT",
            || {
                let saved = fixture.task(&uid);
                assert_eq!(saved.state, "todo");
                assert_eq!(saved.fields.get("owner"), None);
            },
        );
        let base = fixture.task(&uid);
        lose_once(
            &fixture,
            edit(&base, |task| task.state = "working".into()),
            "PUT",
            || {
                assert_eq!(fixture.task(&uid).state, "working");
            },
        );
        let base = fixture.task(&uid);
        lose_once(
            &fixture,
            edit(&base, |task| task.state = "done".into()),
            "PUT",
            || {
                assert_eq!(fixture.task(&uid).state, "done");
            },
        );
        let base = fixture.task(&uid);
        lose_once(&fixture, TaskChange::delete(base), "DELETE", || {
            assert_eq!(
                fixture.server.project("work").get(uid.clone()).unwrap(),
                None
            );
        });
    }
}

#[test]
fn field_conflicts_preserve_other_edits_and_can_be_applied_or_dropped() {
    for kind in [BackendKind::Markdown, BackendKind::LocalDb] {
        let fixture = Fixture::new(kind);
        fixture.gateway.route(&fixture.server);
        let mut initial = draft("old title");
        initial.body = "old description".into();
        initial.tags = vec!["keep".into(), "remove".into()];
        let initial = fixture.create("work", initial);
        let mut mine = initial.clone();
        mine.title = "client title".into();
        mine.body = "client description".into();
        mine.tags = vec!["keep".into(), "client".into()];
        fixture.enqueue(
            "work",
            TaskChange::edit(initial.clone(), mine.clone(), EditOptions::default()),
        );
        fixture.enqueue("work", edit(&mine, |task| task.priority = Priority::High));
        external_edit(&fixture, &initial, |task| {
            task.title = "server title".into();
            task.body = "server description".into();
            task.tags.push("server".into());
            task.due = Some("2030-01-02".into());
        });
        assert_eq!(fixture.step("work", later(130)), SyncStep::Progress);
        assert_eq!(fixture.step("work", later(130)), SyncStep::Progress);
        let saved = fixture.task(&initial.uid);
        assert_eq!(saved.title, "server title");
        assert_eq!(saved.body.trim_end(), "server description");
        assert_eq!(saved.tags, ["keep", "server", "client"]);
        assert_eq!(saved.due.as_deref(), Some("2030-01-02"));
        assert_eq!(saved.priority, Priority::High);
        let queue = fixture.queue();
        let issues = queue.problems().unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(
            issues[0].reason,
            "the same fields changed on the server (title, description)"
        );
        assert_eq!(issues[0].change.after().unwrap().title, "client title");
        assert_eq!(issues[0].change.after().unwrap().tags, initial.tags);

        fixture.enqueue(
            "work",
            edit(&saved, |task| task.title = "newer client title".into()),
        );
        let issues = queue.problems().unwrap();
        assert_eq!(
            issues[0].reason,
            "the same fields changed on the server (description)"
        );
        queue
            .resolve(&issues[0].id, ProblemResolution::UseMine)
            .unwrap();
        assert_eq!(fixture.step("work", later(131)), SyncStep::Progress);
        assert_eq!(fixture.step("work", later(132)), SyncStep::Progress);
        let saved = fixture.task(&initial.uid);
        assert_eq!(saved.title, "newer client title");
        assert_eq!(saved.body.trim_end(), "client description");

        let id = fixture.enqueue("work", edit(&saved, |task| task.title = "drop this".into()));
        external_edit(&fixture, &saved, |task| {
            task.title = "another server title".into()
        });
        assert_eq!(fixture.step("work", later(133)), SyncStep::Progress);
        assert_eq!(queue.problems().unwrap()[0].id, id);
        queue.resolve(&id, ProblemResolution::Drop).unwrap();
        assert_eq!(fixture.task(&initial.uid).title, "another server title");
        assert!(queue.problems().unwrap().is_empty());

        let base = fixture.task(&initial.uid);
        fixture.enqueue(
            "work",
            edit(&base, |task| task.due = Some("2030-01-03".into())),
        );
        external_edit(&fixture, &base, |task| task.due = Some("2030-01-03".into()));
        let writes = fixture.gateway.writes().len();
        assert_eq!(fixture.step("work", later(134)), SyncStep::Progress);
        assert_eq!(fixture.gateway.writes().len(), writes);
        assert!(queue.problems().unwrap().is_empty());
    }
}

#[test]
fn refused_writes_and_a_deleted_task_report_problems() {
    for kind in [BackendKind::Markdown, BackendKind::LocalDb] {
        let fixture = Fixture::new(kind);
        fixture.gateway.route(&fixture.server);
        let waiting = fixture.create("work", draft("prerequisite"));
        let mut blocked = draft("awaiting a prerequisite");
        blocked.depends_on.push(waiting.uid.as_str().into());
        let blocked = fixture.create("work", blocked);
        let mut claimed = blocked.clone();
        claimed.state = "working".into();
        claimed
            .fields
            .insert("owner".into(), FieldValue::Str("worker".into()));
        let claim = fixture.enqueue(
            "work",
            TaskChange::edit(
                blocked.clone(),
                claimed,
                EditOptions {
                    operation: EditOperation::Claim,
                    ..EditOptions::default()
                },
            ),
        );
        assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
        let issues = fixture.queue().problems().unwrap();
        assert_eq!(issues[0].id, claim);
        assert!(
            issues[0]
                .reason
                .contains(&format!("waiting for {}", waiting.key)),
            "{}",
            issues[0].reason
        );
        assert_eq!(fixture.task(&blocked.uid).state, "todo");

        let mut invalid = draft("no reason");
        invalid.state = "blocked".into();
        let id = fixture.enqueue("work", TaskChange::create(invalid.clone()));
        let mut reliant = draft("uses a refused task");
        reliant.parent = Some(invalid.uid.clone());
        let dependent_id = fixture.enqueue("other", TaskChange::create(reliant));
        assert_eq!(fixture.step("other", later(10)), SyncStep::WaitingForLink);
        let before = fixture.gateway.writes().len();
        assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
        assert_eq!(fixture.step("work", later(100)), SyncStep::Idle);
        assert_eq!(fixture.step("other", later(100)), SyncStep::Progress);
        let writes = fixture.gateway.writes();
        assert_eq!(
            writes[before..]
                .iter()
                .map(|event| event.split_whitespace().next().unwrap())
                .collect::<Vec<_>>(),
            ["POST", "PUT"]
        );
        let issues = fixture.queue().problems().unwrap();
        assert!(
            issues
                .iter()
                .find(|issue| issue.id == id)
                .unwrap()
                .reason
                .contains("reason")
        );
        assert!(
            issues
                .iter()
                .find(|issue| issue.id == dependent_id)
                .unwrap()
                .reason
                .contains("no reason")
        );

        let deleted = fixture.create("work", draft("deleted on the server"));
        let id = fixture.enqueue(
            "work",
            edit(&deleted, |task| task.title = "offline change".into()),
        );
        fixture
            .server
            .project("work")
            .delete(deleted.uid.clone(), Some(revision(&deleted)))
            .unwrap();
        assert_eq!(fixture.step("work", later(101)), SyncStep::Progress);
        let issues = fixture.queue().problems().unwrap();
        let issue = issues.iter().find(|issue| issue.id == id).unwrap();
        assert_eq!(issue.reason, "the task was deleted on the server");
        assert_eq!(issue.change.before().unwrap().uid, deleted.uid);
        assert_eq!(issue.change.after().unwrap().title, "offline change");

        let disappeared = draft("created, then deleted");
        let id = fixture.enqueue("work", TaskChange::create(disappeared.clone()));
        fixture.gateway.lose_answer("PUT");
        assert_eq!(fixture.step("work", later(102)), SyncStep::Progress);
        let saved = fixture.task(&disappeared.uid);
        fixture
            .server
            .project("work")
            .delete(saved.uid.clone(), Some(revision(&saved)))
            .unwrap();
        let before = fixture.gateway.writes().len();
        fixture.gateway.route(&fixture.server);
        assert_eq!(fixture.step("work", later(103)), SyncStep::Progress);
        let writes = fixture.gateway.writes();
        assert_eq!(
            writes[before..]
                .iter()
                .map(|event| event.split_whitespace().next().unwrap())
                .collect::<Vec<_>>(),
            ["PUT"]
        );
        let issues = fixture.queue().problems().unwrap();
        let issue = issues.iter().find(|issue| issue.id == id).unwrap();
        assert!(
            issue
                .reason
                .contains("may have arrived and then been deleted")
        );
        assert_eq!(fixture.server.project("work").get(saved.uid).unwrap(), None);
    }
}

#[test]
fn a_client_rename_can_change_and_clear_while_edits_are_waiting() {
    let fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let prerequisite = fixture.create("work", draft("prerequisite"));
    let mut task = draft("todo");
    task.depends_on.push(prerequisite.uid.as_str().into());
    let task = fixture.create("work", task);
    let project = fixture.project("work");
    let target = fixture.target("work");
    let mut reg = Registry::load_from(fixture.client.path().to_path_buf()).unwrap();
    let queue = fixture.queue();
    let mut edited = task.clone();
    edited.title = "queued title".into();
    fixture.enqueue(
        "work",
        TaskChange::edit(task.clone(), edited.clone(), EditOptions::default()),
    );
    let mut claimed = edited.clone();
    claimed.state = "working".into();
    claimed
        .fields
        .insert("owner".into(), FieldValue::Str("worker".into()));
    let claim = fixture.enqueue(
        "work",
        TaskChange::edit(
            edited.clone(),
            claimed,
            EditOptions {
                operation: EditOperation::Claim,
                ..EditOptions::default()
            },
        ),
    );
    fixture.enqueue(
        "work",
        edit(&edited, |task| task.tags.push("queued".into())),
    );

    reg.update(|reg| {
        reg.put_rename(
            &project.id,
            &ProjectRename {
                name: Some("Other display name".into()),
                prefix: Some("CLIENT".into()),
            },
        )
    })
    .unwrap();
    let renamed = fixture.project("work");
    assert_eq!(fixture.target("work"), target);
    let pending = outbox::read_project(&queue, &renamed).unwrap();
    let pending = pending
        .tasks
        .iter()
        .find(|row| row.task.uid == task.uid)
        .unwrap();
    assert_eq!(pending.key(), Some(&task.key));
    assert_eq!(pending.task.title, "queued title");
    let names = ProjectNames::new(&reg, &renamed.id);
    assert_eq!(names.name(), Some("Other display name"));
    assert_eq!(names.client_key(&pending.task.key).prefix, "CLIENT");

    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    fixture.gateway.state.lock().unwrap().busy = true;
    assert_eq!(
        fixture.step("work", later(10)),
        SyncStep::RetryAt(later(11).as_millisecond())
    );
    let touched = fixture.task(&task.uid);
    external_edit(&fixture, &touched, |task| task.updated = later(11));
    assert_eq!(fixture.step("work", later(11)), SyncStep::Progress);
    let issues = queue.problems().unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].id, claim);
    assert_eq!(issues[0].retry_action, Some(ProblemResolution::Retry));
    assert!(issues[0].reason.starts_with("the server says:"));
    assert!(
        issues[0]
            .reason
            .contains(&format!("waiting for {}", prerequisite.key))
    );
    assert_eq!(issues[0].change.before().unwrap().key, task.key);

    reg.update(|reg| reg.put_rename(&project.id, &ProjectRename::default()))
        .unwrap();
    let cleared = fixture.project("work");
    let names = ProjectNames::new(&reg, &cleared.id);
    assert_eq!(names.client_key(&task.key).as_ref(), &task.key);
    assert_eq!(fixture.target("work"), target);
    assert_eq!(fixture.step("work", later(12)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(12)), SyncStep::Idle);
    let saved = fixture.task(&task.uid);
    assert_eq!(saved.key, task.key);
    assert_eq!(saved.title, "queued title");
    assert_eq!(saved.tags, ["queued"]);
    assert_eq!(saved.depends_on, [prerequisite.uid.as_str()]);
    assert_eq!(queue.problems().unwrap()[0].reason, issues[0].reason);
}

#[test]
fn cycles_and_source_replacement_leave_actionable_problems() {
    let fixture = Fixture::new(BackendKind::LocalDb);
    let mut first = draft("first");
    let mut second = draft("second");
    first.depends_on.push(second.uid.as_str().into());
    second.parent = Some(first.uid.clone());
    let first_uid = first.uid.clone();
    let id = fixture.enqueue("work", TaskChange::create(first));
    fixture.enqueue("other", TaskChange::create(second));
    assert_eq!(fixture.step("work", later(0)), SyncStep::Progress);
    assert_eq!(fixture.step("other", later(0)), SyncStep::Progress);
    let queue = fixture.queue();
    assert!(
        queue
            .problems()
            .unwrap()
            .iter()
            .find(|issue| issue.id == id)
            .unwrap()
            .reason
            .contains("cycle")
    );
    let mut linked = draft("still waiting on the first draft");
    linked.parent = Some(first_uid);
    let dependent = fixture.enqueue("other", TaskChange::create(linked));
    queue.resolve(&id, ProblemResolution::Drop).unwrap();
    assert!(
        queue
            .problems()
            .unwrap()
            .iter()
            .find(|issue| issue.id == dependent)
            .unwrap()
            .reason
            .contains("was dropped")
    );
    let old_target = fixture.target("other");
    let id = fixture.enqueue("other", TaskChange::create(draft("old address")));
    let new_endpoint = Gateway::new();
    let mut reg = Registry::load_from(fixture.client.path().to_path_buf()).unwrap();
    reg.update(|reg| reg.put_source(SOURCE, &source(&new_endpoint.url()), true))
        .unwrap();
    assert_eq!(
        queue.projects().unwrap().as_slice(),
        std::slice::from_ref(&old_target)
    );
    assert_eq!(
        outbox::sync_project(&queue, &old_target, later(0), &|_| {}).unwrap(),
        SyncStep::Progress
    );
    let issue = queue
        .problems()
        .unwrap()
        .into_iter()
        .find(|issue| issue.id == id)
        .unwrap();
    assert!(issue.reason.contains("has changed its address"));
    let id = fixture.enqueue("other", TaskChange::create(draft("removed source")));
    let target = fixture.target("other");
    reg.update(|reg| {
        reg.remove_source(SOURCE);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        outbox::sync_project(&queue, &target, later(0), &|_| {}).unwrap(),
        SyncStep::Progress
    );
    assert!(
        queue
            .problems()
            .unwrap()
            .iter()
            .find(|issue| issue.id == id)
            .unwrap()
            .reason
            .contains("unknown source")
    );
}

#[test]
fn outbox_sender_child() {
    let Some(home) = std::env::var_os("CADET_OUTBOX_CHILD_HOME") else {
        return;
    };
    let home = Path::new(&home);
    let project = Registry::load_from(home.to_path_buf())
        .unwrap()
        .source_project(SOURCE, "work")
        .unwrap();
    let target = outbox::target(&project).unwrap();
    let queue = Outbox::open(home).unwrap();
    let now = Timestamp::from_second(
        std::env::var("CADET_OUTBOX_CHILD_TIME")
            .unwrap()
            .parse()
            .unwrap(),
    )
    .unwrap();
    let step = outbox::sync_project(&queue, &target, now, &|_| {}).unwrap();
    println!("outbox step {step:?}");
}

struct Sender(Child);

impl Sender {
    fn start(fixture: &Fixture, now: Timestamp) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "outbox::outbox_sender_child",
                "--nocapture",
                "--test-threads=4",
            ])
            .env("CADET_OUTBOX_CHILD_HOME", fixture.client.path())
            .env("CADET_OUTBOX_CHILD_TIME", now.as_second().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }

    fn kill(&mut self) {
        self.0.kill().unwrap();
        assert!(!self.0.wait().unwrap().success());
    }

    fn asserts_step(&mut self, step: SyncStep) {
        until(|| self.0.try_wait().unwrap().is_some());
        let mut report = String::new();
        self.0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut report)
            .unwrap();
        self.0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut report)
            .unwrap();
        assert!(self.0.wait().unwrap().success(), "{report}");
        assert!(
            report.contains(&format!("outbox step {step:?}")),
            "{report}"
        );
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the test condition"
        );
        thread::park_timeout(Duration::from_millis(5));
    }
}

#[test]
fn killed_senders_resume_and_another_process_cannot_send_the_same_row() {
    for kind in [BackendKind::Markdown, BackendKind::LocalDb] {
        let fixture = Fixture::new(kind);
        fixture.gateway.route(&fixture.server);
        let task = draft("survives client death");
        let uid = task.uid.clone();
        fixture.enqueue("work", TaskChange::create(task));

        let (arrived, proceed) = fixture.gateway.gate("POST", "/next-key", true);
        let mut sender = Sender::start(&fixture, later(10));
        arrived.recv_timeout(DEADLINE).unwrap();
        sender.kill();
        proceed.send(false).unwrap();
        assert_eq!(fixture.gateway.writes().len(), 1);

        let (arrived, proceed) = fixture.gateway.gate("PUT", uid.as_str(), false);
        let mut sender = Sender::start(&fixture, later(20));
        arrived.recv_timeout(DEADLINE).unwrap();
        Sender::start(&fixture, later(20)).asserts_step(SyncStep::Busy);
        let independent = fixture.create("other", draft("other project still sends"));
        assert_eq!(independent.key.number, 1);
        sender.kill();
        proceed.send(false).unwrap();

        let (arrived, proceed) = fixture.gateway.gate("PUT", uid.as_str(), true);
        let mut sender = Sender::start(&fixture, later(30));
        arrived.recv_timeout(DEADLINE).unwrap();
        assert_eq!(fixture.task(&uid).key.number, 2);
        sender.kill();
        proceed.send(false).unwrap();

        let (arrived, proceed) = fixture.gateway.gate("GET", "/scan", false);
        let mut sender = Sender::start(&fixture, later(40));
        arrived.recv_timeout(DEADLINE).unwrap();
        let db_path = fixture.client.path().join("outbox/changes.sqlite3");
        let db = rusqlite::Connection::open(db_path).unwrap();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        proceed.send(true).unwrap();
        let cache_path = fixture.client.path().join("index.db");
        until(|| {
            cadet_store_sqlite::SqliteIndex::open(&cache_path)
                .unwrap()
                .get_cached_task("example/work", &uid)
                .unwrap()
                .is_some()
        });
        sender.kill();
        db.execute_batch("ROLLBACK").unwrap();
        Sender::start(&fixture, later(50)).asserts_step(SyncStep::Progress);
        assert_eq!(
            fixture
                .gateway
                .writes()
                .iter()
                .filter(|event| event.contains("/projects/work/"))
                .map(|event| event.split_whitespace().next().unwrap())
                .collect::<Vec<_>>(),
            ["POST", "POST", "PUT"]
        );
        assert_eq!(fixture.task(&uid).key.number, 2);
        assert_eq!(fixture.step("work", later(60)), SyncStep::Idle);
    }
}

#[test]
fn an_uncertain_edit_rebases_after_an_independent_edit_and_retains_a_revert() {
    let mut fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let original = fixture.create("work", draft("original"));
    fixture.enqueue(
        "work",
        edit(&original, |task| task.tags.push("client".into())),
    );
    let (arrived, proceed) = fixture.gateway.gate("PUT", original.uid.as_str(), false);
    let mut sender = Sender::start(&fixture, later(10));
    arrived.recv_timeout(DEADLINE).unwrap();
    sender.kill();
    proceed.send(false).unwrap();
    external_edit(&fixture, &original, |task| {
        task.tags.push("independent".into())
    });
    assert_eq!(fixture.step("work", later(130)), SyncStep::Progress);
    let updated = fixture.task(&original.uid);
    assert_eq!(updated.tags, ["independent", "client"]);

    fixture.enqueue(
        "work",
        edit(&updated, |task| {
            task.title = "kept after a refused connection".into()
        }),
    );
    fixture.refuse_write_connection("GET", original.uid.as_str(), later(140));
    external_edit(&fixture, &updated, |task| task.updated = later(142));
    let touched = fixture.task(&original.uid);
    assert_eq!(touched.updated, later(142));
    assert_eq!(revision(&touched), revision(&updated));
    assert_eq!(fixture.step("work", later(143)), SyncStep::Progress);
    let updated = fixture.task(&original.uid);
    assert_eq!(updated.title, "kept after a refused connection");
    assert!(fixture.queue().problems().unwrap().is_empty());

    fixture.enqueue(
        "work",
        edit(&updated, |task| task.title = "sent once".into()),
    );
    fixture.gateway.lose_answer("PUT");
    assert_eq!(fixture.step("work", later(150)), SyncStep::Progress);
    let saved = fixture.task(&original.uid);
    assert_eq!(saved.title, "sent once");
    external_edit(&fixture, &saved, |task| {
        task.title = updated.title.clone();
        task.updated = later(151);
    });
    let writes = fixture.gateway.writes().len();
    fixture.gateway.route(&fixture.server);
    assert_eq!(fixture.step("work", later(160)), SyncStep::Progress);
    assert_eq!(fixture.gateway.writes().len(), writes);
    assert_eq!(fixture.task(&original.uid).title, updated.title);
    let problems = fixture.queue().problems().unwrap();
    assert_eq!(
        problems[0].reason,
        "the task may have been reverted after this change was sent (title)"
    );
}

#[test]
fn rejected_preconditions_rebase_and_later_list_edits_do_not_erase_a_problem() {
    let fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let mut initial = draft("lists");
    initial.fields.insert(
        "steps".into(),
        FieldValue::List(vec!["a".into(), "b".into()]),
    );
    let base = fixture.create("work", initial);
    let uid = base.uid.clone();
    fixture.enqueue(
        "work",
        edit(&base, |task| {
            task.tags = vec!["red".into(), "blue".into()];
            task.fields.insert(
                "steps".into(),
                FieldValue::List(vec!["b".into(), "a".into(), "a".into()]),
            );
        }),
    );
    let (arrived, proceed) = fixture.gateway.gate("PUT", uid.as_str(), false);
    let mut sender = Sender::start(&fixture, later(10));
    arrived.recv_timeout(DEADLINE).unwrap();
    external_edit(&fixture, &base, |task| task.tags.push("red".into()));
    proceed.send(true).unwrap();
    sender.asserts_step(SyncStep::RetryAt(later(11).as_millisecond()));
    assert_eq!(fixture.step("work", later(130)), SyncStep::Progress);
    let base = fixture.task(&uid);
    assert_eq!(base.tags, ["red", "blue"]);
    assert_eq!(
        base.fields.get("steps"),
        Some(&FieldValue::List(vec!["b".into(), "a".into(), "a".into()]))
    );

    fixture.enqueue(
        "work",
        edit(&base, |task| task.tags.push("reverted".into())),
    );
    fixture.gateway.lose_answer("PUT");
    assert_eq!(fixture.step("work", later(150)), SyncStep::Progress);
    let sent = fixture.task(&uid);
    external_edit(&fixture, &sent, |task| {
        task.tags = base.tags.clone();
        task.updated = later(151);
    });
    fixture.enqueue("work", edit(&sent, |task| task.tags.push("second".into())));
    fixture.gateway.route(&fixture.server);
    assert_eq!(fixture.step("work", later(160)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(161)), SyncStep::Progress);
    let queue = fixture.queue();
    let problems = queue.problems().unwrap();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].change.after().unwrap().tags, sent.tags);
    assert_eq!(fixture.task(&uid).tags, ["red", "blue", "second"]);
    queue
        .resolve(&problems[0].id, ProblemResolution::UseMine)
        .unwrap();
    assert_eq!(fixture.step("work", later(162)), SyncStep::Progress);
    assert_eq!(
        fixture.task(&uid).tags,
        ["red", "blue", "second", "reverted"]
    );
}

#[test]
fn a_refused_creation_cannot_redirect_a_waiting_delete() {
    let fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let saved = fixture.create("work", draft("server task"));
    let mut local = draft("local draft");
    local.uid = saved.uid.clone();
    let create = fixture.enqueue("work", TaskChange::create(local.clone()));
    let delete = fixture.enqueue("work", TaskChange::delete(local));
    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    let projected = outbox::read_project(&fixture.queue(), &fixture.project("work")).unwrap();
    assert_eq!(projected.tasks[0].key(), Some(&saved.key));
    assert_eq!(projected.tasks[0].task.title, "server task");
    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    let queue = fixture.queue();
    queue.resolve(&create, ProblemResolution::Drop).unwrap();
    assert!(queue.resolve(&delete, ProblemResolution::UseMine).is_err());
    assert_eq!(fixture.step("work", later(11)), SyncStep::Idle);
    assert_eq!(fixture.task(&saved.uid).title, "server task");
}

#[test]
fn confirmed_creations_unlock_links_and_batched_refresh_ignores_unrelated_damage() {
    let fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let queue = fixture.queue();
    let initial = draft("chapter");
    fixture.enqueue("work", TaskChange::create(initial.clone()));
    assert_eq!(
        queue
            .sync_project(
                &fixture.target("work"),
                later(10),
                |id| Ok(fixture.server.project("work").for_command(id.clone())),
                |_| Err(cadet_core::BackendError::Refused(
                    "cache publication refused".into()
                )),
                &|_| {},
            )
            .unwrap(),
        SyncStep::Progress
    );
    let saved = fixture.task(&initial.uid);
    let problems = queue.problems().unwrap();
    assert!(problems[0].reason.contains("cache publication refused"));
    assert_eq!(problems[0].change.after().unwrap().key, saved.key);

    let mut child = draft("section");
    child.parent = Some(saved.uid.clone());
    let child = fixture.create("other", child);
    assert_eq!(child.parent, Some(saved.uid.clone()));
    let damaged = fixture.enqueue(
        "other",
        edit(&child, |task| task.title = "damaged row".into()),
    );
    let db =
        rusqlite::Connection::open(fixture.client.path().join("outbox/changes.sqlite3")).unwrap();
    let damaged_rows = db
        .execute(
            "UPDATE changes SET change = 'corrupt' WHERE id = ?1",
            [damaged.as_str()],
        )
        .unwrap();
    assert_eq!(damaged_rows, 1);
    assert!(matches!(
        outbox::read_project(&queue, &fixture.project("other")),
        Err(cadet_app::outbox::OutboxError::Data(_))
    ));

    let mut base = saved.clone();
    for title in ["first edit", "second edit", "third edit"] {
        fixture.enqueue("work", edit(&base, |task| task.title = title.into()));
        base.title = title.into();
    }
    let scans = fixture.gateway.state.lock().unwrap().scans;
    for _ in 0..3 {
        assert_eq!(fixture.step("work", later(20)), SyncStep::Progress);
    }
    assert_eq!(fixture.gateway.state.lock().unwrap().scans, scans + 1);
    assert_eq!(fixture.task(&saved.uid).title, "third edit");
    let projected = outbox::read_project(&queue, &fixture.project("work")).unwrap();
    assert_eq!(projected.synced_ms, Some(later(20).as_millisecond()));
    assert_eq!(projected.tasks[0].task.title, "third edit");
    assert!(!projected.tasks[0].waiting);
    assert_eq!(fixture.step("work", later(20)), SyncStep::Idle);
}

#[test]
fn ordinary_refusals_retry_without_overwriting_and_busy_publish_keeps_the_undo_warning() {
    let fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let saved = fixture.create("work", draft("server title"));
    let change = fixture.enqueue(
        "work",
        edit(&saved, |task| {
            task.title = "queued title".into();
            task.state = "blocked".into();
        }),
    );
    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    let queue = fixture.queue();
    let problems = queue.problems().unwrap();
    assert_eq!(problems[0].id, change);
    assert!(problems[0].reason.contains("hold_reason"));
    assert_eq!(problems[0].retry_action, Some(ProblemResolution::Retry));
    assert!(queue.resolve(&change, ProblemResolution::UseMine).is_err());
    external_edit(&fixture, &saved, |task| {
        task.title = "changed on the server".into();
        task.fields.insert(
            "hold_reason".into(),
            FieldValue::Str("waiting for review".into()),
        );
    });
    let next = queue
        .resolve(&change, ProblemResolution::Retry)
        .unwrap()
        .unwrap();
    assert_eq!(fixture.step("work", later(130)), SyncStep::Progress);
    let problems = queue.problems().unwrap();
    assert_eq!(problems[0].id, next);
    assert_eq!(problems[0].retry_action, Some(ProblemResolution::UseMine));
    assert_eq!(
        problems[0].reason,
        "the same fields changed on the server (title)"
    );
    assert_eq!(fixture.task(&saved.uid).title, "changed on the server");

    queue.resolve(&next, ProblemResolution::UseMine).unwrap();
    let project = fixture.project("work");
    let registry = Registry::load_from(fixture.client.path().to_path_buf()).unwrap();
    let lock = registry.lock_tasks(&project, |_| {}).unwrap();
    fixture.gateway.state.lock().unwrap().warn_unrecorded = true;
    let warnings = std::cell::RefCell::new(Vec::new());
    let before = fixture.gateway.writes().len();
    assert_eq!(
        outbox::sync_project(&queue, &fixture.target("work"), later(140), &|warning| {
            warnings.borrow_mut().push(warning.to_string());
        })
        .unwrap(),
        SyncStep::RetryAt(later(141).as_millisecond())
    );
    let written = fixture.task(&saved.uid);
    assert_eq!(written.title, "queued title");
    assert!(
        warnings
            .borrow()
            .iter()
            .any(|warning| warning.contains("cannot take this change back"))
    );
    drop(lock);
    fixture.enqueue(
        "work",
        edit(&written, |task| {
            task.title = "later edit before the refresh deadline".into()
        }),
    );
    assert_eq!(fixture.step("work", later(140)), SyncStep::Progress);
    let visible = outbox::read_project(&queue, &project).unwrap();
    assert_eq!(
        visible.tasks[0].task.title,
        "later edit before the refresh deadline"
    );
    assert!(!visible.tasks[0].waiting);
    assert_eq!(fixture.step("work", later(140)), SyncStep::Idle);
    assert_eq!(fixture.gateway.writes().len(), before + 2);
}

fn exercise_project_pause(
    fixture: &Fixture,
    block: impl FnOnce(),
    unblock: impl FnOnce(),
    expected_reason: &str,
) {
    fixture.gateway.route(&fixture.server);
    let first = draft("queued title 0");
    let tasks: Vec<_> = std::iter::once(first.clone())
        .chain(
            (1..4).map(|number| fixture.create("work", draft(&format!("server title {number}")))),
        )
        .collect();
    let titles: BTreeMap<_, _> = tasks
        .iter()
        .enumerate()
        .map(|(number, task)| (task.uid.clone(), format!("queued title {number}")))
        .collect();
    fixture.enqueue("work", TaskChange::create(first));
    for task in &tasks[1..] {
        fixture.enqueue(
            "work",
            edit(task, |next| next.title = titles[&task.uid].clone()),
        );
    }
    let before = fixture.gateway.writes().len();
    fixture.gateway.lose_answer("PUT");
    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    assert_eq!(fixture.task(&tasks[0].uid).title, titles[&tasks[0].uid]);
    fixture.gateway.route(&fixture.server);
    block();

    let check_waiting = || {
        let queue = fixture.queue();
        let projected = outbox::read_project(&queue, &fixture.project("work")).unwrap();
        assert_eq!(projected.tasks.len(), tasks.len());
        for row in projected.tasks {
            assert!(row.waiting);
            assert_eq!(row.task.title, titles[&row.task.uid]);
        }
        assert!(queue.problems().unwrap().is_empty());
    };
    for (now, next) in [(11, 12), (12, 14)] {
        let step = fixture.step("work", later(now));
        let SyncStep::Blocked { reason, retry_at } = step else {
            panic!("expected a paused project, got {step:?}");
        };
        assert!(reason.contains(expected_reason), "{reason}");
        assert_eq!(retry_at, later(next).as_millisecond());
        let requests = fixture.gateway.state.lock().unwrap().requests;
        assert_eq!(
            fixture.step("work", later(next - 1)),
            SyncStep::RetryAt(retry_at)
        );
        assert_eq!(fixture.gateway.state.lock().unwrap().requests, requests);
        check_waiting();
    }

    unblock();
    for _ in &tasks {
        assert_eq!(fixture.step("work", later(14)), SyncStep::Progress);
    }
    assert_eq!(fixture.step("work", later(14)), SyncStep::Idle);
    let queue = fixture.queue();
    assert!(queue.problems().unwrap().is_empty());
    let writes = fixture.gateway.writes();
    assert_eq!(writes.len() - before, tasks.len() + 1);
    assert!(writes[before].starts_with("POST "));
    for task in &tasks {
        let suffix = task.uid.as_str();
        assert_eq!(fixture.task(&task.uid).title, titles[&task.uid]);
        assert_eq!(
            writes[before..]
                .iter()
                .filter(|write| write.starts_with("PUT ") && write.ends_with(suffix))
                .count(),
            1
        );
    }
}

#[test]
fn rejected_credentials_pause_the_project_without_consuming_changes() {
    for kind in [BackendKind::Markdown, BackendKind::LocalDb] {
        let fixture = Fixture::new(kind);
        exercise_project_pause(
            &fixture,
            || fixture.token("wrong-test-token"),
            || fixture.token(TOKEN),
            "authentication failed",
        );
    }
}

#[test]
fn unreadable_server_project_config_pauses_the_project_without_consuming_changes() {
    for (kind, path) in [
        (BackendKind::Markdown, "work/project.toml"),
        (BackendKind::LocalDb, "work.toml"),
    ] {
        let fixture = Fixture::new(kind);
        let path = fixture.storage.path().join(path);
        let config = fs::read(&path).unwrap();
        exercise_project_pause(
            &fixture,
            || fs::write(&path, "[project").unwrap(),
            || fs::write(&path, &config).unwrap(),
            "the project's configuration cannot be read",
        );
    }
}

#[test]
fn retry_recovers_the_recorded_creation_after_the_project_is_shared_again() {
    for kind in [BackendKind::Markdown, BackendKind::LocalDb] {
        let fixture = Fixture::new(kind);
        fixture.gateway.route(&fixture.server);
        let task = draft("created once");
        let id = fixture.enqueue("work", TaskChange::create(task.clone()));
        fixture.gateway.state.lock().unwrap().fail_reply = true;
        assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
        assert_eq!(
            fixture.step("work", later(10)),
            SyncStep::RetryAt(later(11).as_millisecond())
        );
        let key = fixture.task(&task.uid).key;
        fixture.gateway.route(&fixture.server);

        let config = fixture.hide_work();
        assert_eq!(fixture.step("work", later(11)), SyncStep::Progress);
        let queue = fixture.queue();
        let problems = queue.problems().unwrap();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].id, id);
        assert_eq!(
            problems[0].reason,
            "the project is no longer shared by the server"
        );
        assert_eq!(problems[0].retry_action, Some(ProblemResolution::Retry));

        fs::write(fixture.storage.path().join("config.toml"), config).unwrap();
        assert_eq!(
            queue.resolve(&id, ProblemResolution::Retry).unwrap(),
            Some(id)
        );
        assert_eq!(fixture.step("work", later(12)), SyncStep::Progress);
        assert_eq!(fixture.step("work", later(12)), SyncStep::Idle);
        assert!(queue.problems().unwrap().is_empty());
        assert_eq!(fixture.task(&task.uid).key, key);
        assert_eq!(
            fixture
                .gateway
                .writes()
                .iter()
                .map(|request| request.split_whitespace().next().unwrap())
                .collect::<Vec<_>>(),
            ["POST", "PUT"]
        );
    }
}

#[test]
fn retry_keeps_the_first_reservation_if_the_project_is_hidden_during_the_write() {
    let fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let task = draft("keep the reserved number");
    let id = fixture.enqueue("work", TaskChange::create(task.clone()));
    fixture.enqueue(
        "work",
        edit(&task, |task| {
            task.title = "later edit after unsharing".into()
        }),
    );
    let mut child = draft("link to the pending creation");
    child.parent = Some(task.uid.clone());
    fixture.enqueue("other", TaskChange::create(child.clone()));
    let (arrived, proceed) = fixture.gateway.gate("PUT", task.uid.as_str(), false);
    let mut sender = Sender::start(&fixture, later(10));
    arrived.recv_timeout(DEADLINE).unwrap();
    let config = fixture.hide_work();
    proceed.send(true).unwrap();
    sender.asserts_step(SyncStep::Progress);

    let queue = fixture.queue();
    let problems = queue.problems().unwrap();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].id, id);
    assert_eq!(problems[0].retry_action, Some(ProblemResolution::Retry));
    assert_eq!(fixture.step("work", later(10)), SyncStep::WaitingForLink);
    assert_eq!(fixture.step("other", later(10)), SyncStep::WaitingForLink);
    assert_eq!(queue.problems().unwrap().len(), 1);
    fs::write(fixture.storage.path().join("config.toml"), config).unwrap();
    assert_eq!(
        queue.resolve(&id, ProblemResolution::Retry).unwrap(),
        Some(id)
    );
    assert_eq!(fixture.step("work", later(11)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(11)), SyncStep::Progress);
    assert_eq!(fixture.step("other", later(11)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(11)), SyncStep::Idle);
    assert!(queue.problems().unwrap().is_empty());
    let saved = fixture.task(&task.uid);
    assert_eq!(saved.key.number, 1);
    assert_eq!(saved.title, "later edit after unsharing");
    assert_eq!(
        fixture
            .server
            .project("other")
            .get(child.uid)
            .unwrap()
            .unwrap()
            .parent,
        Some(task.uid)
    );
    assert_eq!(
        fixture
            .gateway
            .writes()
            .iter()
            .map(|request| request.split_whitespace().next().unwrap())
            .collect::<Vec<_>>(),
        ["POST", "PUT", "PUT", "PUT", "POST", "PUT"]
    );
}

#[test]
fn a_workflow_refusal_after_a_confirmed_unsent_creation_can_be_retried() {
    let mut fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let mut task = draft("creation without a hold reason");
    task.state = "blocked".into();
    let id = fixture.enqueue("work", TaskChange::create(task.clone()));
    fixture.refuse_write_connection("POST", "/next-key", later(10));
    assert_eq!(fixture.step("work", later(11)), SyncStep::Progress);

    let queue = fixture.queue();
    let issues = queue.problems().unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].id, id);
    assert_eq!(issues[0].retry_action, Some(ProblemResolution::Retry));
    assert!(issues[0].reason.contains("hold_reason"));
    let path = fixture.storage.path().join("work.toml");
    let updated = fs::read_to_string(&path)
        .unwrap()
        .replace("require_hold_reason = true", "require_hold_reason = false");
    fs::write(path, updated).unwrap();
    assert_eq!(
        queue.resolve(&id, ProblemResolution::Retry).unwrap(),
        Some(id)
    );
    assert_eq!(fixture.step("work", later(12)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(12)), SyncStep::Idle);
    assert!(queue.problems().unwrap().is_empty());
    assert_eq!(fixture.task(&task.uid).key.number, 1);
}

#[test]
fn an_oversized_edit_becomes_a_problem_and_the_next_change_proceeds() {
    let fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let first = fixture.create("work", draft("oversized edit"));
    let second = fixture.create("work", draft("another task"));
    let id = fixture.enqueue(
        "work",
        edit(&first, |task| task.body = "x".repeat(MAX_REQUEST_BODY)),
    );
    fixture.enqueue(
        "work",
        edit(&second, |task| task.title = "kept going".into()),
    );
    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    let queue = fixture.queue();
    let problems = queue.problems().unwrap();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].id, id);
    assert!(problems[0].reason.contains("request body exceeds"));
    assert!(fixture.task(&first.uid).body.is_empty());
    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(10)), SyncStep::Idle);
    assert_eq!(fixture.task(&second.uid).title, "kept going");
}

#[test]
fn repeated_write_resets_pause_only_that_change_and_retry_starts_over() {
    let fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let task = fixture.create("work", draft("server title"));
    let second = fixture.create("work", draft("second"));
    let third = fixture.create("work", draft("third"));
    let id = fixture.enqueue(
        "work",
        edit(&task, |task| task.title = "queued title".into()),
    );
    fixture.enqueue(
        "work",
        edit(&second, |task| task.title = "second saved".into()),
    );
    fixture.enqueue(
        "work",
        edit(&third, |task| task.title = "third saved".into()),
    );
    let before = fixture.gateway.writes().len();
    fixture.gateway.state.lock().unwrap().reset_put = Some(task.uid.clone());

    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    assert_eq!(fixture.task(&second.uid).title, "second saved");
    assert_eq!(fixture.task(&third.uid).title, "third saved");
    fixture.enqueue(
        "work",
        edit(&task, |task| task.tags.push("later edit".into())),
    );
    assert_eq!(
        fixture.step("work", later(10)),
        SyncStep::RetryAt(later(11).as_millisecond())
    );

    for (now, next) in [(11, 13), (13, 17), (17, 25), (25, 41), (41, 73), (73, 133)] {
        assert_eq!(fixture.step("work", later(now)), SyncStep::Progress);
        let step = fixture.step("work", later(now));
        assert_eq!(
            step,
            SyncStep::RetryAt(later(next).as_millisecond()),
            "after retry at {now}, {} resets, problems {:?}",
            fixture.gateway.state.lock().unwrap().resets,
            fixture.queue().problems().unwrap()
        );
        assert!(fixture.queue().problems().unwrap().is_empty());
    }

    assert_eq!(fixture.step("work", later(133)), SyncStep::Progress);
    assert_eq!(fixture.gateway.state.lock().unwrap().resets, 8);
    assert_eq!(fixture.task(&task.uid).title, "server title");
    assert!(fixture.task(&task.uid).tags.is_empty());
    let queue = fixture.queue();
    let problems = queue.problems().unwrap();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].id, id);
    assert_eq!(problems[0].retry_action, Some(ProblemResolution::Retry));
    assert!(
        problems[0]
            .reason
            .starts_with("the server did not confirm this change after several attempts.")
    );
    assert!(
        problems[0]
            .reason
            .contains("The last error was backend unavailable:"),
        "{}",
        problems[0].reason
    );

    fixture.gateway.state.lock().unwrap().reset_put = None;
    assert_eq!(fixture.step("work", later(134)), SyncStep::Progress);
    assert_eq!(fixture.task(&task.uid).tags, ["later edit"]);
    assert_eq!(
        queue.resolve(&id, ProblemResolution::Retry).unwrap(),
        Some(id)
    );
    fixture.gateway.state.lock().unwrap().reset_put = Some(task.uid.clone());
    assert_eq!(fixture.step("work", later(135)), SyncStep::Progress);
    assert_eq!(
        fixture.step("work", later(135)),
        SyncStep::RetryAt(later(136).as_millisecond())
    );
    assert!(queue.problems().unwrap().is_empty());

    fixture.gateway.state.lock().unwrap().reset_put = None;
    assert_eq!(fixture.step("work", later(136)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(136)), SyncStep::Idle);
    let saved = fixture.task(&task.uid);
    assert_eq!(saved.title, "queued title");
    assert_eq!(saved.tags, ["later edit"]);
    assert_eq!(fixture.gateway.writes().len(), before + 4);
}

#[test]
fn confirmed_unsent_connections_count_three_toward_the_write_limit() {
    let mut fixture = Fixture::new(BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let task = fixture.create("work", draft("connection refused title"));
    let id = fixture.enqueue(
        "work",
        edit(&task, |task| task.title = "queued title".into()),
    );
    for (now, next) in [(10, 11), (11, 19)] {
        fixture.refuse_write_connection("GET", task.uid.as_str(), later(now));
        assert_eq!(
            fixture.step("work", later(now)),
            SyncStep::RetryAt(later(next).as_millisecond())
        );
        assert!(fixture.queue().problems().unwrap().is_empty());
    }
    fixture.refuse_write_connection("GET", task.uid.as_str(), later(19));
    let queue = fixture.queue();
    let problems = queue.problems().unwrap();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].id, id);
    assert_eq!(problems[0].retry_action, Some(ProblemResolution::Retry));
    assert!(
        problems[0]
            .reason
            .contains("backend unavailable before sending the write")
    );

    external_edit(&fixture, &task, |task| task.updated = later(20));
    assert_eq!(
        queue.resolve(&id, ProblemResolution::Retry).unwrap(),
        Some(id)
    );
    assert_eq!(fixture.step("work", later(21)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(21)), SyncStep::Idle);
    assert_eq!(fixture.task(&task.uid).title, "queued title");
    assert_eq!(fixture.gateway.writes().len(), 1);
}

#[test]
fn projected_reads_apply_fifty_changes_to_a_thousand_cached_tasks() {
    let fixture = Fixture::new(BackendKind::LocalDb);
    let project = fixture.project("work");
    let index =
        cadet_store_sqlite::SqliteIndex::open(&fixture.client.path().join("index.db")).unwrap();
    index
        .bind_source(&project.id, &project.location(), None)
        .unwrap();
    let tasks: Vec<_> = (1..=1000)
        .map(|number| {
            let mut task = draft("unchanged");
            task.key.number = number;
            task
        })
        .collect();
    index.cache_upsert_tasks(&project.id, &tasks).unwrap();
    let queue = fixture.queue();
    let unmodified = measure_projection(&queue, &project, 0);
    for task in &tasks[..50] {
        queue
            .enqueue(
                &fixture.target("work"),
                edit(task, |task| task.title = "waiting".into()),
            )
            .unwrap();
    }
    let with_queue = measure_projection(&queue, &project, 50);
    println!(
        "1,000-task projected read (median of 25): {unmodified:?} without changes, {with_queue:?} with 50 changes"
    );
}

fn measure_projection(queue: &Outbox, project: &Project, changed: usize) -> Duration {
    let mut samples: Vec<_> = (0..25)
        .map(|_| {
            let start = Instant::now();
            let snapshot = outbox::read_project(queue, project).unwrap();
            let elapsed = start.elapsed();
            assert_eq!(snapshot.tasks.len(), 1000);
            assert_eq!(
                snapshot
                    .tasks
                    .iter()
                    .filter(|row| row.waiting && row.task.title == "waiting")
                    .count(),
                changed
            );
            elapsed
        })
        .collect();
    samples.sort_unstable();
    samples[samples.len() / 2]
}

#[test]
fn queued_delete_retries_after_busy_server_response() {
    let fixture = Fixture::new(BackendKind::Markdown);
    fixture.gateway.route(&fixture.server);
    let saved = fixture.create("work", draft("delete after busy"));
    let change = fixture.enqueue("work", TaskChange::delete(saved.clone()));

    fixture.gateway.state.lock().unwrap().busy_delete = true;
    assert_eq!(
        fixture.step("work", later(10)),
        SyncStep::RetryAt(later(11).as_millisecond())
    );
    let queue = fixture.queue();
    assert!(queue.problems().unwrap().is_empty());
    let waiting = queue.waiting_changes().unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].id, change);
    assert!(waiting[0].can_take_back);
    assert_eq!(fixture.task(&saved.uid).uid, saved.uid);

    assert_eq!(fixture.step("work", later(11)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(11)), SyncStep::Idle);
    assert!(queue.problems().unwrap().is_empty());
    assert!(queue.waiting_changes().unwrap().is_empty());
    assert_eq!(fixture.server.project("work").get(saved.uid).unwrap(), None);
}

#[test]
fn queued_markdown_delete_refuses_when_local_db_peer_depends_on_it() {
    let fixture = Fixture::with_backends(BackendKind::Markdown, BackendKind::LocalDb);
    fixture.gateway.route(&fixture.server);
    let target = fixture.create("work", draft("referenced by local-db peer"));
    let mut dependent = draft("depends on work");
    dependent.depends_on = vec![target.uid.as_str().into()];
    let dependent = fixture.create("other", dependent);

    let delete_id = fixture.enqueue("work", TaskChange::delete(target.clone()));
    assert_eq!(fixture.step("work", later(10)), SyncStep::Progress);
    let queue = fixture.queue();
    let problems = queue.problems().unwrap();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].id, delete_id);
    assert_eq!(problems[0].retry_action, Some(ProblemResolution::Retry));
    assert!(
        problems[0].reason.contains("other") && problems[0].reason.contains("depends on it"),
        "unexpected refusal: {}",
        problems[0].reason
    );
    assert_eq!(fixture.task(&target.uid).uid, target.uid);

    let mut unlinked = dependent.clone();
    unlinked.updated = later(11);
    unlinked.depends_on.clear();
    fixture
        .server
        .project("other")
        .put(unlinked, Some(revision(&dependent)), PutOptions::default())
        .unwrap();
    assert!(
        queue
            .resolve(&delete_id, ProblemResolution::Retry)
            .unwrap()
            .is_some()
    );
    assert_eq!(fixture.step("work", later(11)), SyncStep::Progress);
    assert_eq!(fixture.step("work", later(11)), SyncStep::Idle);
    assert!(queue.problems().unwrap().is_empty());
    assert_eq!(
        fixture.server.project("work").get(target.uid).unwrap(),
        None
    );
}

#[test]
fn identity_bound_outbox_blocks_credential_switch_and_allows_same_identity_rotation() {
    let client = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let work_dir = storage.path().join("work");
    fs::create_dir(&work_dir).unwrap();
    fs::write(
        work_dir.join("project.toml"),
        "[project]\nid = \"work\"\nname = \"work\"\nprefix = \"WRK\"\n\n[workflow]\nstates = [\"todo\", \"working\", \"blocked\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    fs::write(
        storage.path().join("config.toml"),
        format!(
            "[projects.work]\nbackend = \"markdown\"\npath = {:?}\n",
            work_dir.display().to_string()
        ),
    )
    .unwrap();

    let policy = IdentitiesPolicy {
        retired: vec![],
        identities: vec![
            IdentityRule {
                id: "alice".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["TOK_ALICE_1".into(), "TOK_ALICE_2".into()],
            },
            IdentityRule {
                id: "bob".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["TOK_BOB".into()],
            },
            IdentityRule {
                id: "sync-bot".into(),
                kind: ActorKind::Automated,
                token_envs: vec!["TOK_BOT".into()],
            },
        ],
    };
    let auth = AuthRegistry::from_policy(Some(TOKEN), &policy, |k| match k {
        "TOK_ALICE_1" => Some("alice-laptop-tok-001".into()),
        "TOK_ALICE_2" => Some("alice-desktop-tok-002".into()),
        "TOK_BOB" => Some("bob-laptop-tok-003".into()),
        "TOK_BOT" => Some("bot-runner-tok-004".into()),
        _ => None,
    })
    .unwrap();
    let server = Server::start_with_auth(storage.path(), auth);
    let gateway = Gateway::new();
    gateway.route(&server);

    let mut reg = Registry::load_from(client.path().to_path_buf()).unwrap();
    reg.update(|reg| reg.put_source(SOURCE, &source(&gateway.url()), false))
        .unwrap();
    let project = reg.source_project(SOURCE, "work").unwrap();
    let queue = Outbox::open(client.path()).unwrap();

    let alice_target = outbox::target_for_identity(&project, Some("alice")).unwrap();
    let bob_target = outbox::target_for_identity(&project, Some("bob")).unwrap();
    let legacy_target = outbox::target(&project).unwrap();
    assert_ne!(alice_target, bob_target);
    assert_ne!(alice_target, legacy_target);

    let alice_task = draft("alice queued task");
    let alice_uid = alice_task.uid.clone();
    let alice_change = queue
        .enqueue(&alice_target, TaskChange::create(alice_task))
        .unwrap();
    let bob_view = outbox::read_project_for_identity(&queue, &project, Some("bob")).unwrap();
    assert!(bob_view.tasks.is_empty());
    let alice_view = outbox::read_project_for_identity(&queue, &project, Some("alice")).unwrap();
    assert_eq!(alice_view.tasks.len(), 1);
    assert_eq!(alice_view.tasks[0].task.uid, alice_uid);

    for (switched_token, expected_fragment) in [
        ("bob-laptop-tok-003", "identity `bob`"),
        ("bot-runner-tok-004", "identity `sync-bot`"),
        (TOKEN, "shared or unidentified login"),
    ] {
        credentials::save_source_token(client.path(), SOURCE, &gateway.url(), switched_token)
            .unwrap();
        let step = outbox::sync_project(&queue, &alice_target, later(1), &|_| {}).unwrap();
        assert_eq!(step, SyncStep::Progress, "{switched_token}");
        let problem = queue
            .problems()
            .unwrap()
            .into_iter()
            .find(|p| p.id == alice_change)
            .unwrap();
        assert!(
            problem.reason.contains(expected_fragment),
            "{switched_token}: {}",
            problem.reason
        );
        assert!(gateway.writes().is_empty(), "{switched_token} wrote!");
        assert!(
            server
                .project("work")
                .get(alice_uid.clone())
                .unwrap()
                .is_none()
        );
        queue
            .resolve(&alice_change, ProblemResolution::Retry)
            .unwrap();
    }

    credentials::save_source_token(client.path(), SOURCE, &gateway.url(), "revoked-token-xyz")
        .unwrap();
    assert!(matches!(
        outbox::sync_project(&queue, &alice_target, later(2), &|_| {}).unwrap(),
        SyncStep::Blocked { .. }
    ));
    assert!(gateway.writes().is_empty());

    fs::remove_file(credentials::path(client.path())).unwrap();
    let missing_step = outbox::sync_project(&queue, &alice_target, later(20), &|_| {}).unwrap();
    assert!(
        matches!(
            &missing_step,
            SyncStep::Blocked { reason, .. } if reason.contains("no token found")
        ),
        "{missing_step:?}"
    );
    assert!(queue.problems().unwrap().is_empty());

    credentials::save_source_token(
        client.path(),
        SOURCE,
        "http://other.example:9999",
        "alice-desktop-tok-002",
    )
    .unwrap();
    let mismatched_token_step =
        outbox::sync_project(&queue, &alice_target, later(60), &|_| {}).unwrap();
    assert!(
        matches!(
            &mismatched_token_step,
            SyncStep::Blocked { reason, .. } if reason.contains("other.example:9999")
        ),
        "{mismatched_token_step:?}"
    );
    assert!(queue.problems().unwrap().is_empty());

    credentials::save_source_token(
        client.path(),
        SOURCE,
        &gateway.url(),
        "alice-desktop-tok-002",
    )
    .unwrap();
    assert_eq!(
        outbox::sync_project(&queue, &alice_target, later(200), &|_| {}).unwrap(),
        SyncStep::Progress
    );
    assert_eq!(
        outbox::sync_project(&queue, &alice_target, later(200), &|_| {}).unwrap(),
        SyncStep::Idle
    );
    assert_eq!(
        server
            .project("work")
            .get(alice_uid)
            .unwrap()
            .unwrap()
            .title,
        "alice queued task"
    );

    let legacy_task = draft("legacy queued task");
    let legacy_uid = legacy_task.uid.clone();
    let legacy_change = queue
        .enqueue(&legacy_target, TaskChange::create(legacy_task))
        .unwrap();
    assert_eq!(
        outbox::sync_project(&queue, &legacy_target, later(201), &|_| {}).unwrap(),
        SyncStep::Progress
    );
    let legacy_problem = queue
        .problems()
        .unwrap()
        .into_iter()
        .find(|p| p.id == legacy_change)
        .unwrap();
    assert!(
        legacy_problem
            .reason
            .contains("does not match the earlier shared login"),
        "{}",
        legacy_problem.reason
    );
    assert!(server.project("work").get(legacy_uid).unwrap().is_none());

    let new_gateway = Gateway::new();
    let env_change = queue
        .enqueue(
            &alice_target,
            TaskChange::create(draft("env address change")),
        )
        .unwrap();
    let mut env_source = source(&new_gateway.url());
    env_source.token_env = Some("CADET_TEST_OUTBOX_ENV_TOKEN".into());
    reg.update(|reg| reg.put_source(SOURCE, &env_source, true))
        .unwrap();
    assert_eq!(
        outbox::sync_project(&queue, &alice_target, later(202), &|_| {}).unwrap(),
        SyncStep::Progress
    );
    let address_problem = queue
        .problems()
        .unwrap()
        .into_iter()
        .find(|p| p.id == env_change)
        .unwrap();
    assert!(
        address_problem.reason.contains("has changed its address"),
        "{}",
        address_problem.reason
    );
    assert_eq!(new_gateway.state.lock().unwrap().requests, 0);
}

#[test]
fn explicit_remote_outbox_enforces_identity_binding_rotation_and_target_changes() {
    let client = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let work_dir = storage.path().join("work");
    fs::create_dir(&work_dir).unwrap();
    fs::write(
        work_dir.join("project.toml"),
        "[project]\nid = \"work\"\nname = \"work\"\nprefix = \"WRK\"\n\n[workflow]\nstates = [\"todo\", \"working\", \"blocked\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    fs::write(
        storage.path().join("config.toml"),
        format!(
            "[projects.work]\nbackend = \"markdown\"\npath = {:?}\n",
            work_dir.display().to_string()
        ),
    )
    .unwrap();

    let policy = IdentitiesPolicy {
        retired: vec![],
        identities: vec![
            IdentityRule {
                id: "alice".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["TOK_ALICE_1".into(), "TOK_ALICE_2".into()],
            },
            IdentityRule {
                id: "bob".into(),
                kind: ActorKind::Individual,
                token_envs: vec!["TOK_BOB".into()],
            },
        ],
    };
    let auth = AuthRegistry::from_policy(Some(TOKEN), &policy, |k| match k {
        "TOK_ALICE_1" => Some("explicit-alice-tok-1".into()),
        "TOK_ALICE_2" => Some("explicit-alice-tok-2".into()),
        "TOK_BOB" => Some("explicit-bob-tok-3".into()),
        _ => None,
    })
    .unwrap();
    let server = Server::start_with_auth(storage.path(), auth);
    let gateway = Gateway::new();
    gateway.route(&server);

    let mut reg = Registry::load_from(client.path().to_path_buf()).unwrap();
    let orders = Project {
        id: "orders".into(),
        backend: BackendKind::Remote,
        url: Some(gateway.url()),
        remote_project: Some("work".into()),
        path: None,
        place: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    };
    reg.upsert_project(orders.clone());
    reg.save().unwrap();
    let queue = Outbox::open(client.path()).unwrap();

    let alice_target = outbox::target_for_identity(&orders, Some("alice")).unwrap();
    let bob_target = outbox::target_for_identity(&orders, Some("bob")).unwrap();
    assert_eq!(outbox::client_project_id(&alice_target), "orders");
    assert_ne!(alice_target, bob_target);
    assert_ne!(alice_target, outbox::target(&orders).unwrap());

    let task = draft("explicit alice task");
    let uid = task.uid.clone();
    let change_id = queue
        .enqueue(&alice_target, TaskChange::create(task))
        .unwrap();
    assert_eq!(
        outbox::read_project_for_target(&queue, &orders, &alice_target)
            .unwrap()
            .tasks
            .len(),
        1
    );
    assert!(
        outbox::read_project_for_target(&queue, &orders, &bob_target)
            .unwrap()
            .tasks
            .is_empty()
    );
    assert!(
        outbox::read_task_for_target(&queue, &orders, &alice_target, &uid)
            .unwrap()
            .0
            .is_some()
    );

    credentials::save_project_token(
        client.path(),
        "orders",
        &gateway.url(),
        "explicit-bob-tok-3",
    )
    .unwrap();
    assert_eq!(
        outbox::sync_project(&queue, &alice_target, later(10), &|_| {}).unwrap(),
        SyncStep::Progress
    );
    let bob_problem = queue
        .problems()
        .unwrap()
        .into_iter()
        .find(|p| p.id == change_id)
        .unwrap();
    assert!(
        bob_problem
            .reason
            .contains("remote project `orders` now authenticates as identity `bob`"),
        "{}",
        bob_problem.reason
    );
    assert!(server.project("work").get(uid.clone()).unwrap().is_none());

    credentials::save_project_token(
        client.path(),
        "orders",
        &gateway.url(),
        "explicit-alice-tok-2",
    )
    .unwrap();
    let rotated_task = draft("explicit alice rotated");
    let rotated_uid = rotated_task.uid.clone();
    queue
        .enqueue(&alice_target, TaskChange::create(rotated_task))
        .unwrap();
    assert_eq!(
        outbox::sync_project(&queue, &alice_target, later(20), &|_| {}).unwrap(),
        SyncStep::Progress
    );
    assert_eq!(
        server
            .project("work")
            .get(rotated_uid)
            .unwrap()
            .unwrap()
            .title,
        "explicit alice rotated"
    );

    let other_gateway = Gateway::new();
    let moved_id = queue
        .enqueue(&alice_target, TaskChange::create(draft("moved explicit")))
        .unwrap();
    let mut repointed = orders;
    repointed.url = Some(other_gateway.url());
    reg.upsert_project(repointed);
    reg.save().unwrap();
    assert_eq!(
        outbox::sync_project(&queue, &alice_target, later(30), &|_| {}).unwrap(),
        SyncStep::Progress
    );
    let target_problem = queue
        .problems()
        .unwrap()
        .into_iter()
        .find(|p| p.id == moved_id)
        .unwrap();
    assert!(
        target_problem
            .reason
            .contains("remote project `orders` has changed its target"),
        "{}",
        target_problem.reason
    );
    assert_eq!(other_gateway.state.lock().unwrap().requests, 0);
}

#[test]
fn source_and_explicit_remote_edits_clear_active_targets() {
    let fixture = Fixture::new(BackendKind::Markdown);
    fixture.gateway.route(&fixture.server);
    let queue = fixture.queue();
    let work = fixture.project("work");
    let other = fixture.project("other");
    let work_base = outbox::target(&work).unwrap();
    let other_base = outbox::target(&other).unwrap();
    let work_alice = outbox::target_for_identity(&work, Some("alice")).unwrap();
    let other_alice = outbox::target_for_identity(&other, Some("alice")).unwrap();

    let mut reg = Registry::load_from(fixture.client.path().to_path_buf()).unwrap();
    cadet_sources::refresh_source(&reg, SOURCE, 10, &|_| {}).unwrap();
    let seed = || {
        queue.record_project_target(&work_alice, true).unwrap();
        queue.record_project_target(&other_alice, true).unwrap();
    };

    seed();
    cadet_sources::replace_source_token(&mut reg, SOURCE, TOKEN.into(), 20, &|_| {}).unwrap();
    assert_eq!(queue.project_target_state(&work_base).unwrap(), None);
    assert_eq!(queue.project_target_state(&other_base).unwrap(), None);

    seed();
    let checked = cadet_sources::check_source(
        &reg,
        SOURCE,
        source(&fixture.gateway.url()),
        Some(TOKEN.into()),
        true,
        &|_| {},
    )
    .unwrap();
    cadet_sources::save_source(&mut reg, &checked, 30).unwrap();
    assert_eq!(queue.project_target_state(&work_base).unwrap(), None);
    assert_eq!(queue.project_target_state(&other_base).unwrap(), None);

    seed();
    let _restore = fixture.hide_work();
    cadet_sources::refresh_source(&reg, SOURCE, 40, &|_| {}).unwrap();
    cadet_sources::forget_project(&mut reg, &format!("{SOURCE}/work"), |_, _| {}).unwrap();
    assert_eq!(queue.project_target_state(&work_base).unwrap(), None);
    assert_eq!(
        queue.project_target_state(&other_base).unwrap(),
        Some((other_alice.clone(), true))
    );

    cadet_sources::remove_source(&mut reg, SOURCE, |_, _| {}).unwrap();
    assert_eq!(queue.project_target_state(&other_base).unwrap(), None);

    let explicit = Project {
        id: "orders".into(),
        backend: BackendKind::Remote,
        url: Some(fixture.gateway.url()),
        remote_project: Some("work".into()),
        path: None,
        place: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    };
    let explicit_base = outbox::target(&explicit).unwrap();
    let explicit_alice = outbox::target_for_identity(&explicit, Some("alice")).unwrap();
    queue.record_project_target(&explicit_alice, true).unwrap();
    queue.record_project_target(&other_alice, true).unwrap();
    outbox::clear_explicit_project_active_target(fixture.client.path(), "orders").unwrap();
    assert_eq!(queue.project_target_state(&explicit_base).unwrap(), None);
    assert_eq!(
        queue.project_target_state(&other_base).unwrap(),
        Some((other_alice, true))
    );
}

#[test]
fn pending_for_identity_and_remote_undo_outbox_check_scope_targets_and_distinguish_errors() {
    let remote_project = |id: &str, remote_id: &str| Project {
        id: id.into(),
        backend: BackendKind::Remote,
        url: Some("https://example.test".into()),
        remote_project: Some(remote_id.into()),
        path: None,
        place: None,
        token_env: None,
        source: Some("team".into()),
        dirs: Vec::new(),
    };
    let work = remote_project("team/work", "work");
    let other = remote_project("team/other", "other");

    let missing_home = tempfile::tempdir().unwrap();
    assert_eq!(
        outbox::pending_for_identity(missing_home.path(), &work, Some("alice")).unwrap(),
        cadet_app::outbox::PendingProjectChanges::default()
    );
    outbox::check_remote_undo_outbox(missing_home.path(), &work, "alice").unwrap();
    assert!(!missing_home.path().join("outbox").exists());

    let file_home = tempfile::tempdir().unwrap();
    fs::write(file_home.path().join("outbox"), b"not a directory").unwrap();
    assert!(matches!(
        outbox::pending_for_identity(file_home.path(), &work, Some("alice")),
        Err(cadet_app::outbox::OutboxError::Io(_))
    ));
    assert!(outbox::check_remote_undo_outbox(file_home.path(), &work, "alice").is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        struct RestoreMode(std::path::PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            }
        }
        let denied_home = tempfile::tempdir().unwrap();
        let outbox_dir = denied_home.path().join("outbox");
        fs::create_dir(&outbox_dir).unwrap();
        fs::set_permissions(&outbox_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let _guard = RestoreMode(outbox_dir);
        assert!(matches!(
            outbox::pending_for_identity(denied_home.path(), &work, Some("alice")),
            Err(cadet_app::outbox::OutboxError::Io(_))
        ));
        assert!(outbox::check_remote_undo_outbox(denied_home.path(), &work, "alice").is_err());
    }

    let corrupt_home = tempfile::tempdir().unwrap();
    let corrupt_queue = Outbox::open(corrupt_home.path()).unwrap();
    drop(corrupt_queue);
    fs::write(
        corrupt_home.path().join("outbox/changes.sqlite3"),
        b"corrupt outbox bytes",
    )
    .unwrap();
    assert!(matches!(
        outbox::pending_for_identity(corrupt_home.path(), &work, Some("alice")),
        Err(cadet_app::outbox::OutboxError::Located { .. })
    ));
    assert!(outbox::check_remote_undo_outbox(corrupt_home.path(), &work, "alice").is_err());

    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("config.toml"), "").unwrap();
    let queue = Outbox::open(home.path()).unwrap();
    let alice_work = outbox::target_for_identity(&work, Some("alice")).unwrap();
    let alice_other = outbox::target_for_identity(&other, Some("alice")).unwrap();
    let bob_work = outbox::target_for_identity(&work, Some("bob")).unwrap();

    queue
        .enqueue(&alice_other, TaskChange::create(draft("other project")))
        .unwrap();
    queue
        .enqueue(&bob_work, TaskChange::create(draft("bob edit")))
        .unwrap();
    outbox::check_remote_undo_outbox(home.path(), &work, "alice").unwrap();

    let wait_id = queue
        .enqueue(&alice_work, TaskChange::create(draft("alice queued")))
        .unwrap();
    assert_eq!(
        outbox::check_remote_undo_outbox(home.path(), &work, "alice").unwrap_err(),
        outbox::WAITING_UNDO_REFUSAL
    );
    outbox::check_remote_undo_outbox(home.path(), &other, "bob").unwrap();
    outbox::check_remote_undo_outbox(home.path(), &work, "charlie").unwrap();

    assert_eq!(
        outbox::sync_project(&queue, &alice_work, later(10), &|_| {}).unwrap(),
        SyncStep::Progress
    );
    assert_eq!(
        outbox::pending_for_identity(home.path(), &work, Some("alice")).unwrap(),
        cadet_app::outbox::PendingProjectChanges {
            waiting: false,
            problems: true,
        }
    );
    assert_eq!(
        outbox::check_remote_undo_outbox(home.path(), &work, "alice").unwrap_err(),
        outbox::PROBLEMS_UNDO_REFUSAL
    );
    outbox::check_remote_undo_outbox(home.path(), &work, "charlie").unwrap();

    queue.resolve(&wait_id, ProblemResolution::Drop).unwrap();
    outbox::check_remote_undo_outbox(home.path(), &work, "alice").unwrap();
    assert_eq!(queue.waiting_changes().unwrap().len(), 2);
}
