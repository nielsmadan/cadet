use assert_cmd::Command;
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_store_sqlite::SqliteIndex;
use serde_json::Value;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use tokio::sync::oneshot;

const TOKEN: &str = "cli-sources-test-token";

struct Server {
    listener: TcpListener,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(home: PathBuf, listener: TcpListener) -> Self {
        Self::start_with(
            Arc::new(ConfiguredStorage::open(home, None).unwrap()),
            listener,
        )
    }

    fn start_with(storage: Arc<dyn cadet_server::storage::Storage>, listener: TcpListener) -> Self {
        listener.set_nonblocking(true).unwrap();
        let served = listener.try_clone().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown, stopped) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let router = build_router(AppState::new(storage, TOKEN.into(), 2 * 1024 * 1024));
                let listener = tokio::net::TcpListener::from_std(served).unwrap();
                ready_tx.send(()).unwrap();
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = stopped.await;
                    })
                    .await;
            });
        });
        ready_rx.recv().unwrap();
        Self {
            listener,
            shutdown: Some(shutdown),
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

struct Ran {
    ok: bool,
    out: String,
    err: String,
}

fn cadet(home: &Path) -> Command {
    let mut cmd = Command::cargo_bin("cadet").unwrap();
    cmd.env("CADET_HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env_remove("CADET_REMOTE_TOKEN")
        .env_remove("CADET_PROJECT")
        .current_dir(home.parent().unwrap());
    cmd
}

fn finish(cmd: &mut Command) -> Ran {
    let out = cmd.output().unwrap();
    let ran = Ran {
        ok: out.status.success(),
        out: String::from_utf8(out.stdout).unwrap(),
        err: String::from_utf8(out.stderr).unwrap(),
    };
    for text in [&ran.out, &ran.err] {
        assert!(!text.contains(TOKEN), "{text}");
    }
    ran
}

fn run(home: &Path, args: &[&str]) -> Ran {
    finish(cadet(home).args(args))
}

fn claim(home: &Path, project: &str, key: &str) {
    let shown: Value =
        serde_json::from_str(&ok(home, &["--project", project, "show", key, "--json"])).unwrap();
    let uid = shown["task"]["uid"].as_str().unwrap();
    ok(
        home,
        &[
            "--project",
            project,
            "claim",
            key,
            "--uid",
            uid,
            "--owner",
            "mac",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
    );
}

fn ok(home: &Path, args: &[&str]) -> String {
    let ran = run(home, args);
    assert!(ran.ok, "{args:?}: {}{}", ran.out, ran.err);
    ran.out
}

fn refused(home: &Path, args: &[&str], message: &str) {
    let ran = run(home, args);
    assert!(!ran.ok, "{args:?}: {}", ran.out);
    assert!(ran.err.contains(message), "{args:?}: {}", ran.err);
}

struct Machines {
    dir: tempfile::TempDir,
    server: Option<Server>,
    addr: String,
}

impl Machines {
    // The studio serves `work` (Markdown) and `base` (local-db); the mac has a project of its own.
    fn new() -> Self {
        let mut machines = Self::studio_only();
        machines.start();
        machines.add_source("studio", &[]);
        machines
    }

    fn studio_only() -> Self {
        let machines = Self {
            dir: tempfile::tempdir().unwrap(),
            server: None,
            addr: String::new(),
        };
        machines.add_project(&machines.studio(), "work", "markdown");
        machines.add_project(&machines.studio(), "base", "local-db");
        machines.add_project(&machines.mac(), "own", "markdown");
        ok(&machines.mac(), &["add", "a local task"]);
        machines
    }

    fn start(&mut self) {
        self.start_on(TcpListener::bind("127.0.0.1:0").unwrap());
    }

    fn start_on(&mut self, listener: TcpListener) {
        self.addr = listener.local_addr().unwrap().to_string();
        self.server = Some(Server::start(self.studio(), listener));
    }

    fn stop(&mut self) {
        self.server = None;
    }

    // A `cadet` that another test is starting holds a copy of every open socket until it execs, so
    // a port that was closed cannot be bound again at once. This one stays open.
    fn stop_keeping_port(&mut self) -> TcpListener {
        let server = self.server.take().unwrap();
        server.listener.try_clone().unwrap()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn studio(&self) -> PathBuf {
        self.path("studio-home")
    }

    fn mac(&self) -> PathBuf {
        self.path("mac-home")
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn add_project(&self, home: &Path, id: &str, backend: &str) {
        let path = self.path(id);
        let prefix = id[..3].to_uppercase();
        ok(
            home,
            &[
                "project",
                "add",
                id,
                "--backend",
                backend,
                "--path",
                path.to_str().unwrap(),
                "--prefix",
                &prefix,
            ],
        );
        let config = match backend {
            "markdown" => path.join("project.toml"),
            _ => path.with_extension("toml"),
        };
        let toml = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{toml}\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n"),
        )
        .unwrap();
    }

    fn add_source(&self, name: &str, extra: &[&str]) -> String {
        let ran = finish(
            cadet(&self.mac())
                .args(["source", "add", name, "--url", &self.url(), "--token-stdin"])
                .args(extra)
                .write_stdin(format!("{TOKEN}\n")),
        );
        assert!(ran.ok, "{}", ran.err);
        ran.out
    }

    fn append_config(&self, text: &str) {
        let path = self.mac().join("config.toml");
        let config = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{config}\n{text}")).unwrap();
    }

    fn work_files(&self) -> Vec<String> {
        std::fs::read_dir(self.path("work"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect()
    }

    fn work_file(&self) -> String {
        let files = self.work_files();
        assert_eq!(files.len(), 1, "{files:?}");
        files[0].clone()
    }
}

#[test]
fn a_source_is_added_once_and_its_projects_are_worked_on() {
    let mut m = Machines::studio_only();
    m.start();
    let added = m.add_source("studio", &[]);
    assert!(
        added.contains("studio/base") && added.contains("studio/work"),
        "{added}"
    );
    let config = std::fs::read_to_string(m.mac().join("config.toml")).unwrap();
    assert!(config.contains("[sources.studio]"), "{config}");
    assert!(
        !config.contains(TOKEN) && !config.contains("studio/work"),
        "{config}"
    );
    let listed = ok(&m.mac(), &["project", "ls"]);
    assert!(
        listed.contains("studio/base") && listed.contains("studio/work"),
        "{listed}"
    );

    let work = |args: &[&str]| ok(&m.mac(), &[&["--project", "studio/work"], args].concat());
    work(&["add", "from the mac"]);
    assert!(m.work_file().contains("from the mac"));
    assert!(work(&["ls"]).contains("WOR-1"));
    assert!(work(&["show", "WOR-1"]).contains("from the mac"));
    work(&["set", "WOR-1", "title=renamed", "body=some words"]);
    let file = m.work_file();
    assert!(
        file.contains("renamed") && file.contains("some words"),
        "{file}"
    );
    work(&["mv", "WOR-1", "doing"]);
    assert!(m.work_file().contains("doing"));
    work(&["mv", "WOR-1", "todo"]);
    claim(&m.mac(), "studio/work", "WOR-1");
    assert!(
        m.work_file().contains("owner: \"mac\""),
        "{}",
        m.work_file()
    );
    work(&["done", "WOR-1"]);
    assert!(m.work_file().contains("done"));
    work(&["rm", "WOR-1"]);
    assert_eq!(m.work_files(), Vec::<String>::new());

    let base = |args: &[&str]| ok(&m.mac(), &[&["--project", "studio/base"], args].concat());
    base(&["add", "in the database"]);
    base(&["set", "BAS-1", "title=changed there"]);
    base(&["mv", "BAS-1", "doing"]);
    base(&["mv", "BAS-1", "todo"]);
    claim(&m.mac(), "studio/base", "BAS-1");
    let seen = ok(&m.studio(), &["--project", "base", "show", "BAS-1"]);
    assert!(
        seen.contains("changed there") && seen.contains("mac"),
        "{seen}"
    );
    base(&["done", "BAS-1"]);
    base(&["rm", "BAS-1"]);
    refused(
        &m.studio(),
        &["--project", "base", "show", "BAS-1"],
        "no task with key",
    );
}

#[test]
fn a_qualified_id_works_wherever_a_project_is_named() {
    let m = Machines::new();
    ok(&m.mac(), &["--project", "studio/work", "add", "over there"]);
    let env = finish(
        cadet(&m.mac())
            .env("CADET_PROJECT", "studio/work")
            .args(["ls", "--json"]),
    );
    let rows: Value = serde_json::from_str(&env.out).unwrap();
    assert_eq!(rows["tasks"][0]["project"], "studio/work", "{}", env.out);

    let all: Value =
        serde_json::from_str(&ok(&m.mac(), &["ls", "--all-projects", "--json"])).unwrap();
    let projects: Vec<_> = all["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["project"].as_str().unwrap())
        .collect();
    assert_eq!(projects, ["own", "studio/work"]);

    ok(&m.mac(), &["project", "use", "studio/work"]);
    assert!(ok(&m.mac(), &["ls"]).contains("over there"));
    assert!(ok(&m.mac(), &["project", "which"]).contains("studio/work"));
    assert!(ok(&m.mac(), &["project", "ls"]).contains("* studio/work"));
    assert!(ok(&m.mac(), &["project", "state", "ls"]).contains("todo"));
    refused(
        &m.mac(),
        &["project", "use", "studio/nothing"],
        "it serves: studio/base, studio/work",
    );
    refused(
        &m.mac(),
        &["project", "dirs", "studio/work", "--add", "."],
        "a directory cannot select `studio/work`",
    );
    refused(
        &m.mac(),
        &["--project", "nowhere/x", "ls"],
        "own, studio/base, studio/work",
    );
}

#[test]
fn a_project_added_on_the_other_side_appears_after_a_restart() {
    let mut m = Machines::new();
    let listener = m.stop_keeping_port();
    m.add_project(&m.studio(), "late", "markdown");
    m.start_on(listener);
    ok(
        &m.mac(),
        &["--project", "studio/late", "add", "no setup here"],
    );
    assert!(ok(&m.mac(), &["project", "ls"]).contains("studio/late"));
}

#[test]
fn a_stopped_source_answers_from_the_cache_and_refuses_writes() {
    let mut m = Machines::new();
    ok(
        &m.mac(),
        &["--project", "studio/work", "add", "remember me"],
    );
    m.stop();

    for args in [&["ls"][..], &["show", "WOR-1"][..]] {
        let ran = run(&m.mac(), &[&["--project", "studio/work"], args].concat());
        assert!(ran.ok && ran.out.contains("remember me"), "{}", ran.err);
        assert!(
            ran.err.contains("source `studio` is unreachable"),
            "{}",
            ran.err
        );
        assert!(ran.err.contains("`studio/work` as of 2"), "{}", ran.err);
    }
    for args in [
        &["add", "x"][..],
        &["set", "WOR-1", "title=x"],
        &["done", "WOR-1"],
        &["rm", "WOR-1"],
    ] {
        refused(
            &m.mac(),
            &[&["--project", "studio/work"], args].concat(),
            "source `studio` is unreachable",
        );
    }
    for args in [&["ls"][..], &["show", "BAS-1"]] {
        let args = [&["--project", "studio/base"], args].concat();
        refused(&m.mac(), &args, "source `studio` is unreachable");
        refused(&m.mac(), &args, "no cached project data for `studio/base`");
    }

    let local = run(&m.mac(), &["ls"]);
    assert!(
        local.ok && local.out.contains("a local task"),
        "{}",
        local.err
    );
    assert_eq!(local.err, "");

    let all = run(&m.mac(), &["ls", "--all-projects"]);
    assert!(all.ok, "{}", all.err);
    assert!(
        all.out.contains("a local task") && all.out.contains("remember me"),
        "{}",
        all.out
    );
    assert!(all.err.contains("showing its cached tasks"), "{}", all.err);
    let eligible = run(&m.mac(), &["ls", "--all-projects", "--eligible"]);
    assert!(eligible.ok, "{}", eligible.err);
    assert!(!eligible.out.contains("remember me"), "{}", eligible.out);
    assert!(
        eligible.err.contains("source `studio`") && eligible.err.contains("left out"),
        "{}",
        eligible.err
    );

    assert!(ok(&m.mac(), &["source", "ls"]).contains("last answered 2"));
}

#[test]
fn a_rejected_token_and_an_unknown_type_leave_the_rest_working() {
    let m = Machines::new();
    ok(&m.mac(), &["--project", "studio/work", "add", "still here"]);
    m.append_config(&format!(
        "[sources.locked]\ntype = \"cadet\"\nurl = \"{}\"\ntoken_env = \"LOCKED_TOKEN\"\n\n[sources.later]\ntype = \"todoist\"\n",
        m.url()
    ));
    let mac = |args: &[&str]| {
        finish(
            cadet(&m.mac())
                .env("LOCKED_TOKEN", "not-the-token")
                .args(args),
        )
    };

    let all = mac(&["ls", "--all-projects"]);
    assert!(all.ok, "{}", all.err);
    assert!(
        all.out.contains("a local task") && all.out.contains("still here"),
        "{}",
        all.out
    );
    assert!(
        all.err.contains("source `locked` rejected its token"),
        "{}",
        all.err
    );
    assert!(all.err.contains("unknown type `todoist`"), "{}", all.err);
    assert!(!all.err.contains("not-the-token"), "{}", all.err);
    for args in [
        &["ls"][..],
        &["--project", "studio/work", "ls"],
        &["source", "ls"],
        &["project", "ls"],
    ] {
        let ran = mac(args);
        assert!(ran.ok, "{args:?}: {}", ran.err);
    }
    assert!(!mac(&["--project", "locked/work", "ls"]).ok);
    let later = mac(&["--project", "later/work", "ls"]);
    assert!(
        !later.ok && later.err.contains("unknown type `todoist`"),
        "{}",
        later.err
    );
}

#[test]
fn a_token_that_stops_working_is_never_answered_from_the_cache() {
    let m = Machines::new();
    ok(
        &m.mac(),
        &["--project", "studio/work", "add", "private now"],
    );
    let path = m.mac().join("credentials.toml");
    let credentials = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, credentials.replace(TOKEN, "revoked-token")).unwrap();
    for args in [&["ls"][..], &["show", "WOR-1"], &["add", "x"]] {
        let ran = run(&m.mac(), &[&["--project", "studio/work"], args].concat());
        assert!(!ran.ok && !ran.out.contains("private now"), "{}", ran.out);
        assert!(
            ran.err.contains("run `cadet source token studio`"),
            "{}",
            ran.err
        );
        assert!(!ran.err.contains("revoked-token"), "{}", ran.err);
    }
    let bad = finish(
        cadet(&m.mac())
            .args(["source", "token", "studio", "--token-stdin"])
            .write_stdin("another-wrong-one"),
    );
    assert!(
        !bad.ok && bad.err.contains("nothing was saved"),
        "{}",
        bad.err
    );
    let good = finish(
        cadet(&m.mac())
            .args(["source", "token", "studio", "--token-stdin"])
            .write_stdin(TOKEN),
    );
    assert!(good.ok, "{}", good.err);
    assert!(ok(&m.mac(), &["--project", "studio/work", "ls"]).contains("private now"));
}

#[test]
fn a_limited_source_and_two_sources_with_the_same_project_stay_apart() {
    let m = Machines::new();
    let mut second = Machines::studio_only();
    second.start();
    let added = finish(
        cadet(&m.mac())
            .args([
                "source",
                "add",
                "attic",
                "--url",
                &second.url(),
                "--only",
                "work",
                "--token-stdin",
            ])
            .write_stdin(TOKEN),
    );
    assert!(added.ok, "{}", added.err);
    assert!(
        added.out.contains("attic/work") && !added.out.contains("attic/base"),
        "{}",
        added.out
    );
    refused(
        &m.mac(),
        &["--project", "attic/base", "ls"],
        "limited to work",
    );

    ok(
        &m.mac(),
        &["--project", "studio/work", "add", "in the studio"],
    );
    ok(
        &m.mac(),
        &["--project", "attic/work", "add", "in the attic"],
    );
    let studio = ok(&m.mac(), &["--project", "studio/work", "ls"]);
    let attic = ok(&m.mac(), &["--project", "attic/work", "ls"]);
    assert!(
        studio.contains("in the studio") && !studio.contains("in the attic"),
        "{studio}"
    );
    assert!(
        attic.contains("in the attic") && !attic.contains("in the studio"),
        "{attic}"
    );
}

#[test]
fn removing_a_source_forgets_it_here_and_touches_nothing_there() {
    let m = Machines::new();
    ok(
        &m.mac(),
        &["--project", "studio/work", "add", "stays there"],
    );
    ok(&m.mac(), &["project", "use", "studio/work"]);
    let removed = ok(&m.mac(), &["source", "rm", "studio"]);
    assert!(
        removed.contains("nothing on the server was touched"),
        "{removed}"
    );
    assert!(
        removed.contains("default project is now `own`"),
        "{removed}"
    );

    assert!(m.work_file().contains("stays there"));
    let credentials = std::fs::read_to_string(m.mac().join("credentials.toml")).unwrap();
    assert_eq!(credentials, "");
    let index = SqliteIndex::open(&m.mac().join("index.db")).unwrap();
    assert_eq!(
        index.source_project_ids("studio").unwrap(),
        Vec::<String>::new()
    );
    refused(
        &m.mac(),
        &["--project", "studio/work", "ls"],
        "unknown project `studio/work`",
    );
    assert!(ok(&m.mac(), &["ls"]).contains("a local task"));
    refused(&m.mac(), &["source", "rm", "studio"], "unknown source");
}

#[test]
fn a_source_and_local_ids_do_not_shadow_each_other() {
    let m = Machines::new();
    let path = m.path("clash");
    let add = |id: &str| {
        let path = path.to_str().unwrap();
        run(
            &m.mac(),
            &["project", "add", id, "--path", path, "--prefix", "CLA"],
        )
    };
    let clash = add("studio/mine");
    assert!(
        !clash.ok && clash.err.contains("source `studio`"),
        "{}",
        clash.err
    );
    assert!(!path.exists());
    let slashed = add("else/mine");
    assert!(slashed.ok, "{}", slashed.err);
    assert!(run(&m.mac(), &["--project", "else/mine", "ls"]).ok);
    let source = finish(
        cadet(&m.mac())
            .args(["source", "add", "else", "--url", &m.url(), "--token-stdin"])
            .write_stdin(TOKEN),
    );
    assert!(
        !source.ok && source.err.contains("else/mine"),
        "{}",
        source.err
    );
}

#[test]
fn an_attached_remote_project_works_beside_a_source_on_the_same_server() {
    let mut m = Machines::new();
    let attached = finish(cadet(&m.mac()).args([
        "project",
        "add",
        "mine",
        "--backend",
        "remote",
        "--url",
        &m.url(),
        "--remote-project",
        "work",
        "--token",
        TOKEN,
    ]));
    assert!(attached.ok, "{}", attached.err);
    ok(&m.mac(), &["--project", "mine", "add", "by hand"]);
    assert!(ok(&m.mac(), &["--project", "studio/work", "ls"]).contains("by hand"));
    ok(&m.mac(), &["source", "rm", "studio"]);
    assert!(ok(&m.mac(), &["--project", "mine", "ls"]).contains("by hand"));
    m.stop();
    let cached = run(&m.mac(), &["--project", "mine", "ls"]);
    assert!(
        cached.ok && cached.out.contains("by hand"),
        "{}",
        cached.err
    );
    assert!(
        cached.err.contains("⚠ remote server unreachable"),
        "{}",
        cached.err
    );
}

#[test]
fn a_token_is_asked_for_and_never_taken_from_the_general_variable() {
    let m = Machines::new();
    let ran = finish(cadet(&m.mac()).env("CADET_REMOTE_TOKEN", TOKEN).args([
        "source",
        "add",
        "again",
        "--url",
        &m.url(),
    ]));
    assert!(!ran.ok && ran.err.contains("--token-stdin"), "{}", ran.err);
    let from_env = finish(cadet(&m.mac()).env("STUDIO_TOKEN", TOKEN).args([
        "source",
        "add",
        "again",
        "--url",
        &m.url(),
        "--token-env",
        "STUDIO_TOKEN",
    ]));
    assert!(from_env.ok, "{}", from_env.err);
    refused(&m.mac(), &["--project", "again/work", "ls"], "STUDIO_TOKEN");
}

#[test]
fn listing_projects_shows_what_is_known_without_asking_a_source() {
    let mut m = Machines::new();
    let silent = m.stop_keeping_port();
    m.append_config(&format!(
        "[sources.fresh]\ntype = \"cadet\"\nurl = \"{}\"\n\n[sources.later]\ntype = \"todoist\"\n",
        m.url()
    ));
    let ran = run(&m.mac(), &["project", "ls"]);
    assert!(ran.ok, "{}", ran.err);
    for expected in [
        "* own",
        "studio/base",
        "studio/work",
        "source `studio`: projects as of 2",
        "source `fresh`: has not listed its projects yet",
        "`cadet source ls` asks again",
    ] {
        assert!(ran.out.contains(expected), "{expected}: {}", ran.out);
    }
    assert!(ran.err.contains("unknown type `todoist`"), "{}", ran.err);
    assert_eq!(
        silent.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn project_commands_wait_for_the_registry_lock_before_changing_a_token() {
    const OTHER: &str = "[sources.other]\nurl = \"http://o\"\ntoken = \"o\"\n\n";
    let m = Machines::new();
    let url = m.url();
    let attach = [
        "project",
        "add",
        "mine",
        "--backend",
        "remote",
        "--url",
        &url,
        "--remote-project",
        "work",
        "--token",
        TOKEN,
    ];
    let path = m.mac().join("credentials.toml");
    for args in [&attach[..], &["project", "rm", "mine"]] {
        let before = std::fs::read_to_string(&path).unwrap();
        let lock = std::fs::File::options()
            .write(true)
            .open(m.mac().join("locks/registry"))
            .unwrap();
        lock.lock().unwrap();
        let mac = m.mac();
        std::thread::scope(|scope| {
            let command = scope.spawn(|| run(&mac, args));
            std::thread::sleep(std::time::Duration::from_secs(1));
            assert!(!command.is_finished(), "{args:?}");
            let during = std::fs::read_to_string(&path).unwrap();
            assert!(during == before, "{args:?} changed the file under the lock");
            std::fs::write(&path, format!("{OTHER}{before}")).unwrap();
            lock.unlock().unwrap();
            let ran = command.join().unwrap();
            assert!(ran.ok, "{args:?}: {}", ran.err);
        });
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("[sources.other]"), "{args:?} lost a token");
        assert_eq!(after.contains("[projects.mine]"), args[1] == "add");
        std::fs::write(&path, after.replace(OTHER, "")).unwrap();
    }
}

#[test]
fn control_characters_from_a_server_are_escaped() {
    let mut m = Machines::new();
    ok(
        &m.mac(),
        &[
            "project",
            "add",
            "mine",
            "--backend",
            "remote",
            "--url",
            &m.url(),
            "--remote-project",
            "work",
            "--token",
            TOKEN,
        ],
    );
    ok(&m.mac(), &["--project", "studio/work", "add", "x"]);
    ok(&m.mac(), &["--project", "mine", "ls"]);
    let listener = m.stop_keeping_port();
    listener.set_nonblocking(false).unwrap();
    let status = Arc::new(std::sync::atomic::AtomicU16::new(500));
    let answered = status.clone();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let body = r#"{"code":"internal","message":"bad\u001b[2K\nerror: forged"}"#;
            let status = answered.load(std::sync::atomic::Ordering::Relaxed);
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let commands: [&[&str]; 6] = [
        &["--project", "studio/work", "ls"],
        &["--project", "studio/work", "done", "WOR-1"],
        &["--project", "studio/unseen", "ls"],
        &["--project", "mine", "ls"],
        &["ls", "--all-projects"],
        &["source", "ls"],
    ];
    for code in [500, 503] {
        status.store(code, std::sync::atomic::Ordering::Relaxed);
        for args in commands {
            let ran = run(&m.mac(), args);
            let text = format!("{}{}", ran.out, ran.err);
            assert!(
                text.contains("bad\\u{001B}[2K error: forged"),
                "{code} {args:?}: {text}"
            );
            assert!(!text.contains('\u{1b}'), "{code} {args:?}: {text}");
        }
    }
}

#[cfg(unix)]
#[test]
fn giving_up_at_the_token_prompt_turns_echo_on_again() {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{LocalModes, tcgetattr};
    use std::io::{Read, Write};
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::time::{Duration, Instant};

    let m = Machines::new();
    let main = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&main).unwrap();
    unlockpt(&main).unwrap();
    let name = ptsname(&main, Vec::new()).unwrap();
    let terminal = std::fs::File::options()
        .read(true)
        .write(true)
        .open(name.to_str().unwrap())
        .unwrap();
    let modes = || tcgetattr(&terminal).unwrap().local_modes;
    let usual = LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG;
    assert!(modes().contains(usual));

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("cadet"))
        .args(["source", "add", "again", "--url", &m.url()])
        .env("CADET_HOME", m.mac())
        .stdin(terminal.try_clone().unwrap())
        .stderr(terminal.try_clone().unwrap())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut main = std::fs::File::from(main);
    let mut output = main.try_clone().unwrap();
    let (shown_tx, shown_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut chunk = [0; 256];
        while let Ok(n @ 1..) = output.read(&mut chunk) {
            if shown_tx.send(chunk[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut give_up = || -> Result<ExitStatus, String> {
        let mut shown = Vec::new();
        while !String::from_utf8_lossy(&shown).contains("not shown") {
            let left = deadline.saturating_duration_since(Instant::now());
            shown.extend(
                shown_rx
                    .recv_timeout(left)
                    .map_err(|_| "no prompt appeared")?,
            );
        }
        if modes().contains(LocalModes::ECHO) {
            return Err("echo is on at the prompt".into());
        }
        main.write_all(b"half\x03").map_err(|e| e.to_string())?;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("Ctrl-C did not end the command".into())
    };
    let status = give_up().unwrap_or_else(|problem| {
        let _ = child.kill();
        let _ = child.wait();
        panic!("{problem}");
    });
    assert_eq!(status.signal(), Some(2));
    assert!(modes().contains(usual));
    assert!(!ok(&m.mac(), &["source", "ls"]).contains("again"));
}

#[test]
fn unreachable_source_cached_project_without_state_has_no_matches_and_no_warning() {
    let mut m = Machines::studio_only();
    m.start();
    m.add_source("studio", &[]);
    ok(&m.mac(), &["ls", "--all-projects"]);
    m.stop();

    let local = m.mac().join("local-tasks");
    ok(
        &m.mac(),
        &[
            "project",
            "add",
            "local",
            "--path",
            local.to_str().unwrap(),
            "--prefix",
            "LOC",
        ],
    );
    ok(&m.mac(), &["project", "state", "add", "ready", "local"]);
    ok(
        &m.mac(),
        &[
            "--project",
            "local",
            "add",
            "Ready local",
            "--state",
            "ready",
        ],
    );

    let out = run(
        &m.mac(),
        &["ls", "--all-projects", "--state", "ready", "--json"],
    );
    assert!(out.ok, "{}", out.err);
    let parsed: serde_json::Value = serde_json::from_str(&out.out).unwrap();
    assert_eq!(parsed["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["tasks"][0]["project"], "local");
    assert!(!out.err.contains("is left out"), "{}", out.err);

    let none = run(&m.mac(), &["ls", "--all-projects", "--state", "nope"]);
    assert!(!none.ok);
    assert!(none.err.contains("unknown state `nope`"), "{}", none.err);
}

#[test]
fn source_add_and_edit_body_file_on_markdown_and_local_db_projects() {
    let m = Machines::new();
    let scratch = tempfile::tempdir().unwrap();
    let body1 = scratch.path().join("b1.md");
    let body2 = scratch.path().join("b2.md");
    std::fs::write(&body1, "Line 1 [not-tag]\nLine 2 | kept\n").unwrap();
    std::fs::write(&body2, "Edited on source\nWith two lines\n").unwrap();

    for project in ["studio/work", "studio/base"] {
        let add_out = ok(
            &m.mac(),
            &[
                "--project",
                project,
                "add",
                "Source task",
                "--body-file",
                body1.to_str().unwrap(),
            ],
        );
        let key = add_out.split_whitespace().next().unwrap().to_string();
        let shown: Value = serde_json::from_str(&ok(
            &m.mac(),
            &["--project", project, "show", &key, "--json"],
        ))
        .unwrap();
        assert_eq!(shown["task"]["body"], "\nLine 1 [not-tag]\nLine 2 | kept\n");

        ok(
            &m.mac(),
            &[
                "--project",
                project,
                "edit",
                &key,
                "--body-file",
                body2.to_str().unwrap(),
            ],
        );
        let edited: Value = serde_json::from_str(&ok(
            &m.mac(),
            &["--project", project, "show", &key, "--json"],
        ))
        .unwrap();
        let expected_body = "\nEdited on source\nWith two lines\n";
        assert_eq!(edited["task"]["body"], expected_body);

        for _ in 0..3 {
            let out = cadet(&m.mac())
                .args(["--project", project, "edit", &key, "--body-file", "-"])
                .write_stdin(expected_body)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains(&format!("{key} was not changed")), "{err}");
        }
    }
}

#[test]
fn cross_project_links_within_source_and_same_prefix_in_two_sources() {
    let m1 = Machines::studio_only();
    let s1_home = m1.studio();
    let s1_a = m1.dir.path().join("s1_a");
    let s1_b = m1.dir.path().join("s1_b");
    let s1_c = m1.dir.path().join("s1_c");
    ok(
        &s1_home,
        &[
            "project",
            "add",
            "alpha",
            "--backend",
            "markdown",
            "--path",
            s1_a.to_str().unwrap(),
            "--prefix",
            "ALF",
        ],
    );
    ok(
        &s1_home,
        &[
            "project",
            "add",
            "beta",
            "--backend",
            "markdown",
            "--path",
            s1_b.to_str().unwrap(),
            "--prefix",
            "BET",
        ],
    );
    ok(
        &s1_home,
        &[
            "project",
            "add",
            "secret",
            "--backend",
            "markdown",
            "--path",
            s1_c.to_str().unwrap(),
            "--prefix",
            "SEC",
        ],
    );
    let cfg_p = s1_a.join("project.toml");
    let mut cfg = std::fs::read_to_string(&cfg_p).unwrap();
    cfg.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n");
    std::fs::write(&cfg_p, cfg).unwrap();
    ok(&s1_home, &["--project", "alpha", "add", "Alpha 1"]);
    ok(&s1_home, &["--project", "alpha", "add", "Alpha 2"]);
    ok(&s1_home, &["--project", "beta", "add", "Beta 1"]);
    ok(&s1_home, &["--project", "secret", "add", "Secret 1"]);
    ok(
        &s1_home,
        &["--project", "alpha", "depends", "add", "ALF-2", "SEC-1"],
    );

    let storage1 = ConfiguredStorage::open(
        s1_home.clone(),
        Some(&["alpha".to_string(), "beta".to_string()]),
    )
    .unwrap();
    let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
    let url1 = format!("http://{}", l1.local_addr().unwrap());
    let _server1 = Server::start_with(Arc::new(storage1), l1);

    let m2 = Machines::studio_only();
    let s2_home = m2.studio();
    let s2_b = m2.dir.path().join("s2_b");
    ok(
        &s2_home,
        &[
            "project",
            "add",
            "beta",
            "--backend",
            "markdown",
            "--path",
            s2_b.to_str().unwrap(),
            "--prefix",
            "BET",
        ],
    );
    ok(&s2_home, &["--project", "beta", "add", "Other Beta 1"]);
    let storage2 = ConfiguredStorage::open(s2_home, Some(&["beta".to_string()])).unwrap();
    let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let url2 = format!("http://{}", l2.local_addr().unwrap());
    let _server2 = Server::start_with(Arc::new(storage2), l2);

    cadet(&m1.mac())
        .args(["source", "add", "s1", "--url", &url1, "--token-stdin"])
        .write_stdin(TOKEN)
        .assert()
        .success();
    cadet(&m1.mac())
        .args(["source", "add", "s2", "--url", &url2, "--token-stdin"])
        .write_stdin(TOKEN)
        .assert()
        .success();

    ok(
        &m1.mac(),
        &["--project", "s1/alpha", "depends", "add", "ALF-1", "BET-1"],
    );
    let shown = serde_json::from_str::<Value>(&ok(
        &m1.mac(),
        &["--project", "s1/alpha", "show", "ALF-1", "--json"],
    ))
    .unwrap();
    assert_eq!(shown["task"]["waits"][0]["project"], "s1/beta");
    assert_eq!(shown["task"]["waits"][0]["reason"], "unfinished");

    let alf1_uid = shown["task"]["uid"].as_str().unwrap().to_string();
    let claim_unfinished = cadet(&m1.mac())
        .args([
            "--project",
            "s1/alpha",
            "claim",
            "ALF-1",
            "--uid",
            &alf1_uid,
            "--owner",
            "bob",
            "--from",
            "todo",
            "--to",
            "doing",
        ])
        .output()
        .unwrap();
    assert!(!claim_unfinished.status.success());

    let shown2 = serde_json::from_str::<Value>(&ok(
        &m1.mac(),
        &["--project", "s1/alpha", "show", "ALF-2", "--json"],
    ))
    .unwrap();
    assert_eq!(shown2["task"]["waits"][0]["reason"], "not_found_in_source");
    let alf2_uid = shown2["task"]["uid"].as_str().unwrap().to_string();
    let claim_unserved = cadet(&m1.mac())
        .args([
            "--project",
            "s1/alpha",
            "claim",
            "ALF-2",
            "--uid",
            &alf2_uid,
            "--owner",
            "bob",
            "--from",
            "todo",
            "--to",
            "doing",
        ])
        .output()
        .unwrap();
    assert!(!claim_unserved.status.success());
    let err2 = String::from_utf8_lossy(&claim_unserved.stderr);
    assert!(err2.contains("unfinished"), "{err2}");
    assert!(!err2.contains("secret"), "{err2}");

    ok(&s1_home, &["--project", "beta", "done", "BET-1"]);
    ok(
        &m1.mac(),
        &[
            "--project",
            "s1/alpha",
            "claim",
            "ALF-1",
            "--uid",
            &alf1_uid,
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
fn source_ls_eligible_counts_requests_with_ten_links_into_one_neighbour() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let m = Machines::studio_only();
    let home = m.studio();
    let alf_dir = m.dir.path().join("cnt_alf");
    let bet_dir = m.dir.path().join("cnt_bet");
    let gam_dir = m.dir.path().join("cnt_gam");
    ok(
        &home,
        &[
            "project",
            "add",
            "alf",
            "--backend",
            "markdown",
            "--path",
            alf_dir.to_str().unwrap(),
            "--prefix",
            "ALF",
        ],
    );
    ok(
        &home,
        &[
            "project",
            "add",
            "bet",
            "--backend",
            "markdown",
            "--path",
            bet_dir.to_str().unwrap(),
            "--prefix",
            "BET",
        ],
    );
    ok(
        &home,
        &[
            "project",
            "add",
            "gam",
            "--backend",
            "markdown",
            "--path",
            gam_dir.to_str().unwrap(),
            "--prefix",
            "GAM",
        ],
    );

    for i in 1..=10 {
        ok(&home, &["--project", "alf", "add", &format!("Alpha {i}")]);
        ok(&home, &["--project", "bet", "add", &format!("Beta {i}")]);
        ok(&home, &["--project", "bet", "done", &format!("BET-{i}")]);
        ok(
            &home,
            &[
                "--project",
                "alf",
                "depends",
                "add",
                &format!("ALF-{i}"),
                &format!("BET-{i}"),
            ],
        );
    }

    let storage: Arc<dyn cadet_server::storage::Storage> = Arc::new(
        ConfiguredStorage::open(home, Some(&["alf".into(), "bet".into(), "gam".into()])).unwrap(),
    );
    let list_projects_hits = Arc::new(AtomicUsize::new(0));
    let bet_cfg_hits = Arc::new(AtomicUsize::new(0));
    let bet_tasks_hits = Arc::new(AtomicUsize::new(0));
    let gam_cfg_hits = Arc::new(AtomicUsize::new(0));
    let gam_scan_hits = Arc::new(AtomicUsize::new(0));

    let lp = list_projects_hits.clone();
    let bc = bet_cfg_hits.clone();
    let bt = bet_tasks_hits.clone();
    let gc = gam_cfg_hits.clone();
    let gs = gam_scan_hits.clone();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (shutdown, stopped) = oneshot::channel();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let router = build_router(AppState::new(storage, TOKEN.into(), 2 * 1024 * 1024)).layer(
                axum::middleware::from_fn(
                    move |req: axum::http::Request<axum::body::Body>,
                          next: axum::middleware::Next| {
                        let lp = lp.clone();
                        let bc = bc.clone();
                        let bt = bt.clone();
                        let gc = gc.clone();
                        let gs = gs.clone();
                        async move {
                            let path = req.uri().path().to_string();
                            if path == "/v1/projects" {
                                lp.fetch_add(1, Ordering::SeqCst);
                            } else if path == "/v1/projects/bet/config" {
                                bc.fetch_add(1, Ordering::SeqCst);
                            } else if path == "/v1/projects/bet/scan" {
                                bt.fetch_add(1, Ordering::SeqCst);
                            } else if path == "/v1/projects/gam/config" {
                                gc.fetch_add(1, Ordering::SeqCst);
                            } else if path == "/v1/projects/gam/scan" {
                                gs.fetch_add(1, Ordering::SeqCst);
                            }
                            next.run(req).await
                        }
                    },
                ),
            );
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            ready_tx.send(()).unwrap();
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stopped.await;
                })
                .await;
        });
    });
    ready_rx.recv().unwrap();

    cadet(&m.mac())
        .args(["source", "add", "cnt", "--url", &url, "--token-stdin"])
        .write_stdin(TOKEN)
        .assert()
        .success();

    ok(&m.mac(), &["--project", "cnt/bet", "ls"]);

    list_projects_hits.store(0, Ordering::SeqCst);
    bet_cfg_hits.store(0, Ordering::SeqCst);
    bet_tasks_hits.store(0, Ordering::SeqCst);
    gam_cfg_hits.store(0, Ordering::SeqCst);
    gam_scan_hits.store(0, Ordering::SeqCst);

    let out = ok(
        &m.mac(),
        &["--project", "cnt/alf", "ls", "--eligible", "--json"],
    );
    let val: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(val["tasks"].as_array().unwrap().len(), 10);
    assert_eq!(list_projects_hits.load(Ordering::SeqCst), 1);
    assert_eq!(bet_cfg_hits.load(Ordering::SeqCst), 1);
    assert_eq!(bet_tasks_hits.load(Ordering::SeqCst), 1);
    assert_eq!(gam_cfg_hits.load(Ordering::SeqCst), 0);
    assert_eq!(gam_scan_hits.load(Ordering::SeqCst), 0);

    let _ = shutdown.send(());
    let _ = thread.join();
}

#[test]
fn source_missing_neighbour_folder_reports_unreadable_and_claim_goes_to_server() {
    let m = Machines::studio_only();
    let home = m.studio();
    let alf_dir = m.dir.path().join("unr_alf");
    let bet_dir = m.dir.path().join("unr_bet");
    ok(
        &home,
        &[
            "project",
            "add",
            "alf",
            "--backend",
            "markdown",
            "--path",
            alf_dir.to_str().unwrap(),
            "--prefix",
            "ALF",
        ],
    );
    ok(
        &home,
        &[
            "project",
            "add",
            "bet",
            "--backend",
            "markdown",
            "--path",
            bet_dir.to_str().unwrap(),
            "--prefix",
            "BET",
        ],
    );
    let cfg_p = alf_dir.join("project.toml");
    let mut cfg = std::fs::read_to_string(&cfg_p).unwrap();
    cfg.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n");
    std::fs::write(&cfg_p, cfg).unwrap();

    ok(&home, &["--project", "alf", "add", "Alpha 1"]);
    ok(&home, &["--project", "bet", "add", "Beta 1"]);
    ok(
        &home,
        &["--project", "alf", "depends", "add", "ALF-1", "BET-1"],
    );

    let storage = ConfiguredStorage::open(home, Some(&["alf".into(), "bet".into()])).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let _server = Server::start_with(Arc::new(storage), listener);

    cadet(&m.mac())
        .args(["source", "add", "unr", "--url", &url, "--token-stdin"])
        .write_stdin(TOKEN)
        .assert()
        .success();

    let shown = serde_json::from_str::<Value>(&ok(
        &m.mac(),
        &["--project", "unr/alf", "show", "ALF-1", "--json"],
    ))
    .unwrap();
    let uid = shown["task"]["uid"].as_str().unwrap().to_string();
    ok(&m.mac(), &["--project", "unr/bet", "ls"]);

    std::fs::remove_dir_all(&bet_dir).unwrap();
    let shown_after = serde_json::from_str::<Value>(&ok(
        &m.mac(),
        &["--project", "unr/alf", "show", "ALF-1", "--json"],
    ))
    .unwrap();
    assert_eq!(
        shown_after["task"]["waits"][0]["reason"],
        "unreadable_project"
    );
    assert_eq!(shown_after["task"]["waits"][0]["project"], "unr/bet");

    let claim = cadet(&m.mac())
        .args([
            "--project",
            "unr/alf",
            "claim",
            "ALF-1",
            "--uid",
            &uid,
            "--owner",
            "bob",
            "--from",
            "todo",
            "--to",
            "doing",
        ])
        .output()
        .unwrap();
    assert!(!claim.status.success());
    let err = String::from_utf8_lossy(&claim.stderr);
    assert!(
        err.contains("unreadable_project") && !err.contains("unr/alf") && err.contains("bet"),
        "{err}"
    );
}

#[test]
fn source_against_standalone_server_keeps_working() {
    let db = tempfile::NamedTempFile::new().unwrap();
    let storage =
        Arc::new(cadet_server::storage::sqlite::SqliteStorage::open(db.path(), 3600).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let _server = Server::start_with(storage, listener);

    cadet_backend_remote::RemoteServer::new(&url, TOKEN)
        .unwrap()
        .project("default")
        .unwrap()
        .create_project("[project]\nid = \"default\"\nname = \"Default\"\nprefix = \"DEF\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n")
        .unwrap();

    let m = Machines::studio_only();
    let home = m.mac();
    cadet(&home)
        .args(["source", "add", "old", "--url", &url, "--token-stdin"])
        .write_stdin(TOKEN)
        .assert()
        .success();
    ok(
        &home,
        &["--project", "old/default", "add", "Standalone server task"],
    );
    let ls_out = ok(&home, &["--project", "old/default", "ls", "--eligible"]);
    assert!(ls_out.contains("Standalone server task"), "{ls_out}");
}

#[test]
fn source_standalone_server_refuses_delete_until_link_removed() {
    let db = tempfile::NamedTempFile::new().unwrap();
    let storage =
        Arc::new(cadet_server::storage::sqlite::SqliteStorage::open(db.path(), 3600).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let _server = Server::start_with(storage, listener);

    let remote = cadet_backend_remote::RemoteServer::new(&url, TOKEN).unwrap();
    remote
        .project("alf")
        .unwrap()
        .create_project("[project]\nid = \"alf\"\nname = \"Alf\"\nprefix = \"ALF\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n")
        .unwrap();
    remote
        .project("bet")
        .unwrap()
        .create_project("[project]\nid = \"bet\"\nname = \"Bet\"\nprefix = \"BET\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n")
        .unwrap();

    let m = Machines::studio_only();
    let home = m.mac();
    cadet(&home)
        .args(["source", "add", "std", "--url", &url, "--token-stdin"])
        .write_stdin(TOKEN)
        .assert()
        .success();
    ok(&home, &["--project", "std/alf", "add", "Alpha 1"]);
    ok(&home, &["--project", "std/bet", "add", "Beta 1"]);
    ok(
        &home,
        &["--project", "std/alf", "depends", "add", "ALF-1", "BET-1"],
    );

    let rm_refused = cadet(&home)
        .args(["--project", "std/bet", "rm", "BET-1"])
        .output()
        .unwrap();
    assert!(!rm_refused.status.success());
    let err = String::from_utf8_lossy(&rm_refused.stderr);
    assert!(err.contains("ALF-1") && err.contains("std/alf"), "{err}");

    ok(
        &home,
        &[
            "--project",
            "std/alf",
            "depends",
            "remove",
            "ALF-1",
            "BET-1",
        ],
    );
    ok(&home, &["--project", "std/bet", "rm", "BET-1"]);
}

#[test]
fn source_broken_file_in_neighbour_marks_incomplete_snapshot_and_blocks_claim() {
    let mut m = Machines::new();
    m.add_project(&m.studio(), "alf", "markdown");
    m.add_project(&m.studio(), "bet", "markdown");
    m.start();
    m.add_source("std", &[]);
    ok(&m.mac(), &["--project", "std/alf", "add", "Alpha 1"]);
    ok(&m.mac(), &["--project", "std/bet", "add", "Beta 1"]);
    ok(&m.mac(), &["--project", "std/bet", "done", "BET-1"]);
    ok(
        &m.mac(),
        &["--project", "std/alf", "depends", "add", "ALF-1", "BET-1"],
    );

    // Damage a task file in neighbour `bet` on the server so it cannot be opened.
    ok(&m.mac(), &["--project", "std/bet", "add", "Beta 2"]);
    ok(&m.mac(), &["--project", "std/bet", "ls"]);
    let damaged = m.path("bet").join("beta-2.md");
    assert!(damaged.is_file());
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&damaged, std::fs::Permissions::from_mode(0o000)).unwrap();
    }

    let ls_out = ok(
        &m.mac(),
        &["--project", "std/alf", "ls", "--eligible", "--json"],
    );
    let ls_val: Value = serde_json::from_str(&ls_out).unwrap();
    assert!(ls_val["tasks"].as_array().unwrap().is_empty(), "{ls_out}");

    let show_out = ok(
        &m.mac(),
        &["--project", "std/alf", "show", "ALF-1", "--json"],
    );
    let show_val: Value = serde_json::from_str(&show_out).unwrap();
    let uid = show_val["task"]["uid"].as_str().unwrap().to_string();
    assert_eq!(
        show_val["task"]["depends_on"][0]["reason"],
        "incomplete_snapshot"
    );

    let claim = cadet(&m.mac())
        .args([
            "--project",
            "std/alf",
            "claim",
            "ALF-1",
            "--uid",
            &uid,
            "--owner",
            "bob",
            "--from",
            "todo",
            "--to",
            "doing",
        ])
        .output()
        .unwrap();
    assert!(!claim.status.success());
    let claim_err = String::from_utf8_lossy(&claim.stderr);
    assert!(claim_err.contains("incomplete_snapshot"), "{claim_err}");
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&damaged, std::fs::Permissions::from_mode(0o644));
    }
}

#[test]
fn source_renamed_project_on_server_resolves_links_without_stale_index_blocking() {
    let mut m = Machines::new();
    m.add_project(&m.studio(), "alf", "markdown");
    m.add_project(&m.studio(), "bet", "markdown");
    m.start();
    m.add_source("std", &[]);
    ok(&m.mac(), &["--project", "std/alf", "add", "Alpha 1"]);
    ok(&m.mac(), &["--project", "std/alf", "add", "Alpha 2"]);
    ok(&m.mac(), &["--project", "std/bet", "add", "Beta 1"]);
    ok(&m.mac(), &["--project", "std/bet", "done", "BET-1"]);
    ok(&m.mac(), &["--project", "std/alf", "done", "ALF-1"]);
    ok(
        &m.mac(),
        &["--project", "std/alf", "depends", "add", "ALF-2", "ALF-1"],
    );
    ok(
        &m.mac(),
        &["--project", "std/alf", "depends", "add", "ALF-2", "BET-1"],
    );
    // Warm up index.db with `std/bet` tasks.
    ok(&m.mac(), &["--project", "std/bet", "ls"]);

    // Rename `bet` -> `bet2` on the server config while `std/bet` rows remain in client's index.db.
    let listener = m.stop_keeping_port();
    let cfg_path = m.studio().join("config.toml");
    let cfg = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("[projects.bet]", "[projects.bet2]");
    std::fs::write(&cfg_path, cfg).unwrap();
    m.start_on(listener);

    let ls_out = ok(
        &m.mac(),
        &["--project", "std/alf", "ls", "--eligible", "--json"],
    );
    let ls_val: Value = serde_json::from_str(&ls_out).unwrap();
    let keys: Vec<&str> = ls_val["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["key"].as_str())
        .collect();
    assert!(keys.contains(&"ALF-2"), "{ls_out}");
}
