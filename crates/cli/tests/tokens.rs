use assert_cmd::Command;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use tokio::sync::oneshot;

const ONE: &str = "test-one";
const TWO: &str = "test-two";
const GENERAL: &str = "test-general";
const VARIABLE: &str = "test-variable";
const NOTE: &str = "note: CADET_REMOTE_TOKEN is set but not used";
const PROJECT: &str = "[project]\nid = \"work\"\nname = \"Work\"\nprefix = \"WRK\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n";

type Hook = Box<dyn FnOnce() + Send>;

// Accepts one token and keeps every one it was sent.
struct Server {
    url: String,
    before_answer: Arc<Mutex<Option<Hook>>>,
    seen: Arc<Mutex<Vec<String>>>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn accepting(token: &'static str) -> Self {
        let seen = Arc::<Mutex<Vec<String>>>::default();
        let log = seen.clone();
        let before_answer = Arc::<Mutex<Option<Hook>>>::default();
        let hook = before_answer.clone();
        let answer = move |request: Request| {
            let sent = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "))
                .unwrap_or("(none)")
                .to_string();
            let accepted = sent == token;
            log.lock().unwrap().push(sent);
            if let Some(hook) = hook.lock().unwrap().take() {
                hook();
            }
            let answer = if accepted {
                served(request.uri().path())
            } else {
                StatusCode::UNAUTHORIZED.into_response()
            };
            async move { answer }
        };
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown, stopped) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                ready_tx.send(listener.local_addr().unwrap()).unwrap();
                let _ = axum::serve(listener, Router::new().fallback(answer))
                    .with_graceful_shutdown(async move {
                        let _ = stopped.await;
                    })
                    .await;
            });
        });
        Self {
            url: format!("http://{}", ready_rx.recv().unwrap()),
            before_answer,
            seen,
            shutdown: Some(shutdown),
            thread: Some(thread),
        }
    }

    fn seen(&self) -> Vec<String> {
        let mut seen = std::mem::take(&mut *self.seen.lock().unwrap());
        seen.dedup();
        seen
    }
}

fn served(path: &str) -> Response {
    let config = json!({ "id": "work", "config_toml": PROJECT, "config_version": 1, "version": 1, "change_seq": 1 });
    match path {
        "/v1/projects" => Json(json!([config])).into_response(),
        "/v1/projects/work/config" => Json(config).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        let _ = self.thread.take().unwrap().join();
    }
}

struct Home(tempfile::TempDir);

struct Ran {
    ok: bool,
    err: String,
}

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    // As a version before the address was recorded has left it.
    fn attached(url: &str, token: &str) -> Self {
        let home = Self::new();
        home.point_at(url);
        home.write(
            "credentials.toml",
            &format!("[projects.work]\ntoken = \"{token}\"\n"),
        );
        home
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).unwrap();
        private(&self.path(name));
    }

    fn point_at(&self, url: &str) {
        self.write(
            "config.toml",
            &format!(
                "default = \"work\"\n\n[projects.work]\nbackend = \"remote\"\nurl = \"{url}\"\n"
            ),
        );
    }

    fn cadet(&self) -> Command {
        let mut cmd = Command::cargo_bin("cadet").unwrap();
        cmd.env("CADET_HOME", self.0.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CADET_REMOTE_TOKEN")
            .env_remove("CADET_PROJECT")
            .current_dir(self.0.path());
        for proxy in ["ALL_PROXY", "HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY"] {
            cmd.env_remove(proxy).env_remove(proxy.to_lowercase());
        }
        cmd
    }

    fn states(&self) -> Ran {
        finish(self.cadet().args(["project", "state", "ls"]))
    }

    fn add(&self, url: &str, extra: &[&str]) -> Command {
        let mut cmd = self.cadet();
        cmd.args([
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            url,
        ])
        .args(extra);
        cmd
    }
}

fn private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn finish(cmd: &mut Command) -> Ran {
    let out = cmd.output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let (shown, err) = (text(out.stdout), text(out.stderr));
    for token in [ONE, TWO, GENERAL, VARIABLE] {
        assert!(
            !shown.contains(token) && !err.contains(token),
            "{shown}{err}"
        );
    }
    Ran {
        ok: out.status.success(),
        err,
    }
}

#[test]
fn a_stored_project_token_stays_with_the_address_it_was_first_used_for() {
    let (old, new) = (Server::accepting(ONE), Server::accepting(TWO));
    let home = Home::attached(&old.url, ONE);

    let first = home.states();
    assert!(first.ok, "{}", first.err);
    assert!(
        first.err.contains(&format!("now belongs to {}", old.url)),
        "{}",
        first.err
    );
    let stored = home.read("credentials.toml");
    assert!(
        stored.contains(&format!("url = \"{}\"", old.url)),
        "{stored}"
    );
    let second = home.states();
    assert!(second.ok && second.err.is_empty(), "{}", second.err);
    assert_eq!(old.seen(), [ONE]);

    home.point_at(&new.url);
    let refused = home.states();
    let told = format!("was given for {}, not {}", old.url, new.url);
    assert!(
        !refused.ok && refused.err.contains(&told),
        "{}",
        refused.err
    );
    assert_eq!(new.seen(), Vec::<String>::new());

    let given = finish(
        home.add(&new.url, &["--token-stdin"])
            .write_stdin(format!("{TWO}\n")),
    );
    assert!(given.ok, "{}", given.err);
    let after = home.states();
    assert!(after.ok, "{}", after.err);
    assert_eq!(new.seen(), [TWO]);
    assert_eq!(old.seen(), Vec::<String>::new());
}

#[test]
fn a_token_belongs_to_the_server_that_accepted_it_when_the_address_changes_meanwhile() {
    let (old, new) = (Server::accepting(ONE), Server::accepting(TWO));
    let home = Arc::new(Home::attached(&old.url, ONE));
    let (moved, to) = (home.clone(), new.url.clone());
    *old.before_answer.lock().unwrap() = Some(Box::new(move || moved.point_at(&to)));

    let first = home.states();
    assert!(first.ok, "{}", first.err);
    assert!(home.read("config.toml").contains(&new.url));
    let next = home.states();
    assert_eq!(new.seen(), Vec::<String>::new());
    let told = format!("was given for {}, not {}", old.url, new.url);
    assert!(!next.ok && next.err.contains(&told), "{}", next.err);
}

#[test]
fn a_token_the_server_refuses_is_not_tied_to_its_address() {
    let server = Server::accepting(TWO);
    let home = Home::attached(&server.url, ONE);
    let before = home.read("credentials.toml");
    assert!(!home.states().ok);
    let again = finish(&mut home.add(&server.url, &[]));
    assert!(
        !again.ok && again.err.contains("another one with --token-stdin"),
        "{}",
        again.err
    );
    assert_eq!(server.seen(), [ONE]);
    assert_eq!(home.read("credentials.toml"), before);
}

#[test]
fn commands_that_run_at_once_tie_a_token_to_one_address() {
    let server = Server::accepting(ONE);
    let home = Home::attached(&server.url, ONE);
    let runs: Vec<Ran> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..6).map(|_| scope.spawn(|| home.states())).collect();
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    });
    assert!(runs.iter().all(|ran| ran.ok));
    let told = runs.iter().filter(|ran| ran.err.contains("now belongs to"));
    assert_eq!(told.count(), 1);
    assert_eq!(
        home.read("credentials.toml"),
        format!(
            "[projects.work]\ntoken = \"{ONE}\"\nurl = \"{}\"\n",
            server.url
        )
    );
}

#[cfg(unix)]
#[test]
fn a_token_that_cannot_be_tied_is_still_used_and_says_so() {
    use std::os::unix::fs::PermissionsExt;

    let server = Server::accepting(ONE);
    let home = Home::attached(&server.url, ONE);
    let real = home.path("elsewhere");
    std::fs::create_dir(&real).unwrap();
    std::fs::rename(home.path("credentials.toml"), real.join("tokens")).unwrap();
    std::os::unix::fs::symlink(real.join("tokens"), home.path("credentials.toml")).unwrap();
    let allow =
        |mode| std::fs::set_permissions(&real, std::fs::Permissions::from_mode(mode)).unwrap();

    allow(0o500);
    let ran = home.states();
    allow(0o700);
    assert!(ran.ok, "{}", ran.err);
    assert!(ran.err.contains("could not be tied to"), "{}", ran.err);
    assert_eq!(server.seen(), [ONE]);
}

#[test]
fn the_general_variable_comes_last_and_says_when_it_is_not_used() {
    let server = Server::accepting(ONE);
    let home = Home::attached(&server.url, ONE);
    let stored = finish(
        home.cadet()
            .args(["project", "state", "ls"])
            .env("CADET_REMOTE_TOKEN", GENERAL),
    );
    assert!(stored.ok, "{}", stored.err);
    assert_eq!(stored.err.matches(NOTE).count(), 1, "{}", stored.err);
    assert_eq!(server.seen(), [ONE]);

    home.write("credentials.toml", "");
    let general = Server::accepting(GENERAL);
    home.point_at(&general.url);
    let used = finish(
        home.cadet()
            .args(["project", "state", "ls"])
            .env("CADET_REMOTE_TOKEN", GENERAL),
    );
    assert!(used.ok && used.err.is_empty(), "{}", used.err);
    assert_eq!(general.seen(), [GENERAL]);
}

#[test]
fn a_token_can_be_given_without_showing_it_in_the_process_list() {
    let server = Server::accepting(ONE);
    let home = Home::new();
    let asked = finish(&mut home.add(&server.url, &[]));
    assert!(
        !asked.ok && asked.err.contains("--token-stdin"),
        "{}",
        asked.err
    );

    let given = finish(
        home.add(&server.url, &["--token-stdin"])
            .write_stdin(format!("{ONE}\n")),
    );
    assert!(given.ok, "{}", given.err);
    assert_eq!(server.seen(), [ONE]);
    let stored = home.read("credentials.toml");
    assert!(
        stored.contains(ONE) && stored.contains(&server.url),
        "{stored}"
    );

    let local =
        finish(
            home.cadet()
                .args(["project", "add", "own", "--path", "own", "--token-stdin"]),
        );
    assert!(
        !local.ok && local.err.contains("--token-stdin only applies to"),
        "{}",
        local.err
    );
}

#[test]
fn a_token_given_as_the_name_of_a_variable_is_not_repeated() {
    let home = Home::new();
    for command in [
        &[
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            "http://127.0.0.1:9",
            "--token-env",
        ][..],
        &[
            "source",
            "add",
            "studio",
            "--url",
            "http://127.0.0.1:9",
            "--token-env",
        ],
    ] {
        for typed in ["hush-hush", "HUSH_HUSH"] {
            let ran = finish(home.cadet().args(command).arg(typed));
            assert!(!ran.ok && ran.err.contains("not the token"), "{}", ran.err);
            assert!(!ran.err.to_lowercase().contains("hush"), "{}", ran.err);
        }
    }
}

#[test]
fn a_token_written_as_token_env_in_the_config_is_not_repeated() {
    let home = Home::new();
    let entry = "url = \"http://127.0.0.1:9\"\ntoken_env = \"hush-hush\"\n";
    home.write(
        "config.toml",
        &format!("default = \"work\"\n\n[projects.work]\nbackend = \"remote\"\n{entry}\n[sources.studio]\ntype = \"cadet\"\n{entry}"),
    );
    for command in [
        &["ls"][..],
        &["project", "state", "ls"],
        &[
            "project",
            "add",
            "work",
            "--backend",
            "remote",
            "--url",
            "http://127.0.0.1:9",
        ],
        &["source", "ls"],
        &["source", "token", "studio", "--token-stdin"],
    ] {
        let out = home.cadet().args(command).output().unwrap();
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(text.contains("not the token"), "{command:?}: {text}");
        assert!(!text.contains("hush"), "{command:?}: {text}");
    }
}

#[test]
fn a_token_leaves_with_the_address_it_belonged_to() {
    let server = Server::accepting(ONE);
    let by_variable = Server::accepting(VARIABLE);
    let tokens = |home: &Home| home.read("credentials.toml").contains("token");
    let attach = || {
        let home = Home::new();
        let ran = finish(&mut home.add(&server.url, &["--token", ONE]));
        assert!(ran.ok && tokens(&home), "{}", ran.err);
        home
    };

    let local = attach();
    let ran = finish(local.cadet().args([
        "project",
        "add",
        "work",
        "--path",
        "work",
        "--backend",
        "markdown",
        "--force",
    ]));
    assert!(ran.ok && !tokens(&local), "{}", ran.err);

    let elsewhere = attach();
    let mut moved = elsewhere.add(&by_variable.url, &["--force", "--token-env", "MINE"]);
    let ran = finish(moved.env("MINE", VARIABLE));
    assert!(ran.ok && !tokens(&elsewhere), "{}", ran.err);
    assert_eq!(by_variable.seen(), [VARIABLE]);
}

#[test]
fn a_loopback_address_is_never_reached_through_a_proxy() {
    let server = Server::accepting(ONE);
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let home = Home::attached(&server.url, ONE);
    let at = format!("http://{}", proxy.local_addr().unwrap());
    let ran = finish(
        home.cadet()
            .args(["project", "state", "ls"])
            .envs(["ALL_PROXY", "HTTP_PROXY", "HTTPS_PROXY"].map(|name| (name, &at))),
    );
    assert!(ran.ok, "{}", ran.err);
    assert_eq!(server.seen(), [ONE]);
    assert_eq!(
        proxy.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn a_proxy_that_can_read_the_token_is_mentioned_without_its_address() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://me:{GENERAL}@{}", closed.local_addr().unwrap());
    drop(closed);
    let ran = |url: &str| {
        let home = Home::attached(url, ONE);
        finish(
            home.cadet()
                .args(["project", "state", "ls"])
                .env("ALL_PROXY", &proxy),
        )
    };
    let plain = ran("http://tasks.invalid");
    let told =
        "over plain HTTP to http://tasks.invalid and through the proxy set in the environment";
    assert!(!plain.ok && plain.err.contains(told), "{}", plain.err);
    let secure = ran("https://tasks.invalid");
    assert!(!secure.ok && !secure.err.contains("⚠"), "{}", secure.err);
}

#[test]
fn a_variable_named_for_a_project_leaves_with_its_address_or_with_a_new_token() {
    let old = Server::accepting(VARIABLE);
    let attach = || {
        let home = Home::new();
        let mut add = home.add(&old.url, &["--token-env", "MINE"]);
        let ran = finish(add.env("MINE", VARIABLE));
        assert!(ran.ok, "{}", ran.err);
        assert!(home.read("config.toml").contains("token_env = \"MINE\""));
        home
    };
    let later = |home: &Home| {
        finish(
            home.cadet()
                .args(["project", "state", "ls"])
                .env("MINE", VARIABLE)
                .env("CADET_REMOTE_TOKEN", GENERAL),
        )
    };

    let moved = attach();
    let new = Server::accepting(GENERAL);
    let mut add = moved.add(&new.url, &["--force"]);
    let ran = finish(add.env("MINE", VARIABLE).env("CADET_REMOTE_TOKEN", GENERAL));
    assert!(ran.ok, "{}", ran.err);
    let ran = later(&moved);
    assert!(ran.ok, "{}", ran.err);
    assert_eq!(new.seen(), [GENERAL]);

    for option in ["--token", "--token-stdin"] {
        let given = attach();
        old.seen();
        let mut add = given.add(&old.url, &[option]);
        if option == "--token" {
            add.arg(VARIABLE);
        }
        let ran = finish(add.write_stdin(VARIABLE));
        assert!(ran.ok, "{}", ran.err);
        assert!(!given.read("config.toml").contains("token_env"));
        assert!(given.read("credentials.toml").contains(VARIABLE));
        let ran = finish(given.cadet().args(["project", "state", "ls"]));
        assert!(ran.ok, "{}", ran.err);
        assert_eq!(old.seen(), [VARIABLE]);
    }
}
