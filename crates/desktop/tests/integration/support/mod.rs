pub mod desk;
pub mod preferences;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse as _, Response};
use cadet_backend_local_db::{LocalDbBackend, Place};
use cadet_registry::{BackendKind, Project, Registry};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

pub const TOKEN: &str = "desktop-sources-test-token";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Serve,
    Legacy,
    // Accepts requests and never answers.
    Silent,
    // Accepts requests and answers once the mode is another one.
    Held,
    Reject,
    // Answers 503 for the project `work` alone.
    WorkBusy,
    WorkPutHeld,
    Delayed,
    LoseWriteAnswer,
    // Stores a new task and never says so.
    CreateUnanswered,
    // Stores a new task, fails the PUT answer, and withholds the read-back GET.
    CreateAndReadbackUnanswered,
}

struct Server {
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        let _ = self.thread.take().unwrap().join();
    }
}

// By default the server serves `work` (Markdown) and `base` (local-db).
pub struct Machines {
    _dir: tempfile::TempDir,
    root: PathBuf,
    server: Option<Server>,
    addr: SocketAddr,
    mode: Arc<Mutex<Mode>>,
    legacy_workflow: Arc<AtomicBool>,
    pub creates: Arc<AtomicUsize>,
    pub requests: Arc<AtomicUsize>,
    pub faults: Arc<Faults>,
    before_put: BeforePut,
}

#[derive(Default)]
pub struct Faults {
    pub busy: AtomicUsize,
    pub silent: AtomicUsize,
    pub lost: AtomicUsize,
    pub task_puts_arrived: AtomicUsize,
}

type BeforePut = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

pub fn write_project(home: &Path, id: &str, prefix: &str, backend: BackendKind, path: &Path) {
    let config_path = match backend {
        BackendKind::Markdown => {
            std::fs::create_dir_all(path).unwrap();
            path.join("project.toml")
        }
        _ => {
            let config = path.with_extension("toml");
            LocalDbBackend::initialize(&Place::new(path.to_path_buf(), config.clone())).unwrap();
            config
        }
    };
    std::fs::write(
        config_path,
        format!(
            "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
        ),
    )
    .unwrap();
    let mut reg = Registry::load_from(home.to_path_buf()).unwrap();
    reg.upsert_project(Project {
        id: id.into(),
        path: Some(path.to_path_buf()),
        place: None,
        backend,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: vec![],
    });
    reg.save().unwrap();
}

impl Machines {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let studio = root.join("studio");
        let mac = root.join("mac");
        write_project(
            &studio,
            "work",
            "WRK",
            BackendKind::Markdown,
            &root.join("work"),
        );
        write_project(
            &studio,
            "base",
            "BAS",
            BackendKind::LocalDb,
            &root.join("base.db"),
        );
        write_project(&mac, "own", "OWN", BackendKind::Markdown, &root.join("own"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut machines = Self {
            addr: listener.local_addr().unwrap(),
            _dir: dir,
            root,
            server: None,
            mode: Arc::new(Mutex::new(Mode::Serve)),
            legacy_workflow: Arc::default(),
            creates: Arc::default(),
            requests: Arc::default(),
            faults: Arc::default(),
            before_put: Arc::default(),
        };
        machines.serve(listener, None);
        machines
    }

    fn serve(&mut self, listener: TcpListener, allowed: Option<&[String]>) {
        let storage = Arc::new(ConfiguredStorage::open(self.studio(), allowed).unwrap());
        listener.set_nonblocking(true).unwrap();
        let (mode, creates) = (Arc::clone(&self.mode), Arc::clone(&self.creates));
        let before_put = Arc::clone(&self.before_put);
        let requests = Arc::clone(&self.requests);
        let faults = Arc::clone(&self.faults);
        let legacy_workflow = Arc::clone(&self.legacy_workflow);
        let (shutdown, stopped) = oneshot::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let router = build_router(AppState::new(storage, TOKEN.into(), 2 << 20)).layer(
                    from_fn(move |request: Request, next: Next| {
                        requests.fetch_add(1, Ordering::SeqCst);
                        let mode = Arc::clone(&mode);
                        let faults = Arc::clone(&faults);
                        let creates = Arc::clone(&creates);
                        let before_put = Arc::clone(&before_put);
                        let legacy_workflow = Arc::clone(&legacy_workflow);
                        async move {
                            if request.method() == axum::http::Method::PUT
                                && request.uri().path().contains("/tasks/")
                            {
                                faults.task_puts_arrived.fetch_add(1, Ordering::SeqCst);
                            }
                            let held_work_put = request.method() == axum::http::Method::PUT
                                && request.uri().path().starts_with("/v1/projects/work/tasks/");
                            if held_work_put && *mode.lock().unwrap() == Mode::WorkPutHeld {
                                faults.silent.fetch_add(1, Ordering::SeqCst);
                            }
                            while {
                                let mode = *mode.lock().unwrap();
                                mode == Mode::Held || (held_work_put && mode == Mode::WorkPutHeld)
                            } {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            if request.method() == axum::http::Method::PUT {
                                let act = before_put.lock().unwrap().take();
                                if let Some(act) = act {
                                    tokio::task::spawn_blocking(act).await.unwrap();
                                }
                            }
                            let mode = *mode.lock().unwrap();
                            let legacy_config = legacy_workflow.load(Ordering::SeqCst)
                                && request.uri().path().ends_with("/config");
                            let response = answer(mode, &creates, &faults, request, next).await;
                            if legacy_config && response.status().is_success() {
                                rewrite_config(
                                    response,
                                    "\"checks_operations\":true",
                                    "\"checks_operations\":false",
                                )
                                .await
                            } else {
                                response
                            }
                        }
                    }),
                );
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                ready_tx.send(()).unwrap();
                tokio::select! {
                    _ = async { axum::serve(listener, router).await } => {}
                    _ = stopped => {}
                }
            });
            rt.shutdown_background();
        });
        ready_rx.recv().unwrap();
        self.server = Some(Server {
            shutdown: Some(shutdown),
            thread: Some(thread),
        });
    }

    pub fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    pub fn legacy() -> Self {
        let machines = Self::new();
        machines.legacy_workflow.store(true, Ordering::SeqCst);
        machines
    }

    // Runs `act` when the next change to a task arrives, before the server makes it.
    pub fn before_next_change(&self, act: impl FnOnce() + Send + 'static) {
        *self.before_put.lock().unwrap() = Some(Box::new(act));
    }

    pub fn stop(&mut self) {
        self.server = None;
    }

    pub fn restart(&mut self) {
        self.restart_with(None);
    }

    pub fn restart_with(&mut self, allowed: Option<&[String]>) {
        // A git command started meanwhile may hold a copy of the closed socket for a moment.
        let deadline = Instant::now() + Duration::from_secs(10);
        let listener = loop {
            match TcpListener::bind(self.addr) {
                Ok(listener) => break listener,
                Err(err) => assert!(Instant::now() < deadline, "{err}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        self.serve(listener, allowed);
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn studio(&self) -> PathBuf {
        self.root.join("studio")
    }

    pub fn mac(&self) -> PathBuf {
        self.root.join("mac")
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    // The Markdown files of `work` on the serving side, by their text.
    pub fn work_files(&self) -> Vec<String> {
        std::fs::read_dir(self.root.join("work"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect()
    }

    pub fn edit_work_file(&self, from: &str, to: &str) {
        for entry in std::fs::read_dir(self.root.join("work")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "md") {
                let text = std::fs::read_to_string(&path).unwrap();
                std::fs::write(&path, text.replace(from, to)).unwrap();
            }
        }
    }
}

async fn answer(
    mode: Mode,
    creates: &AtomicUsize,
    faults: &Faults,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    let is_put = request.method() == axum::http::Method::PUT;
    if is_put && path.contains("/tasks/") {
        creates.fetch_add(1, Ordering::SeqCst);
    }
    match mode {
        Mode::Legacy if path.ends_with("/config") => {
            rewrite_config(
                next.run(request).await,
                "\"supports_parent\":true",
                "\"supports_parent\":false",
            )
            .await
        }
        Mode::Silent => std::future::pending().await,
        Mode::Delayed => {
            tokio::time::sleep(Duration::from_secs(5)).await;
            next.run(request).await
        }
        Mode::LoseWriteAnswer if is_put || request.method() == axum::http::Method::DELETE => {
            let response = next.run(request).await;
            if response.status().is_success() {
                faults.lost.fetch_add(1, Ordering::SeqCst);
                StatusCode::BAD_GATEWAY.into_response()
            } else {
                response
            }
        }
        Mode::Reject => StatusCode::UNAUTHORIZED.into_response(),
        Mode::WorkBusy if path.starts_with("/v1/projects/work") => {
            faults.busy.fetch_add(1, Ordering::SeqCst);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("application/json"),
                )],
                r#"{"code":"internal","message":"project is busy"}"#,
            )
                .into_response()
        }
        Mode::CreateUnanswered if is_put => {
            next.run(request).await;
            std::future::pending().await
        }
        Mode::CreateAndReadbackUnanswered if is_put => {
            next.run(request).await;
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Mode::CreateAndReadbackUnanswered
            if request.method() == axum::http::Method::GET && path.contains("/tasks/") =>
        {
            std::future::pending().await
        }
        _ => next.run(request).await,
    }
}

async fn rewrite_config(response: Response, from: &str, to: &str) -> Response {
    let (mut parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 2 << 20).await.unwrap();
    let json = String::from_utf8(bytes.to_vec()).unwrap();
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    Response::from_parts(parts, axum::body::Body::from(json.replace(from, to)))
}
