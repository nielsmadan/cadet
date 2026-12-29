use crate::shared;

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
    let mut cmd = Command::from_std(shared::cadet(home));
    cmd.current_dir(home.parent().unwrap());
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
    ok(
        &m.mac(),
        &["source", "rename", "studio/base", "--prefix", "WOR"],
    );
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
    assert!(
        attached
            .err
            .contains("prefix `WOR` is already used by project `studio/base`"),
        "{}",
        attached.err
    );
    assert!(
        attached.err.contains("cadet source rename studio/base"),
        "{}",
        attached.err
    );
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
    use std::os::unix::process::{CommandExt, ExitStatusExt};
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

    let mut command = shared::cadet(&m.mac());
    command
        .args(["source", "add", "again", "--url", &m.url()])
        .stdin(terminal.try_clone().unwrap())
        .stderr(terminal.try_clone().unwrap())
        .stdout(std::process::Stdio::null());
    // Reset SIGINT so an inherited SIG_IGN does not mask Ctrl-C in the child.
    unsafe {
        command.pre_exec(|| {
            if libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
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

        cadet(&m.mac())
            .args([
                "--project",
                project,
                "edit",
                &key,
                "--append-body-file",
                "-",
            ])
            .write_stdin("Source note")
            .assert()
            .success();
        let show = || -> Value {
            serde_json::from_str(&ok(
                &m.mac(),
                &["--project", project, "show", &key, "--json"],
            ))
            .unwrap()
        };
        let appended = show();
        assert_eq!(
            appended["task"]["body"],
            format!("{expected_body}\nSource note\n")
        );
        let replace = |revision: &str| {
            cadet(&m.mac())
                .args([
                    "--project",
                    project,
                    "edit",
                    &key,
                    "--body-file",
                    "-",
                    "--if-revision",
                    revision,
                ])
                .write_stdin(expected_body)
                .assert()
        };
        replace(edited["revision"].as_str().unwrap())
            .failure()
            .stderr(predicates::str::contains(format!(
                "cadet show {project}/{key} --json"
            )));
        assert_eq!(show(), appended);
        replace(appended["revision"].as_str().unwrap()).success();
        assert_eq!(show()["task"]["body"], expected_body);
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

struct FaultState {
    supports_transfer: std::sync::atomic::AtomicBool,
    offline: std::sync::atomic::AtomicBool,
    drop_after_next_key: std::sync::atomic::AtomicBool,
    drop_before_put: std::sync::atomic::AtomicBool,
    drop_after_put: std::sync::atomic::AtomicBool,
    kill_after_put_ok: std::sync::atomic::AtomicBool,
    requests: std::sync::Mutex<Vec<(String, String)>>,
}

impl FaultState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            supports_transfer: std::sync::atomic::AtomicBool::new(true),
            offline: std::sync::atomic::AtomicBool::new(false),
            drop_after_next_key: std::sync::atomic::AtomicBool::new(false),
            drop_before_put: std::sync::atomic::AtomicBool::new(false),
            drop_after_put: std::sync::atomic::AtomicBool::new(false),
            kill_after_put_ok: std::sync::atomic::AtomicBool::new(false),
            requests: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn clear_requests(&self) {
        self.requests.lock().unwrap().clear();
    }

    fn take_requests(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

struct FaultStorage {
    inner: ConfiguredStorage,
    faults: Arc<FaultState>,
}

impl cadet_server::storage::Storage for FaultStorage {
    fn checks_operations(&self) -> bool {
        self.inner.checks_operations()
    }

    fn supports_transfer(&self) -> bool {
        self.faults
            .supports_transfer
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn check_transfer_readiness(
        &self,
        project_id: &str,
    ) -> cadet_server::storage::BoxFuture<'_, Result<(), cadet_server::storage::StorageError>> {
        self.inner.check_transfer_readiness(project_id)
    }

    fn lookup_transfer(
        &self,
        project_id: &str,
        key: cadet_core::TaskKey,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<
            Option<cadet_remote_protocol::TransferLookupResponse>,
            cadet_server::storage::StorageError,
        >,
    > {
        self.inner.lookup_transfer(project_id, key)
    }

    fn health_check(
        &self,
    ) -> cadet_server::storage::BoxFuture<'_, Result<(), cadet_server::storage::StorageError>> {
        self.inner.health_check()
    }

    fn list_projects(
        &self,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<Vec<cadet_server::storage::ProjectRecord>, cadet_server::storage::StorageError>,
    > {
        self.inner.list_projects()
    }

    fn create_project(
        &self,
        id: String,
        config_toml: String,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<cadet_server::storage::ProjectRecord, cadet_server::storage::StorageError>,
    > {
        self.inner.create_project(id, config_toml)
    }

    fn get_project(
        &self,
        project_id: &str,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<Option<cadet_server::storage::ProjectRecord>, cadet_server::storage::StorageError>,
    > {
        self.inner.get_project(project_id)
    }

    fn save_project_config(
        &self,
        project_id: &str,
        config_toml: String,
        expected_version: Option<i64>,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<cadet_server::storage::ProjectRecord, cadet_server::storage::StorageError>,
    > {
        self.inner
            .save_project_config(project_id, config_toml, expected_version)
    }

    fn allocate_key_number(
        &self,
        project_id: &str,
        prefix: &str,
    ) -> cadet_server::storage::BoxFuture<'_, Result<u32, cadet_server::storage::StorageError>>
    {
        self.inner.allocate_key_number(project_id, prefix)
    }

    fn get_task(
        &self,
        project_id: &str,
        uid: cadet_core::TaskUid,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<Option<cadet_core::Task>, cadet_server::storage::StorageError>,
    > {
        self.inner.get_task(project_id, uid)
    }

    fn put_task(
        &self,
        project_id: &str,
        task: cadet_core::Task,
        expected: Option<cadet_core::Revision>,
        intent: cadet_server::storage::WriteIntent,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<
            (cadet_core::Revision, cadet_server::storage::Written),
            cadet_server::storage::StorageError,
        >,
    > {
        self.inner.put_task(project_id, task, expected, intent)
    }

    fn delete_task(
        &self,
        project_id: &str,
        uid: cadet_core::TaskUid,
        expected: Option<cadet_core::Revision>,
        command: Option<cadet_core::TaskUid>,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<cadet_server::storage::Written, cadet_server::storage::StorageError>,
    > {
        self.inner.delete_task(project_id, uid, expected, command)
    }

    fn delete_task_with_key(
        &self,
        project_id: &str,
        uid: cadet_core::TaskUid,
        expected: Option<cadet_core::Revision>,
        expected_key: Option<cadet_core::TaskKey>,
        strict_revision: bool,
        parent_aware: bool,
        command: Option<cadet_core::TaskUid>,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<cadet_server::storage::Written, cadet_server::storage::StorageError>,
    > {
        self.inner.delete_task_with_key(
            project_id,
            uid,
            expected,
            expected_key,
            strict_revision,
            parent_aware,
            command,
        )
    }

    fn scan(
        &self,
        project_id: &str,
        since: Option<&str>,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<cadet_server::storage::ScanResult, cadet_server::storage::StorageError>,
    > {
        self.inner.scan(project_id, since)
    }

    fn unowned_task_uids(
        &self,
        project_id: &str,
    ) -> cadet_server::storage::BoxFuture<
        '_,
        Result<Vec<cadet_core::TaskUid>, cadet_server::storage::StorageError>,
    > {
        self.inner.unowned_task_uids(project_id)
    }
}

fn start_fault_server(
    home: PathBuf,
    allowed: Option<Vec<String>>,
    faults: Arc<FaultState>,
    listener: TcpListener,
) -> Server {
    let inner = ConfiguredStorage::open(home, allowed.as_deref()).unwrap();
    let storage: Arc<dyn cadet_server::storage::Storage> = Arc::new(FaultStorage {
        inner,
        faults: Arc::clone(&faults),
    });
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
            let faults_mw = Arc::clone(&faults);
            let router = build_router(AppState::new(storage, TOKEN.into(), 2 * 1024 * 1024)).layer(
                axum::middleware::from_fn(
                    move |req: axum::extract::Request, next: axum::middleware::Next| {
                        let faults = Arc::clone(&faults_mw);
                        async move {
                            use axum::response::IntoResponse;
                            use std::sync::atomic::Ordering;
                            let method = req.method().as_str().to_string();
                            let path = req.uri().path().to_string();
                            faults
                                .requests
                                .lock()
                                .unwrap()
                                .push((method.clone(), path.clone()));
                            if faults.offline.load(Ordering::SeqCst) {
                                return axum::http::StatusCode::BAD_GATEWAY.into_response();
                            }
                            if method == "PUT"
                                && path.contains("/tasks/")
                                && faults.drop_before_put.swap(false, Ordering::SeqCst)
                            {
                                faults.offline.store(true, Ordering::SeqCst);
                                return axum::http::StatusCode::BAD_GATEWAY.into_response();
                            }
                            let resp = next.run(req).await;
                            if method == "POST"
                                && path.ends_with("/next-key")
                                && resp.status().is_success()
                                && faults.drop_after_next_key.swap(false, Ordering::SeqCst)
                            {
                                faults.offline.store(true, Ordering::SeqCst);
                                return axum::http::StatusCode::BAD_GATEWAY.into_response();
                            }
                            if method == "PUT"
                                && path.contains("/tasks/")
                                && resp.status().is_success()
                            {
                                if faults.drop_after_put.swap(false, Ordering::SeqCst) {
                                    faults.offline.store(true, Ordering::SeqCst);
                                    return axum::http::StatusCode::BAD_GATEWAY.into_response();
                                }
                                if faults.kill_after_put_ok.swap(false, Ordering::SeqCst) {
                                    faults.offline.store(true, Ordering::SeqCst);
                                }
                            }
                            resp
                        }
                    },
                ),
            );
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
    Server {
        listener,
        shutdown: Some(shutdown),
        thread: Some(thread),
    }
}

#[test]
fn transfer_to_source_dry_run_execute_old_key_hidden_and_cross_machine_links() {
    let mut m = Machines::studio_only();
    m.add_project(&m.studio(), "secret", "markdown");
    let faults = FaultState::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    m.server = Some(start_fault_server(
        m.studio(),
        Some(vec!["work".into(), "base".into()]),
        Arc::clone(&faults),
        listener,
    ));
    m.add_source("studio", &[]);

    // Add tasks in local `own`: OWN-1 already exists; add OWN-2, OWN-3, OWN-4.
    ok(&m.mac(), &["--project", "own", "add", "Prereq A"]);
    ok(&m.mac(), &["--project", "own", "add", "Dependent B"]);
    ok(&m.mac(), &["--project", "own", "add", "Staying C"]);
    ok(
        &m.mac(),
        &["--project", "own", "depends", "add", "OWN-3", "OWN-2"],
    );
    ok(
        &m.mac(),
        &["--project", "own", "depends", "add", "OWN-4", "OWN-3"],
    );

    // 1) Dry run refuses cross-machine link (staying OWN-4 depends on OWN-3) and writes nothing / takes no key!
    faults.clear_requests();
    refused(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-2",
            "OWN-3",
            "--to",
            "studio/work",
            "--dry-run",
        ],
        "OWN-4",
    );
    let reqs = faults.take_requests();
    assert!(
        !reqs
            .iter()
            .any(|(method, _)| method == "POST" || method == "PUT" || method == "DELETE"),
        "dry-run must never write or reserve a key: {reqs:?}"
    );

    // Remove staying link, verify dry-run on OWN-1 succeeds without reserving a key on server.
    ok(
        &m.mac(),
        &["--project", "own", "depends", "remove", "OWN-4", "OWN-3"],
    );
    faults.clear_requests();
    let dry_out = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-1",
            "--to",
            "studio/work",
            "--dry-run",
            "--json",
        ],
    );
    let dry_val: Value = serde_json::from_str(&dry_out).unwrap();
    assert_eq!(dry_val["dry_run"], true);
    assert_eq!(dry_val["ready"], true);
    let dry_reqs = faults.take_requests();
    assert!(
        !dry_reqs
            .iter()
            .any(|(method, _)| method == "POST" || method == "PUT" || method == "DELETE"),
        "dry-run must never write or reserve a key: {dry_reqs:?}"
    );

    // 2) Claim OWN-1 locally, then transfer OWN-1 -> studio/work and verify UID, owner, and old-key show!
    claim(&m.mac(), "own", "OWN-1");
    let before_own1: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-1", "--json"],
    ))
    .unwrap();
    let uid1 = before_own1["task"]["uid"].as_str().unwrap().to_string();

    let moved_out = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-1",
            "--to",
            "studio/work",
            "--json",
        ],
    );
    let moved_val: Value = serde_json::from_str(&moved_out).unwrap();
    assert_eq!(moved_val["moved"][0]["uid"], uid1);
    assert_eq!(moved_val["moved"][0]["to_key"], "WOR-1");
    assert_eq!(moved_val["moved"][0]["owner"], "mac");

    // `show OWN-1` on laptop follows to `studio/work/WOR-1`!
    let shown_old = ok(&m.mac(), &["--project", "own", "show", "OWN-1"]);
    assert!(
        shown_old.contains("OWN-1 is now studio/work/WOR-1"),
        "{shown_old}"
    );
    let shown_old_json: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-1", "--json"],
    ))
    .unwrap();
    assert_eq!(shown_old_json["task"]["project"], "studio/work");
    assert_eq!(shown_old_json["task"]["key"], "WOR-1");
    assert_eq!(shown_old_json["moved_from"]["project"], "own");
    assert_eq!(shown_old_json["moved_from"]["key"], "OWN-1");

    // `undo` on BOTH local source and server target refuses without suggesting a refused remote transfer!
    let src_undo = run(&m.mac(), &["--project", "own", "undo", "--force"]);
    assert!(!src_undo.ok);
    assert!(
        src_undo.err.contains("cannot be undone") && src_undo.err.contains("manually"),
        "{}",
        src_undo.err
    );
    assert!(
        !src_undo
            .err
            .contains("cadet --project studio/work transfer"),
        "{}",
        src_undo.err
    );
    refused(
        &m.studio(),
        &["--project", "work", "undo", "--force"],
        "cannot be undone",
    );

    // 3) Move linked pair OWN-2 & OWN-3 together -> studio/work: both move, link stays intact!
    //    `--json` must not emit stderr progress lines.
    let chain_ran = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-3",
            "OWN-2",
            "--to",
            "studio/work",
            "--json",
        ],
    );
    assert!(chain_ran.ok, "{}", chain_ran.err);
    assert!(
        !chain_ran.err.contains("moved "),
        "progress must not print on --json: {}",
        chain_ran.err
    );
    let chain_val: Value = serde_json::from_str(&chain_ran.out).unwrap();
    assert_eq!(chain_val["moved"].as_array().unwrap().len(), 2);
    // Prereq OWN-2 moved first (WOR-2), dependent OWN-3 moved second (WOR-3).
    assert_eq!(chain_val["moved"][0]["from_key"], "OWN-2");
    assert_eq!(chain_val["moved"][1]["from_key"], "OWN-3");
    let show_dep: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "studio/work", "show", "WOR-3", "--json"],
    ))
    .unwrap();
    assert_eq!(show_dep["task"]["depends_on"][0]["key"], "WOR-2");

    // 4) Move WOR-1 on the server from `work` -> `base` (local-db):
    //    BOTH `studio/work show WOR-1` AND `own show OWN-1` follow to `studio/base/BAS-1`!
    ok(
        &m.studio(),
        &["--project", "work", "transfer", "WOR-1", "--to", "base"],
    );
    let show_srv = ok(&m.mac(), &["--project", "studio/work", "show", "WOR-1"]);
    assert!(
        show_srv.contains("WOR-1 is now studio/base/BAS-1"),
        "{show_srv}"
    );
    let show_hop2 = ok(&m.mac(), &["--project", "own", "show", "OWN-1"]);
    assert!(
        show_hop2.contains("OWN-1 is now studio/base/BAS-1"),
        "{show_hop2}"
    );

    // `depends add` on `studio/work` follows old key `WOR-1` -> links to `studio/base/BAS-1`!
    ok(
        &m.mac(),
        &[
            "--project",
            "studio/work",
            "depends",
            "add",
            "WOR-2",
            "WOR-1",
        ],
    );
    let show_w2: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "studio/work", "show", "WOR-2", "--json"],
    ))
    .unwrap();
    let deps_w2 = show_w2["task"]["depends_on"].as_array().unwrap();
    assert!(
        deps_w2
            .iter()
            .any(|d| d["project"] == "studio/base" && d["key"] == "BAS-1"),
        "{show_w2}"
    );

    // 5) Move WOR-3 on the server to UNSERVED `secret`: `show WOR-3` refuses without leaking `secret` or `SEC-1`!
    ok(
        &m.studio(),
        &["--project", "work", "transfer", "WOR-3", "--to", "secret"],
    );
    let hidden_ran = run(&m.mac(), &["--project", "studio/work", "show", "WOR-3"]);
    assert!(!hidden_ran.ok);
    assert!(
        hidden_ran.err.contains("server does not show"),
        "{}",
        hidden_ran.err
    );
    assert!(
        !hidden_ran.err.contains("secret") && !hidden_ran.err.contains("SEC-1"),
        "{}",
        hidden_ran.err
    );
}

#[test]
fn transfer_to_older_server_refused_fresh_without_writing_and_names_server_update() {
    let mut m = Machines::studio_only();
    let faults = FaultState::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    m.server = Some(start_fault_server(
        m.studio(),
        None,
        Arc::clone(&faults),
        listener,
    ));
    m.add_source("studio", &[]);

    // Verify fresh `supports_transfer` check refuses an older server without writing anything.
    // (In-process ETag bypass on the same `RemoteBackend` is pinned in `backend-remote/tests/backend.rs`.)
    ok(&m.mac(), &["--project", "studio/work", "ls"]);

    // Roll back server (`supports_transfer = false`) without changing project.toml.
    faults
        .supports_transfer
        .store(false, std::sync::atomic::Ordering::SeqCst);
    faults.clear_requests();
    refused(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-1",
            "--to",
            "studio/work",
            "--dry-run",
        ],
        "update `cadet-server` on the server",
    );
    let reqs = faults.take_requests();
    assert!(
        !reqs
            .iter()
            .any(|(method, _)| method == "POST" || method == "PUT"),
        "older server refusal must not reserve or write: {reqs:?}"
    );

    // Upgrade server (`supports_transfer = true`): fresh check detects it and transfer succeeds!
    faults
        .supports_transfer
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let moved = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-1",
            "--to",
            "studio/work",
        ],
    );
    assert!(moved.contains("OWN-1 -> studio/work/WOR-1"), "{moved}");
}

#[test]
fn transfer_to_source_faults_drop_answer_before_and_after_put_and_kill_between_put_and_delete_single_and_group()
 {
    let mut m = Machines::studio_only();
    let faults = FaultState::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    m.server = Some(start_fault_server(
        m.studio(),
        None,
        Arc::clone(&faults),
        listener,
    ));
    m.add_source("studio", &[]);

    // Add tasks for single-task and 3-task linked-group fault scenarios.
    for title in [
        "Single drop after next-key",
        "Single drop after put",
        "Single kill between put and delete",
        "Group1 A",
        "Group1 B",
        "Group1 C",
        "Group2 A",
        "Group2 B",
        "Group2 C",
        "Cancel target",
        "Taken key task",
    ] {
        ok(&m.mac(), &["--project", "own", "add", title]);
    }
    // OWN-1 is "a local task"; OWN-2..OWN-12 are the 11 added above.
    // Link Group1 (OWN-5 -> OWN-6 -> OWN-7) and Group2 (OWN-8 -> OWN-9 -> OWN-10).
    ok(
        &m.mac(),
        &["--project", "own", "depends", "add", "OWN-6", "OWN-5"],
    );
    ok(
        &m.mac(),
        &["--project", "own", "depends", "add", "OWN-7", "OWN-6"],
    );
    ok(
        &m.mac(),
        &["--project", "own", "depends", "add", "OWN-9", "OWN-8"],
    );
    ok(
        &m.mac(),
        &["--project", "own", "depends", "add", "OWN-10", "OWN-9"],
    );

    // 1) Drop answer AFTER server stored POST /next-key (before PUT) — single task OWN-2.
    faults
        .drop_after_next_key
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let ran = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-2",
            "--to",
            "studio/work",
        ],
    );
    assert!(!ran.ok);
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let resumed = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-2",
            "--to",
            "studio/work",
        ],
    );
    assert!(resumed.contains("OWN-2 -> studio/work/"), "{resumed}");

    // 2) Drop answer AFTER server stored PUT — single task OWN-3.
    faults
        .drop_after_put
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let ran = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-3",
            "--to",
            "studio/work",
        ],
    );
    assert!(!ran.ok);
    // Source task OWN-3 must still be present!
    ok(&m.mac(), &["--project", "own", "show", "OWN-3"]);
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);
    faults.clear_requests();
    let resumed = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-3",
            "--to",
            "studio/work",
        ],
    );
    assert!(resumed.contains("OWN-3 -> studio/work/"), "{resumed}");
    let retry_reqs = faults.take_requests();
    assert!(
        !retry_reqs
            .iter()
            .any(|(method, _)| method == "POST" || method == "PUT"),
        "retry after stored PUT must not reserve a new key or PUT again: {retry_reqs:?}"
    );

    // 2b) Drop answer after PUT (note stays Reserved), edit server copy meanwhile -> resume finishes & keeps edit!
    ok(
        &m.mac(),
        &["--project", "own", "add", "Task 13 reserved edit"],
    );
    faults
        .drop_after_put
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let ran_13 = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-13",
            "--to",
            "studio/work",
        ],
    );
    assert!(!ran_13.ok);
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);
    // Find OWN-13's stored key on studio/work and edit it on the server before resuming.
    let srv_ls_13: Value =
        serde_json::from_str(&ok(&m.studio(), &["--project", "work", "ls", "--json"])).unwrap();
    let srv_key_13 = srv_ls_13["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["title"] == "Task 13 reserved edit")
        .expect("PUT must have landed on server")["key"]
        .as_str()
        .unwrap()
        .to_string();
    ok(
        &m.studio(),
        &[
            "--project",
            "work",
            "set",
            &srv_key_13,
            "title=Task 13 edited on server",
        ],
    );
    let resumed_13 = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-13",
            "--to",
            "studio/work",
        ],
    );
    assert!(
        resumed_13.contains("OWN-13 -> studio/work/"),
        "{resumed_13}"
    );
    let show_13: Value = serde_json::from_str(&ok(
        &m.studio(),
        &["--project", "work", "show", &srv_key_13, "--json"],
    ))
    .unwrap();
    assert_eq!(show_13["task"]["title"], "Task 13 edited on server");

    // 3) Kill server BETWEEN PUT (200 OK) and source removal — single task OWN-4.
    faults
        .kill_after_put_ok
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let ran = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-4",
            "--to",
            "studio/work",
        ],
    );
    assert!(!ran.ok);
    // Source OWN-4 still exists and intent is at Written!
    ok(&m.mac(), &["--project", "own", "show", "OWN-4"]);
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let resumed = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-4",
            "--to",
            "studio/work",
        ],
    );
    assert!(resumed.contains("OWN-4 -> studio/work/"), "{resumed}");

    // 4) Drop answer AFTER PUT for a 3-task linked group (OWN-5, OWN-6, OWN-7) -> resume finishes all 3 with links intact!
    faults
        .drop_after_put
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let ran = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-7",
            "OWN-6",
            "OWN-5",
            "--to",
            "studio/work",
        ],
    );
    assert!(!ran.ok);
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let resumed = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-7",
            "OWN-6",
            "OWN-5",
            "--to",
            "studio/work",
            "--json",
        ],
    );
    let val: Value = serde_json::from_str(&resumed).unwrap();
    let moved4 = val["moved"].as_array().unwrap();
    assert_eq!(moved4.len(), 3);
    let k5 = moved4.iter().find(|x| x["from_key"] == "OWN-5").unwrap()["to_key"]
        .as_str()
        .unwrap();
    let k6 = moved4.iter().find(|x| x["from_key"] == "OWN-6").unwrap()["to_key"]
        .as_str()
        .unwrap();
    let k7 = moved4.iter().find(|x| x["from_key"] == "OWN-7").unwrap()["to_key"]
        .as_str()
        .unwrap();
    let show_k7: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "studio/work", "show", k7, "--json"],
    ))
    .unwrap();
    assert_eq!(show_k7["task"]["depends_on"][0]["key"], k6);
    let show_k6: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "studio/work", "show", k6, "--json"],
    ))
    .unwrap();
    assert_eq!(show_k6["task"]["depends_on"][0]["key"], k5);
    let own_ls4: Value =
        serde_json::from_str(&ok(&m.mac(), &["--project", "own", "ls", "--json"])).unwrap();
    for moved_key in ["OWN-5", "OWN-6", "OWN-7"] {
        assert!(
            !own_ls4["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["key"] == moved_key),
            "{moved_key} should be gone from own"
        );
    }

    // 5) Kill server BETWEEN PUT and source removal for a 3-task linked group (OWN-8, OWN-9, OWN-10) -> resume finishes all 3!
    faults
        .kill_after_put_ok
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let ran = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-10",
            "OWN-9",
            "OWN-8",
            "--to",
            "studio/work",
        ],
    );
    assert!(!ran.ok);
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let resumed = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-10",
            "OWN-9",
            "OWN-8",
            "--to",
            "studio/work",
            "--json",
        ],
    );
    let val: Value = serde_json::from_str(&resumed).unwrap();
    let moved5 = val["moved"].as_array().unwrap();
    assert_eq!(moved5.len(), 3);
    let k8 = moved5.iter().find(|x| x["from_key"] == "OWN-8").unwrap()["to_key"]
        .as_str()
        .unwrap();
    let k9 = moved5.iter().find(|x| x["from_key"] == "OWN-9").unwrap()["to_key"]
        .as_str()
        .unwrap();
    let k10 = moved5.iter().find(|x| x["from_key"] == "OWN-10").unwrap()["to_key"]
        .as_str()
        .unwrap();
    let show_k10: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "studio/work", "show", k10, "--json"],
    ))
    .unwrap();
    assert_eq!(show_k10["task"]["depends_on"][0]["key"], k9);
    let show_k9: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "studio/work", "show", k9, "--json"],
    ))
    .unwrap();
    assert_eq!(show_k9["task"]["depends_on"][0]["key"], k8);
    let own_ls5: Value =
        serde_json::from_str(&ok(&m.mac(), &["--project", "own", "ls", "--json"])).unwrap();
    for moved_key in ["OWN-8", "OWN-9", "OWN-10"] {
        assert!(
            !own_ls5["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["key"] == moved_key),
            "{moved_key} should be gone from own"
        );
    }

    // Also verify non-JSON multi-task remote move emits stderr progress (`moved 2 of 2`).
    ok(&m.mac(), &["--project", "own", "add", "Progress 1"]);
    ok(&m.mac(), &["--project", "own", "add", "Progress 2"]);
    let prog_ran = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-14",
            "OWN-15",
            "--to",
            "studio/work",
        ],
    );
    assert!(prog_ran.ok, "{}", prog_ran.err);
    assert!(
        prog_ran.err.contains("moved 2 of 2"),
        "expected stderr progress line, got: {}",
        prog_ran.err
    );

    // 6) `--cancel` over a source: unreachable server refuses naming `--cancel --leave-copy`;
    //    reachable server removes untouched copy in ONE conditional DELETE (zero GETs)!
    faults
        .kill_after_put_ok
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let ran = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-11",
            "--to",
            "studio/work",
        ],
    );
    assert!(!ran.ok);
    // Server is still offline!
    refused(
        &m.mac(),
        &["--project", "own", "transfer", "--cancel", "OWN-11"],
        "--cancel --leave-copy",
    );
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);
    faults.clear_requests();
    let cancelled = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "--cancel",
            "OWN-11",
            "--json",
        ],
    );
    let cval: Value = serde_json::from_str(&cancelled).unwrap();
    assert_eq!(cval["cancelled"][0]["removed_target_copy"], true);
    let cancel_reqs = faults.take_requests();
    assert_eq!(
        cancel_reqs.iter().filter(|(m, _)| m == "DELETE").count(),
        1,
        "cancel must send 1 conditional DELETE: {cancel_reqs:?}"
    );
    assert_eq!(
        cancel_reqs
            .iter()
            .filter(|(m, p)| m == "GET" && p.contains("/tasks/"))
            .count(),
        0,
        "cancel must NOT read task before DELETE: {cancel_reqs:?}"
    );

    // 7) Reserved key taken on server meanwhile -> retry stores under next free key without overwriting!
    // Read exact OWN-12 task from `own` so revision matches verbatim.
    let exact_own12 = {
        let reg = cadet_registry::Registry::load_existing(m.mac()).unwrap();
        let proj = reg.find("own").unwrap();
        let lock = reg.lock_tasks(proj, |_| {}).unwrap();
        let app = reg.open_local_app(proj, &lock).unwrap();
        app.reconcile(0).unwrap();
        app.get_by_key(&cadet_core::TaskKey::new("OWN", 12))
            .unwrap()
    };
    let uid12 = exact_own12.uid.as_str().to_string();
    // Add a task on the server so we know a live key on `work`.
    let squatter_out = ok(
        &m.studio(),
        &["--project", "work", "add", "Server squatter"],
    );
    let squatter_key = squatter_out.split_whitespace().next().unwrap().to_string();
    let now = jiff::Timestamp::now();
    let mut planned_target = exact_own12.clone();
    planned_target.key = cadet_core::TaskKey::parse(&squatter_key).unwrap();
    planned_target.updated = now;
    let intent12 = cadet_app::OpenTransfer {
        version: 1,
        uid: uid12.clone(),
        source_project: "own".into(),
        source_key: "OWN-12".into(),
        source_revision: cadet_core::revision(&exact_own12).as_str().to_string(),
        target_project: "studio/work".into(),
        target_is_remote: true,
        reserved_key: Some(squatter_key.clone()),
        target_key: Some(squatter_key.clone()),
        target_written_revision: None,
        target_written_text_hash: None,
        target_committed: false,
        with_sub_tasks: false,
        source_path: None,
        source_text_hash: None,
        source_text: None,
        dropped_frontmatter_keys: vec![],
        stage: cadet_app::TransferStage::Reserved,
        state_override: None,
        priority_override: None,
        drop_fields: false,
        dropped_fields: vec![],
        state_mapped_from: None,
        priority_mapped_from: None,
        batch_uids: vec![uid12],
        target_task: Some(cadet_app::SerializedTask::from_task(&planned_target)),
        created_at: now.to_string(),
    };
    cadet_app::save_open_transfer(&m.mac().join("transfers"), &intent12).unwrap();

    let moved12 = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-12",
            "--to",
            "studio/work",
            "--json",
        ],
    );
    let m12: Value = serde_json::from_str(&moved12).unwrap();
    let new_key = m12["moved"][0]["to_key"].as_str().unwrap();
    assert_ne!(new_key, squatter_key, "must not overwrite squatter key");
    let squatter_show = ok(&m.studio(), &["--project", "work", "show", &squatter_key]);
    assert!(squatter_show.contains("Server squatter"), "{squatter_show}");
    let fwd_show = ok(&m.mac(), &["--project", "own", "show", "OWN-12"]);
    assert!(
        fwd_show.contains(&format!("OWN-12 is now studio/work/{new_key}")),
        "{fwd_show}"
    );
}

#[test]
fn transfer_300_tasks_to_source_counts_requests_and_preserves_all_tasks() {
    let mut m = Machines::studio_only();
    let faults = FaultState::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    m.server = Some(start_fault_server(
        m.studio(),
        None,
        Arc::clone(&faults),
        listener,
    ));
    m.add_source("studio", &[]);

    // Seed 300 tasks in local `own` (local-db or markdown — use local-db `bulk` for fast setup).
    m.add_project(&m.mac(), "bulk", "local-db");
    let mut keys = Vec::with_capacity(300);
    {
        let reg = cadet_registry::Registry::load_existing(m.mac()).unwrap();
        let proj = reg.find("bulk").unwrap();
        let lock = reg.lock_tasks(proj, |_| {}).unwrap();
        let app = reg.open_local_app(proj, &lock).unwrap();
        for i in 1..=300 {
            let t = app.add(&format!("Bulk task {i}")).unwrap();
            keys.push(t.key.to_string());
        }
    }

    faults.clear_requests();
    let start = std::time::Instant::now();
    let mut args = vec!["--project", "bulk", "transfer"];
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    args.extend(key_refs);
    args.extend(["--to", "studio/base", "--json"]);
    let out = ok(&m.mac(), &args);
    let elapsed = start.elapsed();

    let val: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(val["moved"].as_array().unwrap().len(), 300);
    assert!(val.get("failed").is_none());

    let reqs = faults.take_requests();
    let next_keys = reqs
        .iter()
        .filter(|(m, p)| m == "POST" && p.ends_with("/next-key"))
        .count();
    let puts = reqs
        .iter()
        .filter(|(m, p)| m == "PUT" && p.contains("/tasks/"))
        .count();
    let gets = reqs
        .iter()
        .filter(|(m, p)| m == "GET" && p.contains("/tasks/"))
        .count();
    assert_eq!(next_keys, 300, "total reqs: {}", reqs.len());
    assert_eq!(puts, 300, "total reqs: {}", reqs.len());
    assert_eq!(gets, 300, "total reqs: {}", reqs.len());
    assert!(
        reqs.len() <= 903,
        "expected 902 HTTP requests for 300 tasks, got {} (elapsed {:?})",
        reqs.len(),
        elapsed
    );

    let srv_ls: Value =
        serde_json::from_str(&ok(&m.studio(), &["--project", "base", "ls", "--json"])).unwrap();
    assert_eq!(srv_ls["tasks"].as_array().unwrap().len(), 300);
    let src_ls: Value =
        serde_json::from_str(&ok(&m.mac(), &["--project", "bulk", "ls", "--json"])).unwrap();
    assert_eq!(src_ls["tasks"].as_array().unwrap().len(), 0);
}

#[test]
fn transfer_two_client_homes_provenance_and_cancel_at_reserved_and_written() {
    let mut m = Machines::studio_only();
    let faults = FaultState::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    m.server = Some(start_fault_server(
        m.studio(),
        None,
        Arc::clone(&faults),
        listener,
    ));
    m.add_source("studio", &[]);

    // Second client home (`mac_b`) configured against the exact same server & source `studio`.
    let mac_b = m.dir.path().join("mac_b");
    let own_b_dir = m.dir.path().join("own_b");
    std::fs::create_dir_all(&mac_b).unwrap();
    std::fs::create_dir_all(&own_b_dir).unwrap();
    ok(
        &mac_b,
        &[
            "project",
            "add",
            "own",
            "--backend",
            "markdown",
            "--path",
            own_b_dir.to_str().unwrap(),
            "--prefix",
            "OWN",
        ],
    );
    let own_b_cfg = own_b_dir.join("project.toml");
    let own_b_toml = std::fs::read_to_string(&own_b_cfg).unwrap();
    std::fs::write(
        &own_b_cfg,
        format!("{own_b_toml}\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n"),
    )
    .unwrap();
    let add_src_b = finish(
        cadet(&mac_b)
            .args([
                "source",
                "add",
                "studio",
                "--url",
                &m.url(),
                "--token-stdin",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(add_src_b.ok, "{}", add_src_b.err);

    // Helper: copy synced OWN-2 and OWN-3 files from mac_a's `own` into mac_b's `own`
    // (studio_only() already created OWN-1 in mac_a's `own`).
    let own_a_dir = m.path("own");
    let copy_md_to_b = |name: &str, extra_body: Option<&str>| {
        let mut raw = std::fs::read_to_string(own_a_dir.join(name)).unwrap();
        if let Some(extra) = extra_body {
            raw.push_str(extra);
        }
        std::fs::write(own_b_dir.join(name), raw).unwrap();
    };

    // Case 1 (Item 1, diverged text): mac_a has OWN-2, mac_b has OWN-2 with extra text.
    // B stops at Reserved (drop_before_put), A moves OWN-2, B resumes -> REFUSED naming A's key & --cancel --leave-copy!
    ok(&m.mac(), &["--project", "own", "add", "Diverged task"]);
    copy_md_to_b("diverged-task.md", Some("\nExtra B-only text.\n"));
    ok(&mac_b, &["--project", "own", "ls"]);
    let show_own2: Value = serde_json::from_str(&ok(
        &mac_b,
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap();
    let uid1_parsed =
        cadet_core::TaskUid::parse(show_own2["task"]["uid"].as_str().unwrap()).unwrap();

    faults
        .drop_before_put
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let b_stop1 = run(
        &mac_b,
        &[
            "--project",
            "own",
            "transfer",
            "OWN-2",
            "--to",
            "studio/work",
        ],
    );
    assert!(!b_stop1.ok);
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);

    let intent1_before_a = cadet_app::load_open_transfer(&mac_b.join("transfers"), &uid1_parsed)
        .unwrap()
        .expect("client B must have an open transfer note for OWN-2");
    assert_eq!(intent1_before_a.stage, cadet_app::TransferStage::Reserved);
    assert!(intent1_before_a.reserved_key.is_some());

    let a_moved1: Value = serde_json::from_str(&ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-2",
            "--to",
            "studio/work",
            "--json",
        ],
    ))
    .unwrap();
    let a_key1 = a_moved1["moved"][0]["to_key"].as_str().unwrap().to_string();
    assert_ne!(
        intent1_before_a.reserved_key.as_deref(),
        Some(a_key1.as_str())
    );

    // B resumes at Reserved -> refused!
    let b_res1 = run(
        &mac_b,
        &[
            "--project",
            "own",
            "transfer",
            "OWN-2",
            "--to",
            "studio/work",
        ],
    );
    assert!(!b_res1.ok);
    assert!(
        b_res1.err.contains(&format!("studio/work/{a_key1}"))
            && b_res1.err.contains("different content")
            && b_res1.err.contains("--cancel --leave-copy"),
        "{}",
        b_res1.err
    );
    let b_show1 = ok(&mac_b, &["--project", "own", "show", "OWN-2"]);
    assert!(b_show1.contains("Extra B-only text."), "{b_show1}");

    // Same at Written (without reserved_key): B still refuses without deleting its source!
    let mut intent1 = cadet_app::load_open_transfer(&mac_b.join("transfers"), &uid1_parsed)
        .unwrap()
        .unwrap();
    intent1.reserved_key = None;
    intent1.stage = cadet_app::TransferStage::Written;
    cadet_app::save_open_transfer(&mac_b.join("transfers"), &intent1).unwrap();
    let b_res1_w = run(
        &mac_b,
        &[
            "--project",
            "own",
            "transfer",
            "OWN-2",
            "--to",
            "studio/work",
        ],
    );
    assert!(!b_res1_w.ok);
    assert!(
        b_res1_w.err.contains(&format!("studio/work/{a_key1}"))
            && b_res1_w.err.contains("different content")
            && b_res1_w.err.contains("--cancel --leave-copy"),
        "{}",
        b_res1_w.err
    );
    ok(
        &mac_b,
        &[
            "--project",
            "own",
            "transfer",
            "--cancel",
            "--leave-copy",
            "OWN-2",
        ],
    );

    // Case 2 (Item 2, identical content): B's --cancel must NOT delete A's copy at Reserved OR Written!
    ok(&m.mac(), &["--project", "own", "add", "Identical task"]);
    copy_md_to_b("identical-task.md", None);
    ok(&mac_b, &["--project", "own", "ls"]);
    let show_own3: Value = serde_json::from_str(&ok(
        &mac_b,
        &["--project", "own", "show", "OWN-3", "--json"],
    ))
    .unwrap();
    let uid2_parsed =
        cadet_core::TaskUid::parse(show_own3["task"]["uid"].as_str().unwrap()).unwrap();

    // B stops at Reserved (next-key succeeds, PUT is cut before storage).
    faults
        .drop_before_put
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let b_stop2 = run(
        &mac_b,
        &[
            "--project",
            "own",
            "transfer",
            "OWN-3",
            "--to",
            "studio/work",
        ],
    );
    assert!(!b_stop2.ok);
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);

    let intent2_before_a = cadet_app::load_open_transfer(&mac_b.join("transfers"), &uid2_parsed)
        .unwrap()
        .expect("client B must have an open transfer note for OWN-3");
    assert_eq!(intent2_before_a.stage, cadet_app::TransferStage::Reserved);
    assert!(intent2_before_a.reserved_key.is_some());

    // A moves its identical OWN-3.
    let a_moved2: Value = serde_json::from_str(&ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-3",
            "--to",
            "studio/work",
            "--json",
        ],
    ))
    .unwrap();
    let a_key2 = a_moved2["moved"][0]["to_key"].as_str().unwrap().to_string();
    assert_ne!(
        intent2_before_a.reserved_key.as_deref(),
        Some(a_key2.as_str())
    );

    // At Reserved: B's --cancel sends conditional DELETE with expected_key -> server rejects (A's key differs)!
    faults.clear_requests();
    let cancel_res = run(
        &mac_b,
        &["--project", "own", "transfer", "--cancel", "OWN-3"],
    );
    assert!(!cancel_res.ok);
    assert!(
        cancel_res.err.contains("another move")
            && cancel_res.err.contains("transfer OWN-3 --to studio/work")
            && cancel_res.err.contains("--cancel --leave-copy"),
        "{}",
        cancel_res.err
    );
    // A's copy is still alive on server!
    ok(&m.studio(), &["--project", "work", "show", &a_key2]);

    // At Written: mark B's intent as Written holding A's key (while reserved_key stays B's key).
    let mut intent2 = cadet_app::load_open_transfer(&mac_b.join("transfers"), &uid2_parsed)
        .unwrap()
        .unwrap();
    assert_ne!(intent2.reserved_key.as_deref(), Some(a_key2.as_str()));
    intent2.stage = cadet_app::TransferStage::Written;
    intent2.target_key = Some(a_key2.clone());
    if let Some(ref mut tt) = intent2.target_task {
        tt.key = a_key2.clone();
    }
    cadet_app::save_open_transfer(&mac_b.join("transfers"), &intent2).unwrap();

    ok(
        &mac_b,
        &["source", "rename", "studio/work", "--prefix", "SHIP"],
    );
    let shown = |raw: &str| format!("SHIP-{}", cadet_core::TaskKey::parse(raw).unwrap().number);
    let actual = shown(&a_key2);
    let reserved = shown(intent2.reserved_key.as_deref().unwrap());
    let cancel_wr = run(
        &mac_b,
        &["--project", "own", "transfer", "--cancel", "OWN-3"],
    );
    assert!(!cancel_wr.ok);
    assert!(
        cancel_wr.err.contains("another move")
            && cancel_wr
                .err
                .contains(&format!("target copy `studio/work/{actual}`"))
            && cancel_wr
                .err
                .contains(&format!("this transfer reserved {reserved}"))
            && cancel_wr.err.contains("transfer OWN-3 --to studio/work")
            && cancel_wr.err.contains("--cancel --leave-copy"),
        "{}",
        cancel_wr.err
    );
    ok(&m.studio(), &["--project", "work", "show", &a_key2]);

    // Finishing B's identical transfer succeeds cleanly and points OWN-3 -> studio/work/<a_key2>!
    let b_fin = ok(
        &mac_b,
        &[
            "--project",
            "own",
            "transfer",
            "OWN-3",
            "--to",
            "studio/work",
        ],
    );
    assert!(
        b_fin.contains(&format!("OWN-3 -> studio/work/{actual}")),
        "{b_fin}"
    );

    // Case 3: --cancel at Started succeeds without contacting the server and leaves A's copy alone.
    ok(
        &m.mac(),
        &["--project", "own", "add", "Started cancel task"],
    );
    copy_md_to_b("started-cancel-task.md", None);
    ok(&mac_b, &["--project", "own", "ls"]);
    let show_own4: Value = serde_json::from_str(&ok(
        &mac_b,
        &["--project", "own", "show", "OWN-4", "--json"],
    ))
    .unwrap();
    let uid3_parsed =
        cadet_core::TaskUid::parse(show_own4["task"]["uid"].as_str().unwrap()).unwrap();

    faults
        .drop_after_next_key
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let b_stop3 = run(
        &mac_b,
        &[
            "--project",
            "own",
            "transfer",
            "OWN-4",
            "--to",
            "studio/work",
        ],
    );
    assert!(!b_stop3.ok);
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);

    let intent3_before_a = cadet_app::load_open_transfer(&mac_b.join("transfers"), &uid3_parsed)
        .unwrap()
        .expect("client B must have an open transfer note for OWN-4");
    assert_eq!(intent3_before_a.stage, cadet_app::TransferStage::Started);
    assert!(intent3_before_a.reserved_key.is_none());

    let a_moved3: Value = serde_json::from_str(&ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-4",
            "--to",
            "studio/work",
            "--json",
        ],
    ))
    .unwrap();
    let a_key3 = a_moved3["moved"][0]["to_key"].as_str().unwrap().to_string();

    faults.clear_requests();
    ok(
        &mac_b,
        &["--project", "own", "transfer", "--cancel", "OWN-4"],
    );
    assert!(
        faults.take_requests().is_empty(),
        "--cancel at Started must not contact the server"
    );
    assert!(
        cadet_app::load_open_transfer(&mac_b.join("transfers"), &uid3_parsed)
            .unwrap()
            .is_none()
    );
    ok(&m.studio(), &["--project", "work", "show", &a_key3]);
}

#[test]
fn transfer_unreadable_server_project_refused_in_dry_run_with_neutral_unserved_message() {
    let mut m = Machines::studio_only();
    m.add_project(&m.studio(), "other", "markdown");
    m.add_project(&m.studio(), "secret", "markdown");
    let faults = FaultState::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    m.server = Some(start_fault_server(
        m.studio(),
        Some(vec!["work".into(), "other".into()]),
        Arc::clone(&faults),
        listener,
    ));
    m.add_source("studio", &[]);
    ok(
        &m.mac(),
        &["--project", "own", "add", "Wait for clean server"],
    );

    let transfers_dir = m.mac().join("transfers");
    let transfers_empty =
        || !transfers_dir.exists() || std::fs::read_dir(&transfers_dir).unwrap().next().is_none();

    // 1) Served unreadable project `other`: refused in --dry-run AND real move naming `other`; transfers dir empty!
    let other_toml_path = m.path("other").join("project.toml");
    let saved_other = std::fs::read_to_string(&other_toml_path).unwrap();
    std::fs::write(&other_toml_path, "broken = [[[").unwrap();

    faults.clear_requests();
    let dry_served = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-1",
            "--to",
            "studio/work",
            "--dry-run",
        ],
    );
    assert!(!dry_served.ok);
    assert!(dry_served.err.contains("`other`"), "{}", dry_served.err);
    let real_served = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-1",
            "--to",
            "studio/work",
        ],
    );
    assert!(!real_served.ok);
    assert!(real_served.err.contains("`other`"), "{}", real_served.err);
    assert!(transfers_empty(), "transfers dir must stay empty");
    let reqs = faults.take_requests();
    assert!(
        !reqs
            .iter()
            .any(|(method, _)| method == "POST" || method == "PUT"),
        "must refuse before reserving or writing: {reqs:?}"
    );
    std::fs::write(&other_toml_path, saved_other).unwrap();

    // 2) Unserved unreadable project `secret`: refused in --dry-run AND real move with NEUTRAL message
    //    (zero mention of `secret` or another project); transfers dir empty!
    let secret_toml_path = m.path("secret").join("project.toml");
    let saved_secret = std::fs::read_to_string(&secret_toml_path).unwrap();
    std::fs::write(&secret_toml_path, "broken = [[[").unwrap();

    faults.clear_requests();
    let dry_hidden = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-1",
            "--to",
            "studio/work",
            "--dry-run",
        ],
    );
    assert!(!dry_hidden.ok);
    assert!(
        dry_hidden
            .err
            .contains("the server cannot check for duplicate tasks right now — see the server log"),
        "{}",
        dry_hidden.err
    );
    assert!(
        !dry_hidden.err.contains("secret") && !dry_hidden.err.contains("another project"),
        "{}",
        dry_hidden.err
    );
    let real_hidden = run(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-1",
            "--to",
            "studio/work",
        ],
    );
    assert!(!real_hidden.ok);
    assert!(
        real_hidden
            .err
            .contains("the server cannot check for duplicate tasks right now — see the server log"),
        "{}",
        real_hidden.err
    );
    assert!(
        !real_hidden.err.contains("secret") && !real_hidden.err.contains("another project"),
        "{}",
        real_hidden.err
    );
    assert!(transfers_empty(), "transfers dir must stay empty");
    let reqs = faults.take_requests();
    assert!(
        !reqs
            .iter()
            .any(|(method, _)| method == "POST" || method == "PUT"),
        "must refuse before reserving or writing: {reqs:?}"
    );
    std::fs::write(&secret_toml_path, saved_secret).unwrap();

    // Once fixed, transfer succeeds cleanly!
    let ok_out = ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "transfer",
            "OWN-1",
            "--to",
            "studio/work",
        ],
    );
    assert!(ok_out.contains("OWN-1 -> studio/work/"), "{ok_out}");
}

#[test]
fn key_alone_finds_cached_source_project_when_reachable_and_falls_back_when_unreachable() {
    let mut m = Machines::new();
    ok(
        &m.studio(),
        &["--project", "work", "add", "Studio work task"],
    );
    ok(
        &m.studio(),
        &["--project", "base", "add", "Studio base task"],
    );

    ok(&m.mac(), &["ls", "--all-projects"]);

    let shown_work = ok(&m.mac(), &["show", "WOR-1"]);
    assert!(
        shown_work.contains("WOR-1  Studio work task"),
        "{shown_work}"
    );
    let shown_base = ok(&m.mac(), &["show", "BAS-1"]);
    assert!(
        shown_base.contains("BAS-1  Studio base task"),
        "{shown_base}"
    );

    let set_out = ok(&m.mac(), &["set", "WOR-1", "title=Studio work renamed"]);
    assert_eq!(set_out, "studio/work/WOR-1  Studio work renamed\n");
    let mv_out = ok(&m.mac(), &["mv", "WOR-1", "doing"]);
    assert_eq!(mv_out, "studio/work/WOR-1 -> doing\n");
    let done_out = ok(&m.mac(), &["done", "BAS-1"]);
    assert_eq!(done_out, "studio/base/BAS-1 done\n");

    let qual = ok(&m.mac(), &["show", "studio/work/WOR-1"]);
    assert!(qual.contains("WOR-1  Studio work renamed"), "{qual}");
    refused(
        &m.mac(),
        &["--project", "own", "show", "WOR-1"],
        "belongs to project `studio/work`, not `own`",
    );
    refused(
        &m.mac(),
        &["--project", "own", "show", "studio/work/WOR-1"],
        "conflicts with `--project own`",
    );

    m.stop();

    assert_eq!(ok(&m.mac(), &["done", "OWN-1"]), "OWN-1 done\n");

    let offline_show = run(&m.mac(), &["show", "WOR-1"]);
    assert!(offline_show.ok, "{}", offline_show.err);
    assert!(
        offline_show.out.contains("WOR-1  Studio work renamed"),
        "{}",
        offline_show.out
    );
    assert!(
        offline_show.err.contains("source `studio` is unreachable"),
        "{}",
        offline_show.err
    );

    refused(
        &m.mac(),
        &["done", "WOR-1"],
        "source `studio` is unreachable",
    );
}

fn add_markdown_with_prefix(m: &Machines, home: &Path, id: &str, prefix: &str) -> PathBuf {
    let path = m.path(id);
    ok(
        home,
        &[
            "project",
            "add",
            id,
            "--backend",
            "markdown",
            "--path",
            path.to_str().unwrap(),
            "--prefix",
            prefix,
        ],
    );
    path
}

fn machines_with_shared_prefix() -> Machines {
    let mut m = Machines::studio_only();
    for (home, id) in [(m.studio(), "cadet"), (m.mac(), "local")] {
        let project = add_markdown_with_prefix(&m, &home, id, "CADET");
        let config = project.join("project.toml");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"str\"\n");
        std::fs::write(config, text).unwrap();
        ok(&home, &["project", "use", id]);
        for n in 1..=4 {
            ok(&home, &["add", &format!("{id} {n}")]);
        }
    }
    m.start();
    m.add_source("studio", &[]);
    m
}

#[test]
fn source_rename_routes_reads_and_writes_on_both_sides_of_a_shared_prefix() {
    let m = machines_with_shared_prefix();
    let home = m.mac();
    let config = m.path("cadet").join("project.toml");
    let before = std::fs::read(&config).unwrap();
    for args in [
        &["ls", "--all-projects"][..],
        &["ls", "--all-projects", "--json"],
        &["project", "ls"],
    ] {
        let listing = run(&home, args);
        assert!(
            listing.ok && listing.err.is_empty(),
            "{args:?}: {}",
            listing.err
        );
    }
    let sources = run(&home, &["source", "ls"]);
    assert!(
        sources.ok && sources.err.contains("shared prefix `CADET`"),
        "{}",
        sources.err
    );
    ok(
        &home,
        &[
            "source",
            "rename",
            "studio/cadet",
            "--prefix",
            "SCADET",
            "--name",
            "Server work",
        ],
    );
    assert_eq!(
        ok(&home, &["show", "CADET-4"]),
        "CADET-4  local 4\nstate: todo\n"
    );
    let shown = ok(&home, &["show", "SCADET-4"]);
    assert!(
        shown.contains("SCADET-4  cadet 4") && shown.contains("server key: CADET-4"),
        "{shown}"
    );
    for key in ["studio/cadet/CADET-4", "studio/cadet/SCADET-4"] {
        assert_eq!(ok(&home, &["show", key]), shown);
    }
    assert_eq!(
        ok(&home, &["--project", "studio/cadet", "show", "CADET-4"]),
        shown
    );
    let list = ok(&home, &["ls", "--all-projects"]);
    assert!(
        list.contains("studio/cadet (Server work):") && list.contains("SCADET-4"),
        "{list}"
    );
    let json: Value = serde_json::from_str(&ok(&home, &["show", "SCADET-4", "--json"])).unwrap();
    assert_eq!(json["task"]["key"], "SCADET-4");
    assert_eq!(json["task"]["server_key"], "CADET-4");
    assert_eq!(json["task"]["project_name"], "Server work");
    let uid = json["task"]["uid"].as_str().unwrap();
    let body = m.path("body.txt");
    std::fs::write(&body, "Keep CADET-4 here.").unwrap();
    for (key, output) in [
        ("SCADET-4", "studio/cadet/SCADET-4"),
        ("CADET-4", "CADET-4"),
    ] {
        let title = format!("changed {key} with CADET-4");
        assert_eq!(
            ok(&home, &["set", key, &format!("title={title}")]),
            format!("{output}  {title}\n")
        );
        ok(&home, &["edit", key, "--body-file", body.to_str().unwrap()]);
        let task: Value = serde_json::from_str(&ok(&home, &["show", key, "--json"])).unwrap();
        assert_eq!(
            task["task"]["body"].as_str().unwrap().trim(),
            "Keep CADET-4 here."
        );
        assert_eq!(task["task"]["title"], title);
        let id = task["task"]["uid"].as_str().unwrap();
        for (command, from, to) in [("claim", "todo", "doing"), ("release", "doing", "todo")] {
            let output: Value = serde_json::from_str(&ok(
                &home,
                &[
                    command, key, "--uid", id, "--owner", "alex", "--from", from, "--to", to,
                    "--json",
                ],
            ))
            .unwrap();
            assert_eq!(output["task"]["key"], key);
            assert_eq!(output["task"]["state"], to);
            if key == "SCADET-4" {
                assert_eq!(output["task"]["server_key"], "CADET-4");
            }
        }
        assert_eq!(
            ok(&home, &["mv", key, "doing"]),
            format!("{output} -> doing\n")
        );
        assert_eq!(ok(&home, &["done", key]), format!("{output} done\n"));
    }
    let server: Value =
        serde_json::from_str(&ok(&m.studio(), &["show", "CADET-4", "--json"])).unwrap();
    assert_eq!(server["task"]["uid"], uid);
    assert_eq!(server["task"]["key"], "CADET-4");
    assert_eq!(server["task"]["title"], "changed SCADET-4 with CADET-4");
    assert_eq!(server["task"]["state"], "done");
    assert_eq!(std::fs::read(config).unwrap(), before);
    assert_eq!(
        ok(&home, &["rm", "SCADET-4"]),
        "studio/cadet/SCADET-4 removed\n"
    );
    assert!(ok(&home, &["show", "CADET-4"]).contains("changed CADET-4"));
    assert_eq!(ok(&home, &["rm", "CADET-4"]), "CADET-4 removed\n");
    refused(
        &m.studio(),
        &["show", "CADET-4"],
        "no task with key CADET-4",
    );
    refused(&home, &["show", "SCADET-4"], "no task with key SCADET-4");
}

#[test]
fn source_rename_survives_the_server_adopting_the_same_prefix() {
    let mut m = machines_with_shared_prefix();
    let home = m.mac();
    ok(
        &home,
        &["source", "rename", "studio/cadet", "--prefix", "SCADET"],
    );
    let original = ok(&home, &["show", "SCADET-4"]);
    let config = m.path("cadet").join("project.toml");
    let toml = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        toml.replace("prefix = \"CADET\"", "prefix = \"SCADET\""),
    )
    .unwrap();
    assert_eq!(ok(&home, &["show", "SCADET-4"]), original);
    assert_eq!(
        ok(&home, &["--project", "studio/cadet", "show", "4"]),
        original
    );
    assert_eq!(ok(&home, &["show", "studio/cadet/CADET-4"]), original);
    assert_eq!(
        ok(&home, &["show", "CADET-4"]),
        "CADET-4  local 4\nstate: todo\n"
    );
    assert_eq!(
        ok(&home, &["--project", "studio/cadet", "add", "new"]),
        "SCADET-5  new\n"
    );
    ok(&home, &["depends", "add", "SCADET-5", "4"]);
    assert!(ok(&home, &["show", "SCADET-5"]).contains("waiting for SCADET-4 cadet 4"));
    refused(
        &home,
        &["set", "SCADET-4", "title=changed"],
        "old prefix on the server",
    );
    assert!(ok(&home, &["set", "SCADET-5", "title=changed"]).contains("SCADET-5  changed"));
    ok(&home, &["ls", "--all-projects"]);
    m.stop();
    assert!(ok(&home, &["show", "SCADET-4"]).contains("server key: CADET-4"));
}

#[test]
fn source_rename_uses_the_prerequisites_project_and_keeps_offline_keys_available() {
    let mut m = machines_with_shared_prefix();
    let home = m.mac();
    ok(
        &m.studio(),
        &["--project", "base", "add", "In the other project"],
    );
    ok(
        &home,
        &["source", "rename", "studio/cadet", "--prefix", "SCADET"],
    );
    refused(
        &home,
        &["--project", "studio/cadet", "show", "OWN-1"],
        "OWN-1 belongs to project `own`",
    );
    ok(
        &home,
        &["source", "rename", "studio/base", "--prefix", "ARCH"],
    );
    ok(&home, &["depends", "add", "SCADET-4", "SCADET-1"]);
    ok(&home, &["depends", "add", "SCADET-4", "studio/base/ARCH-1"]);
    ok(&home, &["depends", "add", "CADET-4", "CADET-1"]);
    let shown: Value = serde_json::from_str(&ok(&home, &["show", "SCADET-4", "--json"])).unwrap();
    let waits = shown["task"]["waits"].as_array().unwrap();
    assert_eq!(waits.len(), 2);
    assert_eq!(waits[0]["key"], "SCADET-1");
    assert_eq!(waits[0]["server_key"], "CADET-1");
    assert_eq!(waits[1]["project"], "studio/base");
    assert_eq!(waits[1]["key"], "ARCH-1");
    assert_eq!(waits[1]["server_key"], "BAS-1");
    let text = ok(&home, &["show", "SCADET-4"]);
    assert!(
        text.contains("waiting for studio/base/ARCH-1") && text.contains("waiting for SCADET-1"),
        "{text}"
    );
    refused(
        &home,
        &["rm", "SCADET-1"],
        "cannot delete SCADET-1: SCADET-4 depends on it",
    );
    ok(&home, &["depends", "remove", "SCADET-4", "ARCH-1"]);
    let done: Value = serde_json::from_str(&ok(&home, &["done", "SCADET-1", "--json"])).unwrap();
    assert_eq!(done["unblocked"][0]["key"], "SCADET-4");
    assert_eq!(done["unblocked"][0]["server_key"], "CADET-4");
    let local = ok(&home, &["show", "CADET-4"]);
    assert!(local.contains("waiting for CADET-1 local 1"), "{local}");
    ok(&home, &["project", "use", "studio/cadet"]);
    assert_eq!(ok(&home, &["show", "CADET-4"]), local);
    assert!(ok(&home, &["show", "4"]).contains("SCADET-4  cadet 4"));
    ok(&home, &["ls", "--all-projects"]);
    m.stop();
    assert!(ok(&home, &["show", "SCADET-4"]).contains("depends on SCADET-1"));
    assert!(ok(&home, &["ls"]).contains("SCADET-4"));
    assert_eq!(ok(&home, &["show", "CADET-4"]), local);
    refused(
        &home,
        &["done", "SCADET-4"],
        "source `studio` is unreachable",
    );
}

fn renamed_hierarchy() -> Machines {
    let m = machines_with_shared_prefix();
    let home = m.mac();
    for (project, prefix) in [("studio/cadet", "SCADET"), ("studio/base", "ARCH")] {
        ok(&home, &["source", "rename", project, "--prefix", prefix]);
    }
    assert_eq!(
        ok(
            &home,
            &[
                "--project",
                "studio/cadet",
                "add",
                "Child",
                "--parent",
                "SCADET-1"
            ]
        ),
        "SCADET-5  Child\n"
    );
    ok(
        &home,
        &[
            "--project",
            "studio/base",
            "add",
            "Peer",
            "--parent",
            "studio/cadet/CADET-1",
        ],
    );
    m
}

#[test]
fn source_rename_projects_hierarchy_keys_in_each_owning_project() {
    let mut m = renamed_hierarchy();
    let home = m.mac();
    assert_eq!(
        ok(&home, &["parent", "remove", "studio/cadet/CADET-5"]),
        "studio/cadet/SCADET-5  Child\n"
    );
    ok(&home, &["parent", "set", "SCADET-5", "1"]);
    ok(
        &home,
        &[
            "--project",
            "studio/cadet",
            "parent",
            "set",
            "CADET-5",
            "CADET-1",
        ],
    );
    ok(&home, &["parent", "set", "ARCH-1", "SCADET-1"]);
    let json = |args: &[&str]| serde_json::from_str::<Value>(&ok(&home, args)).unwrap();
    let shown = json(&["show", "SCADET-1", "--json"]);
    let children = &shown["task"]["children"];
    assert_eq!(children[0]["key"], "SCADET-5");
    assert_eq!(children[0]["server_key"], "CADET-5");
    assert_eq!(children[1]["key"], "ARCH-1");
    assert_eq!(children[1]["server_key"], "BAS-1");
    let child = json(&["show", "ARCH-1", "--json"]);
    assert_eq!(child["task"]["parent"]["key"], "SCADET-1");
    assert_eq!(child["task"]["parent"]["server_key"], "CADET-1");
    let text = ok(&home, &["show", "SCADET-1"]);
    assert!(
        text.contains("studio/base/ARCH-1") && text.contains("SCADET-5"),
        "{text}"
    );
    assert!(ok(&home, &["show", "ARCH-1"]).contains("studio/cadet/SCADET-1"));
    let list = json(&["ls", "--all-projects", "--json"]);
    let parent = list["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "SCADET-1")
        .unwrap();
    assert_eq!(parent["sub_tasks"]["total"], 2);
    assert_eq!(parent["server_key"], "CADET-1");
    assert!(ok(&home, &["--project", "studio/cadet", "ls"]).contains("[0/2]"));
    for args in [
        &["tree", "SCADET-1", "--json"][..],
        &["tree", "--all-projects", "--json"],
    ] {
        let data = json(args);
        let root = data["roots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["key"] == "SCADET-1")
            .unwrap();
        assert_eq!(root["server_key"], "CADET-1");
        let peer = root["children"]
            .as_array()
            .unwrap()
            .iter()
            .find(|child| child["project"] == "studio/base")
            .unwrap();
        assert_eq!(peer["key"], "ARCH-1");
        assert_eq!(peer["server_key"], "BAS-1");
    }
    let tree = json(&["tree", "ARCH-1", "--json"]);
    assert_eq!(tree["roots"][0]["parent"]["key"], "SCADET-1");
    assert_eq!(tree["roots"][0]["parent"]["server_key"], "CADET-1");
    assert_eq!(
        ok(&home, &["tree", "SCADET-1"]),
        ok(&home, &["tree", "studio/cadet/CADET-1"])
    );
    ok(&home, &["done", "SCADET-5"]);
    let report = json(&["done", "ARCH-1", "--json"]);
    assert_eq!(report["parents_completed"][0]["key"], "SCADET-1");
    assert_eq!(report["parents_completed"][0]["server_key"], "CADET-1");
    ok(&home, &["mv", "ARCH-1", "todo"]);
    assert!(
        ok(&home, &["done", "ARCH-1"]).contains("all sub-tasks of studio/cadet/SCADET-1 are done")
    );
    let server =
        serde_json::from_str::<Value>(&ok(&m.studio(), &["show", "CADET-1", "--json"])).unwrap();
    assert_eq!(server["task"]["children"][0]["key"], "CADET-5");
    assert_eq!(server["task"]["children"][1]["key"], "BAS-1");
    assert_eq!(
        ok(&home, &["show", "CADET-1"]),
        "CADET-1  local 1\nstate: todo\n"
    );
    let before = ok(&home, &["tree", "SCADET-1", "--all"]);
    m.stop();
    assert_eq!(ok(&home, &["tree", "SCADET-1", "--all"]), before);
    assert_eq!(
        json(&["show", "ARCH-1", "--json"])["task"]["parent"]["key"],
        "SCADET-1"
    );
}

#[test]
fn source_rename_uses_client_keys_in_parent_advice_and_labels_server_refusals() {
    let m = renamed_hierarchy();
    let home = m.mac();
    refused(
        &home,
        &["parent", "set", "SCADET-1", "ARCH-1"],
        "setting parent of SCADET-1 to studio/base/ARCH-1 would create a parent cycle",
    );
    refused(
        &home,
        &["rm", "SCADET-1"],
        "cannot delete SCADET-1: it has sub-task(s): SCADET-5",
    );
    let close = run(&home, &["done", "SCADET-1", "--json"]);
    assert!(
        !close.ok
            && close
                .err
                .contains("SCADET-5 (todo), studio/base/ARCH-1 (todo)"),
        "{}",
        close.err
    );
    ok(
        &home,
        &["source", "rename", "studio/base", "--prefix", "SCADET"],
    );
    refused(&home, &["done", "SCADET-1"], "matches multiple projects");
    let close = run(&home, &["done", "studio/cadet/SCADET-1"]);
    let force = "cadet done studio/cadet/SCADET-1 --force";
    let suggested = close
        .err
        .split('`')
        .find(|s| *s == force)
        .expect(&close.err);
    let args: Vec<_> = suggested.split_whitespace().skip(1).collect();
    ok(&home, &args);
    ok(
        &home,
        &["source", "rename", "studio/base", "--prefix", "ARCH"],
    );
    let note = run(&home, &["parent", "set", "ARCH-1", "SCADET-1"]);
    assert!(
        note.ok
            && note
                .err
                .contains("parent studio/cadet/SCADET-1 is already done"),
        "{}",
        note.err
    );
    ok(&home, &["mv", "SCADET-1", "todo"]);
    ok(&home, &["parent", "set", "SCADET-5", "ARCH-1"]);
    m.add_source("studio", &["--force", "--exclude", "base"]);
    refused(
        &home,
        &["parent", "set", "SCADET-1", "SCADET-5"],
        "the server says: \"setting parent of CADET-1 to CADET-5 would create a parent cycle\"",
    );
    refused(
        &home,
        &["done", "SCADET-1"],
        "the server says: \"cannot close CADET-1:",
    );
    refused(
        &home,
        &["rm", "SCADET-1"],
        "the server says: \"cannot delete CADET-1: it has sub-task(s): base/BAS-1",
    );
    assert_eq!(
        ok(&home, &["show", "CADET-1"]),
        "CADET-1  local 1\nstate: todo\n"
    );
}

#[test]
fn source_rename_resolves_a_foreign_key_with_the_same_requests() {
    let mut m = Machines::studio_only();
    let faults = FaultState::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    m.server = Some(start_fault_server(
        m.studio(),
        None,
        Arc::clone(&faults),
        listener,
    ));
    m.add_source("studio", &[]);
    let home = m.mac();
    ok(&m.studio(), &["add", "first"]);
    ok(&m.studio(), &["--project", "base", "add", "other"]);
    let config = m.path("base").with_extension("toml");
    let before = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        before.replace("prefix = \"BAS\"", "prefix = \"BANK\""),
    )
    .unwrap();
    assert_eq!(
        ok(&m.studio(), &["--project", "base", "add", "new key"]),
        "BANK-2  new key\n"
    );
    ok(&home, &["ls", "--all-projects"]);
    faults.clear_requests();
    let add = |key, prerequisite| {
        ok(
            &home,
            &[
                "--project",
                "studio/work",
                "depends",
                "add",
                key,
                prerequisite,
            ],
        )
    };
    add("WOR-1", "studio/base/BAS-1");
    let original = faults.take_requests();
    ok(&home, &["depends", "remove", "WOR-1", "studio/base/BAS-1"]);
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "SHIP"],
    );
    ok(
        &home,
        &["source", "rename", "studio/base", "--prefix", "LAND"],
    );
    faults.clear_requests();
    add("SHIP-1", "studio/base/LAND-1");
    let renamed = faults.take_requests();
    assert_eq!(renamed, original);
    let output: Value = serde_json::from_str(&ok(&home, &["show", "SHIP-1", "--json"])).unwrap();
    let prerequisite = &output["task"]["waits"][0];
    assert_eq!(prerequisite["project"], "studio/base");
    assert_eq!(prerequisite["key"], "LAND-1");
    assert_eq!(prerequisite["server_key"], "BAS-1");
}

#[test]
fn source_rename_reports_an_unreadable_prefix_without_blocking_local_registration() {
    let m = Machines::new();
    let home = m.mac();
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "SHIP"],
    );
    m.add_source("nearby", &["--only", "work"]);
    SqliteIndex::open(&home.join("index.db"))
        .unwrap()
        .cache_project_config("studio/base", "broken TOML")
        .unwrap();
    let registration = run(
        &home,
        &[
            "project",
            "add",
            "new",
            "--path",
            m.path("new").to_str().unwrap(),
            "--prefix",
            "NEW",
        ],
    );
    assert!(registration.ok, "{}", registration.err);
    assert!(
        registration.err.contains(
            "could not check prefix of studio/base, nearby/work — run `cadet doctor` to inspect"
        ),
        "{}",
        registration.err
    );
    assert!(ok(&home, &["--project", "new", "add", "local"]).contains("NEW-1  local"));
    ok(&m.studio(), &["add", "remote"]);
    ok(
        &home,
        &["source", "rename", "nearby/work", "--prefix", "NEW"],
    );
    ok(&home, &["project", "use", "new"]);
    refused(&home, &["done", "NEW-1"], "nearby/work/NEW-1, new/NEW-1");
    rusqlite::Connection::open(home.join("index.db"))
        .unwrap()
        .execute(
            "UPDATE source_listings SET synced_ms = 'bad' WHERE source = 'nearby'",
            [],
        )
        .unwrap();
    refused(&home, &["done", "NEW-1"], "synced_ms");
    assert!(ok(&home, &["--project", "new", "show", "NEW-1"]).contains("state: todo"));
    assert!(ok(&m.studio(), &["show", "WOR-1"]).contains("state: todo"));
    let updated = run(
        &home,
        &[
            "project",
            "add",
            "new",
            "--force",
            "--path",
            m.path("new").to_str().unwrap(),
        ],
    );
    assert!(updated.ok, "{}", updated.err);
    assert!(
        updated
            .err
            .contains("could not check prefix of source `nearby`")
            && updated.err.contains("studio/base — run `cadet doctor`"),
        "{}",
        updated.err
    );
    let diagnosis = ok(&home, &["doctor"]);
    assert!(
        diagnosis.contains("project `studio/base` cached config") && diagnosis.contains("index.db"),
        "{diagnosis}"
    );
    refused(
        &home,
        &[
            "project",
            "add",
            "other",
            "--path",
            m.path("other").to_str().unwrap(),
            "--prefix",
            "SHIP",
        ],
        "already used by project `studio/work`",
    );
}

#[test]
fn source_rename_is_independent_of_filters_and_reports_prefix_clashes() {
    let m = Machines::new();
    let home = m.mac();
    ok(&m.studio(), &["add", "first"]);
    ok(
        &home,
        &["source", "rename", "studio/work", "--name", "Road map"],
    );
    assert!(ok(&home, &["show", "studio/work/WOR-1"]).contains("Road map"));
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "MAP"],
    );
    let shown = ok(&home, &["show", "MAP-1"]);
    assert!(
        shown.contains("Road map") && shown.contains("server key: WOR-1"),
        "{shown}"
    );
    refused(
        &home,
        &["source", "rename", "studio/work", "--prefix", "  "],
        "must not be empty",
    );
    refused(
        &home,
        &["source", "rename", "studio/work", "--name", "  "],
        "--name must not be empty",
    );
    assert_eq!(ok(&home, &["show", "MAP-1"]), shown);
    refused(
        &home,
        &[
            "project",
            "add",
            "new",
            "--path",
            m.path("new").to_str().unwrap(),
            "--prefix",
            "map",
        ],
        "already used by project `studio/work`",
    );
    let clash = run(
        &home,
        &["source", "rename", "studio/base", "--prefix", "MAP"],
    );
    assert!(
        clash.ok
            && clash.err.contains("shared prefix `MAP`")
            && clash.err.contains("cadet source rename"),
        "{}",
        clash.err
    );
    refused(
        &home,
        &["show", "MAP-1"],
        "studio/base/MAP-1, studio/work/MAP-1",
    );
    assert_eq!(ok(&home, &["show", "studio/work/MAP-1"]), shown);
    ok(&home, &["source", "rename", "studio/base", "--clear"]);
    m.add_source("studio", &["--force", "--exclude", "work"]);
    refused(&home, &["show", "studio/work/MAP-1"], "hides `work`");
    refused(&home, &["show", "MAP-1"], "no task with key MAP-1");
    let restored = m.add_source("studio", &["--force"]);
    assert!(
        restored.contains("prefix `MAP`  name `Road map`"),
        "{restored}"
    );
    assert_eq!(ok(&home, &["show", "MAP-1"]), shown);
    ok(&home, &["source", "rename", "studio/work", "--clear-name"]);
    assert_eq!(
        ok(&home, &["show", "MAP-1"]),
        "MAP-1  first\nserver key: WOR-1\nstate:      todo\n"
    );
    ok(
        &home,
        &["source", "rename", "studio/work", "--clear-prefix"],
    );
    assert_eq!(ok(&home, &["show", "WOR-1"]), "WOR-1  first\nstate: todo\n");
    refused(&home, &["show", "MAP-1"], "no task with key MAP-1");
    for bad in ["own/OWN", "Day Plan", " Day", "Day\u{1b}"] {
        refused(
            &home,
            &["source", "rename", "studio/work", "--prefix", bad],
            "use a prefix without `/`, whitespace or control characters",
        );
    }
    refused(
        &home,
        &["source", "rename", "studio/work", "--prefix", "a/b"],
        "--prefix `a/b`: use a prefix without `/`, whitespace or control characters",
    );
    assert!(ok(&home, &["show", "own/OWN-1"]).contains("a local task"));
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "wor"],
    );
    refused(&home, &["show", "WOR-1"], "did you mean wor-1?");
    let renamed = ok(&home, &["show", "wor-1"]);
    assert_eq!(ok(&home, &["show", "studio/work/WOR-1"]), renamed);
    assert_eq!(
        ok(&home, &["--project", "studio/work", "show", "WOR-1"]),
        renamed
    );
    let path = m.path("work").join("project.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        config.replace("prefix = \"WOR\"", "prefix = \"NEW\""),
    )
    .unwrap();
    assert_eq!(
        ok(&m.studio(), &["--project", "work", "add", "next"]),
        "NEW-2  next\n"
    );
    ok(
        &home,
        &[
            "--project",
            "studio/work",
            "depends",
            "add",
            "wor-2",
            "WOR-1",
        ],
    );
    assert!(ok(&home, &["show", "wor-2"]).contains("waiting for wor-1 first"));
    ok(
        &home,
        &[
            "--project",
            "studio/work",
            "depends",
            "remove",
            "wor-2",
            "WOR-1",
        ],
    );
    assert_eq!(ok(&home, &["show", "studio/work/WOR-1"]), renamed);
    assert_eq!(
        ok(&home, &["--project", "studio/work", "show", "WOR-1"]),
        renamed
    );
    refused(&home, &["show", "WOR-1"], "did you mean wor-1?");
    std::fs::write(&path, &config).unwrap();
    assert_eq!(ok(&home, &["show", "studio/work/WOR-1"]), renamed);
    ok(&home, &["source", "rename", "studio/work", "--clear"]);
    assert_eq!(ok(&home, &["show", "WOR-1"]), "WOR-1  first\nstate: todo\n");

    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "MAP"],
    );
    let config = std::fs::read_to_string(m.path("work").join("project.toml")).unwrap();
    for (id, owner) in [("existing", "studio/work"), ("archive", "existing")] {
        let folder = m.path(id);
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("project.toml"), config.replace("WOR", "MAP")).unwrap();
        let registration = run(
            &home,
            &[
                "project",
                "add",
                id,
                "--force",
                "--path",
                folder.to_str().unwrap(),
            ],
        );
        assert!(
            registration.ok
                && registration
                    .err
                    .contains(&format!("already used by project `{owner}`")),
            "{}",
            registration.err
        );
        if owner == "studio/work" {
            assert!(
                registration.err.contains("cadet source rename studio/work"),
                "{}",
                registration.err
            );
        }
    }
    ok(&home, &["project", "use", "existing"]);
    ok(&home, &["add", "local map"]);
    refused(&home, &["show", "MAP-1"], "studio/work/MAP-1");
    m.add_source("studio", &["--force", "--exclude", "work"]);
    assert!(ok(&home, &["show", "MAP-1"]).contains("local map"));
}

#[test]
fn source_rename_displays_both_ends_of_a_transfer_and_keeps_its_server_key() {
    let m = Machines::new();
    let home = m.mac();
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "SHIP"],
    );
    ok(
        &home,
        &["source", "rename", "studio/base", "--prefix", "LAND"],
    );
    let transfer: Value = serde_json::from_str(&ok(
        &home,
        &["transfer", "OWN-1", "--to", "studio/work", "--json"],
    ))
    .unwrap();
    assert_eq!(transfer["moved"][0]["to_key"], "SHIP-1");
    assert_eq!(transfer["moved"][0]["server_key"], "WOR-1");
    assert!(ok(&home, &["show", "OWN-1"]).contains("OWN-1 is now studio/work/SHIP-1"));
    assert!(m.work_file().contains("key: WOR-1"));
    let history = run(&home, &["--project", "own", "undo"]);
    assert!(
        history.err.contains("remove or move studio/work/WOR-1"),
        "{}",
        history.err
    );
    assert!(
        ok(&home, &["--project", "studio/work", "show", "WOR-1"]).contains("SHIP-1  a local task")
    );
    refused(
        &home,
        &["transfer", "SHIP-1", "--to", "own"],
        "cannot transfer from remote project `studio/work`",
    );
    ok(&m.studio(), &["transfer", "WOR-1", "--to", "base"]);
    let moved: Value = serde_json::from_str(&ok(&home, &["show", "SHIP-1", "--json"])).unwrap();
    assert_eq!(moved["moved_from"]["key"], "SHIP-1");
    assert_eq!(moved["moved_from"]["server_key"], "WOR-1");
    assert_eq!(moved["task"]["key"], "LAND-1");
    assert_eq!(moved["task"]["server_key"], "BAS-1");
    assert!(ok(&home, &["show", "OWN-1"]).contains("OWN-1 is now studio/base/LAND-1"));
    refused(
        &home,
        &["done", "SHIP-1"],
        "SHIP-1 moved to studio/base/LAND-1",
    );
    ok(&m.studio(), &["--project", "base", "rm", "BAS-1"]);
    ok(&home, &["--project", "studio/base", "add", "next"]);
    refused(
        &home,
        &["depends", "add", "LAND-2", "studio/work/SHIP-1"],
        "SHIP-1 was transferred to `studio/base` (LAND-1)",
    );
    refused(
        &home,
        &["show", "SHIP-1"],
        "SHIP-1 moved to studio/base/LAND-1, where it is no longer present",
    );
}

#[test]
fn source_rename_preserves_the_resume_command_and_a_server_reservation() {
    let mut m = Machines::studio_only();
    let faults = FaultState::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    m.server = Some(start_fault_server(
        m.studio(),
        None,
        Arc::clone(&faults),
        listener,
    ));
    m.add_source("studio", &[]);
    let home = m.mac();
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "SHIP"],
    );
    faults
        .drop_after_put
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let args = [
        "--project",
        "own",
        "transfer",
        "OWN-1",
        "--to",
        "studio/work",
    ];
    let failed = run(&home, &args);
    assert!(!failed.ok, "{}", failed.out);
    let resume = "cadet --project own transfer OWN-1 --to studio/work";
    assert_eq!(failed.err.matches(resume).count(), 1, "{}", failed.err);
    assert!(
        failed.err.contains("cadet show studio/work/SHIP-1"),
        "{}",
        failed.err
    );
    let (open, _) = cadet_app::load_all_open_transfers(&home.join("transfers")).unwrap();
    assert_eq!(open[0].reserved_key.as_deref(), Some("WOR-1"));
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "DOCK"],
    );
    let (unchanged, _) = cadet_app::load_all_open_transfers(&home.join("transfers")).unwrap();
    assert_eq!(unchanged, open);
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let copied = failed.err.split('`').find(|s| *s == resume).unwrap();
    let args: Vec<_> = copied.split_whitespace().skip(1).collect();
    assert!(ok(&home, &args).contains("OWN-1 -> studio/work/DOCK-1"));
    assert_eq!(m.work_files().len(), 1);
    assert!(m.work_file().contains("key: WOR-1"));

    ok(&home, &["add", "Root"]);
    ok(&home, &["add", "Child", "--parent", "OWN-2"]);
    let batch = [
        "transfer",
        "OWN-2",
        "--with-sub-tasks",
        "--to",
        "studio/work",
    ];
    faults
        .drop_after_put
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let interrupted = run(&home, &batch);
    assert!(
        !interrupted.ok && interrupted.err.contains("cadet show studio/work/DOCK-2"),
        "{}",
        interrupted.err
    );
    let resume = "cadet --project own transfer OWN-2 --to studio/work --with-sub-tasks";
    let copied = interrupted.err.split('`').find(|s| *s == resume).unwrap();
    let mut args: Vec<_> = copied.split_whitespace().skip(1).collect();
    args.push("--json");
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "HARBOR"],
    );
    let moved: Value = serde_json::from_str(&ok(&home, &args)).unwrap();
    assert_eq!(moved["moved"][0]["to_key"], "HARBOR-2");
    assert_eq!(moved["moved"][0]["server_key"], "WOR-2");
    assert_eq!(moved["moved"][1]["to_key"], "HARBOR-3");
    assert_eq!(moved["moved"][1]["server_key"], "WOR-3");
    let child: Value = serde_json::from_str(&ok(&home, &["show", "HARBOR-3", "--json"])).unwrap();
    assert_eq!(child["task"]["parent"]["key"], "HARBOR-2");
    ok(&home, &["add", "Cancel root"]);
    ok(&home, &["add", "Cancel child", "--parent", "OWN-4"]);
    faults
        .drop_after_put
        .store(true, std::sync::atomic::Ordering::SeqCst);
    refused(
        &home,
        &[
            "transfer",
            "OWN-4",
            "--with-sub-tasks",
            "--to",
            "studio/work",
        ],
        "cadet show studio/work/HARBOR-4",
    );
    faults
        .offline
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let cancel: Value = serde_json::from_str(&ok(
        &home,
        &[
            "transfer",
            "OWN-4",
            "--with-sub-tasks",
            "--cancel",
            "--json",
        ],
    ))
    .unwrap();
    assert_eq!(cancel["cancelled"][0]["target_key"], "HARBOR-4");
    assert_eq!(cancel["cancelled"][0]["server_key"], "WOR-4");
    assert_eq!(cancel["cancelled"][0]["removed_target_copy"], true);
    assert!(ok(&home, &["show", "OWN-5"]).contains("parent: OWN-4"));
}

#[test]
fn source_rename_refuses_a_clash_with_the_current_servers_fresh_prefix() {
    let m = Machines::new();
    let home = m.mac();
    ok(&m.studio(), &["add", "first"]);
    for n in 1..=4 {
        ok(
            &m.studio(),
            &["--project", "base", "add", &format!("other {n}")],
        );
    }
    ok(&home, &["project", "use", "studio/work"]);
    ok(&home, &["ls"]);
    ok(
        &home,
        &["source", "rename", "studio/base", "--prefix", "NEW"],
    );
    let config = m.path("work").join("project.toml");
    let before = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        before.replace("prefix = \"WOR\"", "prefix = \"NEW\""),
    )
    .unwrap();
    for n in 2..=4 {
        assert_eq!(
            ok(&m.studio(), &["add", &format!("new {n}")]),
            format!("NEW-{n}  new {n}\n")
        );
    }
    refused(
        &home,
        &["done", "NEW-4"],
        "studio/work/NEW-4, studio/base/NEW-4",
    );
    assert!(ok(&m.studio(), &["--project", "work", "show", "NEW-4"]).contains("state: todo"));
    assert!(ok(&m.studio(), &["--project", "base", "show", "BAS-4"]).contains("state: todo"));
    assert!(ok(&home, &["show", "studio/base/NEW-4"]).contains("other 4"));
}

#[test]
fn source_rename_with_a_bad_name_cannot_turn_an_ambiguous_key_into_a_write() {
    let m = Machines::new();
    let home = m.mac();
    add_markdown_with_prefix(&m, &home, "mine", "BAS");
    ok(&home, &["project", "use", "mine"]);
    ok(&home, &["add", "local"]);
    ok(&m.studio(), &["--project", "base", "add", "remote"]);
    m.append_config("[sources.bad]\ntype = \"broken\"\n");
    ok(
        &home,
        &["source", "rename", "studio/base", "--prefix", "BAS"],
    );
    refused(&home, &["done", "BAS-1"], "mine/BAS-1, studio/base/BAS-1");
    let config = home.join("config.toml");
    let before = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        before.replace("prefix = \"BAS\"", "prefix = \"BAS\"\nname = 1"),
    )
    .unwrap();
    refused(&home, &["done", "BAS-1"], "source `studio`");
    assert!(ok(&home, &["--project", "mine", "show", "BAS-1"]).contains("state: todo"));
    assert!(ok(&m.studio(), &["--project", "base", "show", "BAS-1"]).contains("state: todo"));
    assert_eq!(ok(&home, &["done", "mine/BAS-1"]), "BAS-1 done\n");
}

#[test]
fn source_rename_reports_hidden_and_unlisted_projects_without_a_request() {
    let mut m = Machines::studio_only();
    let faults = FaultState::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    m.server = Some(start_fault_server(
        m.studio(),
        None,
        Arc::clone(&faults),
        listener,
    ));
    m.add_source("studio", &["--exclude", "base"]);
    let home = m.mac();
    faults.clear_requests();
    for (id, message) in [
        ("studio/wrok", "not in the known list"),
        ("studio/base", "hides `base`"),
    ] {
        let changed = run(&home, &["source", "rename", id, "--prefix", "SHIP"]);
        assert!(
            changed.ok && changed.err.contains(message),
            "{}",
            changed.err
        );
        assert!(changed.out.contains(id), "{}", changed.out);
    }
    assert!(faults.take_requests().is_empty());
    let saved = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(
        saved.contains("[sources.studio.rename.wrok]")
            && saved.contains("[sources.studio.rename.base]"),
        "{saved}"
    );
}

#[test]
fn source_rename_accepts_a_dashed_prefix_for_a_batch_of_keys() {
    let m = Machines::new();
    let home = m.mac();
    ok(&m.studio(), &["add", "first"]);
    ok(&m.studio(), &["add", "second"]);
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "ON-SITE"],
    );
    let result: Value =
        serde_json::from_str(&ok(&home, &["done", "ON-SITE-1", "ON-SITE-2", "--json"])).unwrap();
    for (i, task) in result["tasks"].as_array().unwrap().iter().enumerate() {
        assert_eq!(task["key"], format!("ON-SITE-{}", i + 1));
        assert_eq!(task["server_key"], format!("WOR-{}", i + 1));
        assert_eq!(task["state"], "done");
    }
    assert_eq!(result["tasks"].as_array().unwrap().len(), 2);
    assert!(ok(&m.studio(), &["show", "WOR-2"]).contains("state: done"));
    assert!(ok(&home, &["show", "studio/work/ON-SITE-1"]).contains("first"));
}

#[test]
fn source_rename_suggests_a_different_prefix_for_two_tasks_with_the_same_number() {
    let m = Machines::new();
    let home = m.mac();
    ok(&m.studio(), &["add", "original"]);
    let config = m.path("work").join("project.toml");
    let before = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        before.replace("prefix = \"WOR\"", "prefix = \"NEW\""),
    )
    .unwrap();
    let uid = cadet_core::TaskUid::generate();
    std::fs::write(
        m.path("work").join("imported.md"),
        format!("---\nuid: {}\nkey: NEW-1\ntitle: Imported\nstate: todo\ncreated: 2026-01-02T00:00:00Z\nupdated: 2026-01-02T00:00:00Z\n---\n", uid.as_str()),
    ).unwrap();
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "WOR"],
    );
    refused(
        &home,
        &["show", "studio/work/WOR-1"],
        "cadet source rename studio/work --prefix",
    );
    ok(
        &home,
        &["source", "rename", "studio/work", "--prefix", "SHIP"],
    );
    assert!(ok(&home, &["show", "studio/work/WOR-1"]).contains("original"));
    assert!(ok(&home, &["show", "studio/work/NEW-1"]).contains("Imported"));
}

#[test]
fn remote_current_stale_cache_checks_server_and_stays_or_refuses_when_unreachable() {
    let mut m = Machines::studio_only();
    let pa_path = add_markdown_with_prefix(&m, &m.studio(), "proj_a", "NEW");
    ok(&m.studio(), &["--project", "proj_a", "add", "Server one"]);
    let pb_path = add_markdown_with_prefix(&m, &m.studio(), "proj_b", "OLD");
    ok(
        &m.studio(),
        &["--project", "proj_b", "add", "Server pb one"],
    );
    add_markdown_with_prefix(&m, &m.studio(), "proj_c", "CCC");
    ok(&m.studio(), &["--project", "proj_c", "add", "Server pc"]);

    m.start();
    m.add_source("studio", &[]);
    ok(&m.mac(), &["ls", "--all-projects"]);

    add_markdown_with_prefix(&m, &m.mac(), "loc_z", "ZZZ");
    for n in 1..=4 {
        ok(
            &m.mac(),
            &["--project", "loc_z", "add", &format!("Local ZZZ {n}")],
        );
    }
    add_markdown_with_prefix(&m, &m.mac(), "loc_q", "QQQ");
    ok(&m.mac(), &["--project", "loc_q", "add", "Local QQQ 1"]);
    ok(&m.mac(), &["--project", "loc_q", "add", "Local QQQ 2"]);
    add_markdown_with_prefix(&m, &m.mac(), "loc_d", "DDD");
    ok(&m.mac(), &["--project", "loc_d", "add", "Local DDD 1"]);

    let pa_cfg = std::fs::read_to_string(pa_path.join("project.toml")).unwrap();
    let pa_updated = pa_cfg.replace("prefix = \"NEW\"", "prefix = \"ZZZ\"");
    assert_ne!(pa_cfg, pa_updated);
    std::fs::write(pa_path.join("project.toml"), pa_updated).unwrap();
    ok(&m.studio(), &["--project", "proj_a", "add", "Server ZZZ 2"]);
    ok(&m.studio(), &["--project", "proj_a", "add", "Server ZZZ 3"]);
    ok(&m.studio(), &["--project", "proj_a", "add", "Server ZZZ 4"]);

    let pb_cfg = std::fs::read_to_string(pb_path.join("project.toml")).unwrap();
    let pb_updated = pb_cfg.replace("prefix = \"OLD\"", "prefix = \"QQQ\"");
    assert_ne!(pb_cfg, pb_updated);
    std::fs::write(pb_path.join("project.toml"), pb_updated).unwrap();
    ok(&m.studio(), &["--project", "proj_b", "add", "Server QQQ 2"]);

    let done_remote = finish(
        cadet(&m.mac())
            .env("CADET_PROJECT", "studio/proj_a")
            .args(["done", "ZZZ-4"]),
    );
    assert!(done_remote.ok, "{}", done_remote.err);
    assert_eq!(done_remote.out, "ZZZ-4 done\n");
    let srv_z4: Value = serde_json::from_str(&ok(
        &m.studio(),
        &["--project", "proj_a", "show", "ZZZ-4", "--json"],
    ))
    .unwrap();
    assert_eq!(srv_z4["task"]["state"], "done");
    let loc_z4: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "loc_z", "show", "ZZZ-4", "--json"],
    ))
    .unwrap();
    assert_eq!(loc_z4["task"]["state"], "todo");

    let flag_show = ok(&m.mac(), &["--project", "studio/proj_b", "show", "QQQ-2"]);
    assert!(flag_show.contains("Server QQQ 2"), "{flag_show}");

    m.stop();

    let blocked_write = finish(
        cadet(&m.mac())
            .env("CADET_PROJECT", "studio/proj_c")
            .args(["done", "DDD-1"]),
    );
    assert!(!blocked_write.ok, "{}", blocked_write.out);
    assert!(
        blocked_write
            .err
            .contains("cannot check whether DDD-1 belongs to current project `studio/proj_c`"),
        "{}",
        blocked_write.err
    );
    assert!(
        blocked_write.err.contains("loc_d/DDD-1"),
        "{}",
        blocked_write.err
    );
    let loc_d1: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "loc_d", "show", "DDD-1", "--json"],
    ))
    .unwrap();
    assert_eq!(loc_d1["task"]["state"], "todo");

    let cached_show = finish(
        cadet(&m.mac())
            .env("CADET_PROJECT", "studio/proj_c")
            .args(["show", "DDD-1"]),
    );
    assert!(cached_show.ok, "{}", cached_show.err);
    assert!(
        cached_show.out.contains("DDD-1  Local DDD 1"),
        "{}",
        cached_show.out
    );
    assert!(
        cached_show.err.contains("source `studio` is unreachable"),
        "{}",
        cached_show.err
    );
}

#[test]
fn remote_current_moved_key_checks_server_before_leaving_for_local_prefix() {
    let mut m = Machines::studio_only();
    let src_path = add_markdown_with_prefix(&m, &m.studio(), "src_p", "PAA");
    add_markdown_with_prefix(&m, &m.studio(), "dst_p", "PBB");
    for n in 1..=3 {
        ok(
            &m.studio(),
            &["--project", "src_p", "add", &format!("Server PAA {n}")],
        );
    }
    ok(
        &m.studio(),
        &["--project", "src_p", "transfer", "PAA-3", "--to", "dst_p"],
    );
    let src_cfg = std::fs::read_to_string(src_path.join("project.toml")).unwrap();
    let src_updated = src_cfg.replace("prefix = \"PAA\"", "prefix = \"NEW\"");
    assert_ne!(src_cfg, src_updated);
    std::fs::write(src_path.join("project.toml"), src_updated).unwrap();

    m.start();
    m.add_source("studio", &[]);
    ok(&m.mac(), &["ls", "--all-projects"]);

    add_markdown_with_prefix(&m, &m.mac(), "loc_p", "PAA");
    for n in 1..=3 {
        ok(
            &m.mac(),
            &["--project", "loc_p", "add", &format!("Local PAA {n}")],
        );
    }

    let moved_done = finish(
        cadet(&m.mac())
            .env("CADET_PROJECT", "studio/src_p")
            .args(["done", "PAA-3"]),
    );
    assert!(!moved_done.ok, "{}", moved_done.out);
    assert!(
        moved_done.err.contains("PAA-3 moved to"),
        "{}",
        moved_done.err
    );
    let loc_p3: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "loc_p", "show", "PAA-3", "--json"],
    ))
    .unwrap();
    assert_eq!(loc_p3["task"]["state"], "todo");

    let moved_show = finish(
        cadet(&m.mac())
            .env("CADET_PROJECT", "studio/src_p")
            .args(["show", "PAA-3"]),
    );
    assert!(moved_show.ok, "{}", moved_show.err);
    assert!(
        moved_show.out.contains("PAA-3 is now studio/dst_p/PBB-1"),
        "{}",
        moved_show.out
    );
}

#[test]
fn remote_target_stale_prefix_refuses_after_sync_without_changing_anything() {
    let mut m = Machines::studio_only();
    let pa_path = add_markdown_with_prefix(&m, &m.studio(), "proj_a", "PAA");
    ok(&m.studio(), &["--project", "proj_a", "add", "PA one"]);
    ok(&m.studio(), &["--project", "proj_a", "add", "PA two"]);

    m.start();
    m.add_source("studio", &[]);
    ok(&m.mac(), &["ls", "--all-projects"]);

    let pa_cfg = std::fs::read_to_string(pa_path.join("project.toml")).unwrap();
    let pa_updated = pa_cfg.replace("prefix = \"PAA\"", "prefix = \"PAZ\"");
    assert_ne!(pa_cfg, pa_updated);
    std::fs::write(pa_path.join("project.toml"), pa_updated).unwrap();

    add_markdown_with_prefix(&m, &m.studio(), "proj_b", "PAA");
    ok(&m.studio(), &["--project", "proj_b", "add", "PB one"]);
    ok(&m.studio(), &["--project", "proj_b", "add", "PB two"]);
    let listener = m.stop_keeping_port();
    m.start_on(listener);

    let stale_rm = run(&m.mac(), &["rm", "PAA-2"]);
    assert!(!stale_rm.ok, "{}", stale_rm.out);
    assert!(
        stale_rm
            .err
            .contains("project `studio/proj_a` now uses key prefix `PAZ`, not `PAA`"),
        "{}",
        stale_rm.err
    );
    assert!(
        stale_rm.err.contains("studio/proj_a/PAA-2"),
        "{}",
        stale_rm.err
    );
    assert!(
        stale_rm.err.contains("cadet ls --all-projects"),
        "{}",
        stale_rm.err
    );

    assert!(ok(&m.studio(), &["--project", "proj_a", "show", "PAA-2"]).contains("PA two"));
    assert!(ok(&m.studio(), &["--project", "proj_b", "show", "PAA-2"]).contains("PB two"));

    assert_eq!(
        ok(&m.mac(), &["rm", "studio/proj_a/PAA-2"]),
        "studio/proj_a/PAA-2 removed\n"
    );
    assert!(ok(&m.mac(), &["--project", "studio/proj_a", "show", "PAA-1"]).contains("PA one"));
    assert!(ok(&m.studio(), &["--project", "proj_b", "show", "PAA-2"]).contains("PB two"));
}

#[test]
fn unsynced_listed_source_project_warns_on_foreign_write_not_read() {
    let m = Machines::new();
    let other_path = m.path("other");
    ok(
        &m.mac(),
        &[
            "project",
            "add",
            "other",
            "--backend",
            "markdown",
            "--path",
            other_path.to_str().unwrap(),
            "--prefix",
            "OTH",
        ],
    );
    ok(&m.mac(), &["--project", "other", "add", "Other task"]);
    ok(&m.mac(), &["--project", "studio/work", "ls"]);

    let read_out = run(&m.mac(), &["show", "OTH-1"]);
    assert!(read_out.ok, "{}", read_out.err);
    assert!(!read_out.err.contains("studio/base"), "{}", read_out.err);

    let write_out = run(&m.mac(), &["done", "OTH-1"]);
    assert!(write_out.ok, "{}", write_out.err);
    assert_eq!(write_out.out, "other/OTH-1 done\n");
    assert!(
        write_out
            .err
            .contains("could not check project(s) for prefix `OTH`: studio/base"),
        "{}",
        write_out.err
    );
}

#[test]
fn source_add_wildcards_exclude_refusal_and_live_server_discovery() {
    let m = Machines::new();

    let added = finish(
        cadet(&m.mac())
            .args([
                "source",
                "add",
                "studio",
                "--url",
                &m.url(),
                "--only",
                "*",
                "--exclude",
                "private-*",
                "--exclude",
                "base",
                "--token-stdin",
                "--force",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(added.ok, "{}", added.err);
    assert!(added.out.contains("studio/work"), "{}", added.out);
    assert!(!added.out.contains("studio/base"), "{}", added.out);

    let cfg = std::fs::read_to_string(m.mac().join("config.toml")).unwrap();
    assert!(cfg.contains("projects = [\"*\"]"), "{cfg}");
    assert!(cfg.contains("exclude = [\"private-*\", \"base\"]"), "{cfg}");

    let ls = ok(&m.mac(), &["source", "ls"]);
    assert!(ls.contains("studio/work"), "{ls}");
    assert!(!ls.contains("studio/base"), "{ls}");
    assert!(!ls.contains("studio/*"), "{ls}");
    assert!(
        ls.contains("exclude `private-*` matched no project"),
        "{ls}"
    );

    let refused_excl = run(&m.mac(), &["--project", "studio/base", "ls"]);
    assert!(!refused_excl.ok);
    assert!(
        refused_excl.err.contains("`exclude`") && refused_excl.err.contains("base"),
        "{}",
        refused_excl.err
    );

    add_markdown_with_prefix(&m, &m.studio(), "extra", "EXT");
    add_markdown_with_prefix(&m, &m.studio(), "private-vault", "PRV");
    ok(
        &m.studio(),
        &["--project", "extra", "add", "Live from server"],
    );

    let ls_after = ok(&m.mac(), &["source", "ls"]);
    assert!(ls_after.contains("studio/extra"), "{ls_after}");
    assert!(!ls_after.contains("studio/private-vault"), "{ls_after}");

    let extra_tasks = ok(&m.mac(), &["--project", "studio/extra", "ls"]);
    assert!(extra_tasks.contains("Live from server"), "{extra_tasks}");

    let refused_priv = run(&m.mac(), &["--project", "studio/private-vault", "ls"]);
    assert!(!refused_priv.ok);
    assert!(
        refused_priv.err.contains("`exclude`") && refused_priv.err.contains("private-*"),
        "{}",
        refused_priv.err
    );

    for flag in ["--only", "--exclude"] {
        let bad = finish(
            cadet(&m.mac())
                .args([
                    "source",
                    "add",
                    "badsrc",
                    "--url",
                    &m.url(),
                    flag,
                    "bad/pat",
                    "--token-stdin",
                ])
                .write_stdin(format!("{TOKEN}\n")),
        );
        assert!(!bad.ok);
        assert!(bad.err.contains("bad/pat"), "{flag}: {}", bad.err);
    }
}

#[test]
fn source_foreign_reader_respects_wildcards_and_exclusions() {
    let m = Machines::new();
    add_markdown_with_prefix(&m, &m.studio(), "peer", "PER");
    let work_out = ok(&m.studio(), &["--project", "work", "add", "Work task"]);
    let work_key = work_out.split_whitespace().next().unwrap().to_string();
    ok(&m.studio(), &["--project", "peer", "add", "Peer prereq"]);
    let base_out = ok(&m.studio(), &["--project", "base", "add", "Base hidden"]);
    let base_key = base_out.split_whitespace().next().unwrap().to_string();

    let added = finish(
        cadet(&m.mac())
            .args([
                "source",
                "add",
                "studio",
                "--url",
                &m.url(),
                "--only",
                "*",
                "--exclude",
                "base",
                "--token-stdin",
                "--force",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(added.ok, "{}", added.err);

    let linked = ok(
        &m.mac(),
        &[
            "--project",
            "studio/work",
            "depends",
            "add",
            &work_key,
            "studio/peer/PER-1",
        ],
    );
    assert!(linked.contains(&work_key), "{linked}");

    let shown = ok(&m.mac(), &["--project", "studio/work", "show", &work_key]);
    assert!(shown.contains("PER-1"), "{shown}");

    let hidden_ref = format!("studio/base/{base_key}");
    let hidden_link = run(
        &m.mac(),
        &[
            "--project",
            "studio/work",
            "depends",
            "add",
            &work_key,
            &hidden_ref,
        ],
    );
    assert!(!hidden_link.ok, "{}", hidden_link.out);
    assert!(
        hidden_link.err.contains("not among the projects"),
        "{}",
        hidden_link.err
    );
}

#[test]
fn project_excluded_after_restart_stays_hidden_from_cached_client_prereq_and_transfer() {
    let mut m = Machines::new();
    add_markdown_with_prefix(&m, &m.studio(), "secret", "SEC");
    let work_out = ok(&m.studio(), &["--project", "work", "add", "Work waiting"]);
    let work_key = work_out.split_whitespace().next().unwrap().to_string();
    let move_out = ok(&m.studio(), &["--project", "work", "add", "Will move"]);
    let move_key = move_out.split_whitespace().next().unwrap().to_string();
    ok(
        &m.studio(),
        &["--project", "secret", "add", "Secret prereq"],
    );

    ok(
        &m.studio(),
        &[
            "--project",
            "work",
            "depends",
            "add",
            &work_key,
            "secret/SEC-1",
        ],
    );
    ok(
        &m.studio(),
        &["--project", "work", "transfer", &move_key, "--to", "secret"],
    );

    ok(&m.mac(), &["source", "ls"]);
    let cached_secret = ok(&m.mac(), &["--project", "studio/secret", "ls"]);
    assert!(cached_secret.contains("Secret prereq"), "{cached_secret}");
    ok(&m.mac(), &["--project", "studio/work", "ls"]);

    let listener = m.stop_keeping_port();
    let filter =
        cadet_registry::ProjectFilter::parse(Some(&["*".into()]), Some(&["secret".into()]))
            .unwrap();
    let storage = Arc::new(ConfiguredStorage::open_with_filter(m.studio(), filter).unwrap());
    m.server = Some(Server::start_with(storage, listener));

    let ls_after = ok(&m.mac(), &["source", "ls"]);
    assert!(ls_after.contains("studio/work"), "{ls_after}");
    assert!(
        ls_after.contains("studio/secret  markdown  not listed now"),
        "{ls_after}"
    );

    let write_excluded = run(&m.mac(), &["--project", "studio/secret", "add", "Blocked"]);
    assert!(!write_excluded.ok, "{}", write_excluded.out);
    assert!(
        write_excluded.err.contains("does not serve `secret`"),
        "{}",
        write_excluded.err
    );

    let shown_work: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "studio/work", "show", &work_key, "--json"],
    ))
    .unwrap();
    let uid = shown_work["task"]["uid"].as_str().unwrap();
    let claim_blocked = run(
        &m.mac(),
        &[
            "--project",
            "studio/work",
            "claim",
            &work_key,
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
    assert!(!claim_blocked.ok, "{}", claim_blocked.out);
    assert!(
        !claim_blocked.err.contains("secret")
            && !claim_blocked.err.contains("SEC-1")
            && !claim_blocked.err.contains("Secret prereq"),
        "{}",
        claim_blocked.err
    );

    let transferred_lookup = run(&m.mac(), &["--project", "studio/work", "show", &move_key]);
    assert!(!transferred_lookup.ok, "{}", transferred_lookup.out);
    assert!(
        !transferred_lookup.err.contains("secret") && !transferred_lookup.err.contains("SEC-2"),
        "{}",
        transferred_lookup.err
    );
}

#[test]
fn removed_source_project_names_source_ls_and_reports_default_change() {
    let m = Machines::new();
    ok(&m.mac(), &["project", "use", "studio/base"]);
    ok(&m.studio(), &["project", "rm", "base"]);

    let stale_read = run(&m.mac(), &["--project", "studio/base", "ls"]);
    assert!(!stale_read.ok, "{}", stale_read.out);
    assert!(
        stale_read.err.contains("does not serve `base`")
            && stale_read.err.contains("cadet source ls")
            && stale_read.err.contains("cadet project rm studio/base"),
        "{}",
        stale_read.err
    );

    let early_rm = run(&m.mac(), &["project", "rm", "studio/base"]);
    assert!(!early_rm.ok, "{}", early_rm.out);
    assert!(
        early_rm.err.contains("serves `base`") && early_rm.err.contains("cadet source ls"),
        "{}",
        early_rm.err
    );

    let ls = ok(&m.mac(), &["source", "ls"]);
    assert!(ls.contains("studio/base  sqlite  not listed now"), "{ls}");

    let forgotten = ok(&m.mac(), &["project", "rm", "studio/base"]);
    assert_eq!(
        forgotten.trim(),
        "forgot project `studio/base` — its remote data was not touched; default project is now `own`"
    );

    ok(&m.mac(), &["project", "rm", "own"]);
    ok(&m.mac(), &["project", "use", "studio/work"]);
    ok(&m.studio(), &["project", "rm", "work"]);
    ok(&m.mac(), &["source", "ls"]);

    let forgotten_last = ok(&m.mac(), &["project", "rm", "studio/work"]);
    assert_eq!(
        forgotten_last.trim(),
        "forgot project `studio/work` — its remote data was not touched; no default project is set"
    );
}

#[test]
fn source_add_reports_unserved_only_and_unmatched_exclude() {
    let m = Machines::new();

    let partial = finish(
        cadet(&m.mac())
            .args([
                "source",
                "add",
                "studio",
                "--url",
                &m.url(),
                "--only",
                "work",
                "--only",
                "typo",
                "--exclude",
                "missing-*",
                "--token-stdin",
                "--force",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(partial.ok, "{}", partial.err);
    assert!(
        partial.out.contains("  studio/work  markdown\n"),
        "{}",
        partial.out
    );
    assert!(
        partial.out.contains("  studio/typo  not served\n"),
        "{}",
        partial.out
    );
    assert!(
        partial
            .out
            .contains("  exclude `missing-*` matched no project\n"),
        "{}",
        partial.out
    );

    let none_matched = finish(
        cadet(&m.mac())
            .args([
                "source",
                "add",
                "studio",
                "--url",
                &m.url(),
                "--only",
                "wrok",
                "--token-stdin",
                "--force",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(none_matched.ok, "{}", none_matched.err);
    assert!(
        none_matched
            .out
            .contains("  none of its projects match your filter\n"),
        "{}",
        none_matched.out
    );
    assert!(
        none_matched.out.contains("  studio/wrok  not served\n"),
        "{}",
        none_matched.out
    );

    let wildcard_only = finish(
        cadet(&m.mac())
            .args([
                "source",
                "add",
                "studio",
                "--url",
                &m.url(),
                "--only",
                "missing-*",
                "--token-stdin",
                "--force",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(wildcard_only.ok, "{}", wildcard_only.err);
    assert!(
        wildcard_only
            .out
            .contains("  none of its projects match your filter\n"),
        "{}",
        wildcard_only.out
    );
    assert!(
        !wildcard_only.out.contains("not served"),
        "{}",
        wildcard_only.out
    );
}

#[test]
fn source_add_reports_malformed_credentials_instead_of_missing_token() {
    let m = Machines::new();
    let creds = m.mac().join("credentials.toml");

    std::fs::write(&creds, "[[broken\n").unwrap();
    let malformed = run(
        &m.mac(),
        &["source", "add", "studio", "--url", &m.url(), "--force"],
    );
    assert!(!malformed.ok, "{}", malformed.out);
    assert!(
        malformed.err.contains("malformed credentials"),
        "{}",
        malformed.err
    );

    std::fs::write(
        &creds,
        format!("[sources.studio]\ntoken = 5\nurl = \"{}\"\n", m.url()),
    )
    .unwrap();
    let wrong_type = run(
        &m.mac(),
        &["source", "add", "studio", "--url", &m.url(), "--force"],
    );
    assert!(!wrong_type.ok, "{}", wrong_type.out);
    assert!(
        wrong_type.err.contains("must be a string"),
        "{}",
        wrong_type.err
    );

    std::fs::write(
        &creds,
        format!("[sources.studio]\ntoken = \"{TOKEN}\"\nurl = \"http://127.0.0.1:9\"\n"),
    )
    .unwrap();
    let moved_url = run(
        &m.mac(),
        &["source", "add", "studio", "--url", &m.url(), "--force"],
    );
    assert!(!moved_url.ok, "{}", moved_url.out);
    assert!(
        moved_url.err.contains("a token is required"),
        "{}",
        moved_url.err
    );
}

fn add_owner_field(path: &Path) {
    let mut cfg = std::fs::read_to_string(path).unwrap();
    if !cfg.contains("name = \"owner\"") {
        cfg.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n");
        std::fs::write(path, cfg).unwrap();
    }
}

fn set_shipped_terminal(path: &Path) {
    let orig = std::fs::read_to_string(path).unwrap();
    let cfg = orig
        .replace(
            "states = [\"todo\", \"doing\", \"blocked\", \"done\"]",
            "states = [\"todo\", \"doing\", \"blocked\", \"done\", \"shipped\"]",
        )
        .replace("terminal = [\"done\"]", "terminal = [\"shipped\"]");
    assert_ne!(cfg, orig);
    assert!(cfg.contains("terminal = [\"shipped\"]"));
    std::fs::write(path, cfg).unwrap();
}

#[test]
fn local_task_depends_on_server_task_with_aliases_custom_terminal_and_server_to_client_unchanged() {
    let mut m = Machines::studio_only();
    let srv_cadet = m.dir.path().join("studio-cadet");
    ok(
        &m.studio(),
        &[
            "project",
            "add",
            "cadet",
            "--name",
            "Server Cadet",
            "--backend",
            "markdown",
            "--path",
            srv_cadet.to_str().unwrap(),
            "--prefix",
            "CADET",
        ],
    );
    set_shipped_terminal(&m.dir.path().join("work/project.toml"));
    add_owner_field(&m.dir.path().join("own/project.toml"));

    ok(
        &m.studio(),
        &["--project", "work", "add", "Server work task"],
    );
    ok(
        &m.studio(),
        &["--project", "base", "add", "Server base task"],
    );
    ok(
        &m.studio(),
        &["--project", "cadet", "add", "Server cadet task"],
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    let storage = ConfiguredStorage::open(m.studio(), None).unwrap();
    m.server = Some(Server::start_with(Arc::new(storage), listener));
    m.add_source("studio", &[]);

    let local_cadet = m.dir.path().join("local-cadet");
    ok(
        &m.mac(),
        &[
            "project",
            "add",
            "cadet",
            "--name",
            "Local Cadet",
            "--backend",
            "markdown",
            "--path",
            local_cadet.to_str().unwrap(),
            "--prefix",
            "CADET",
        ],
    );
    ok(&m.mac(), &["--project", "cadet", "add", "Local cadet task"]);
    ok(&m.mac(), &["--project", "own", "add", "Wait on shipped"]);
    ok(&m.mac(), &["--project", "own", "add", "Wait on alias"]);
    ok(
        &m.mac(),
        &["--project", "own", "add", "Wait on local cadet"],
    );
    ok(
        &m.mac(),
        &["--project", "own", "add", "Wait on standalone remote"],
    );

    ok(
        &m.mac(),
        &[
            "source",
            "rename",
            "studio/work",
            "--prefix",
            "SWORK",
            "--name",
            "Studio Work",
        ],
    );
    ok(
        &m.mac(),
        &[
            "source",
            "rename",
            "studio/cadet",
            "--prefix",
            "SCADET",
            "--name",
            "Studio Cadet",
        ],
    );

    cadet(&m.mac())
        .args([
            "project",
            "add",
            "rembase",
            "--backend",
            "remote",
            "--url",
            &m.url(),
            "--remote-project",
            "base",
            "--token-stdin",
        ])
        .write_stdin(TOKEN)
        .assert()
        .success();

    ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "depends",
            "add",
            "OWN-2",
            "studio/work/WOR-1",
        ],
    );
    ok(
        &m.mac(),
        &["--project", "own", "depends", "add", "OWN-3", "SCADET-1"],
    );
    ok(
        &m.mac(),
        &["--project", "own", "depends", "add", "OWN-4", "CADET-1"],
    );
    ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "depends",
            "add",
            "OWN-5",
            "rembase/BAS-1",
        ],
    );

    let own2: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap();
    assert_eq!(own2["task"]["waits"][0]["project"], "studio/work");
    assert_eq!(own2["task"]["waits"][0]["key"], "SWORK-1");
    assert_eq!(own2["task"]["waits"][0]["server_key"], "WOR-1");
    assert_eq!(own2["task"]["waits"][0]["reason"], "unfinished");
    let own2_text = ok(&m.mac(), &["--project", "own", "show", "OWN-2"]);
    assert!(
        own2_text.contains("waiting for studio/work/SWORK-1"),
        "{own2_text}"
    );

    let own3: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-3", "--json"],
    ))
    .unwrap();
    assert_eq!(own3["task"]["waits"][0]["project"], "studio/cadet");
    assert_eq!(own3["task"]["waits"][0]["key"], "SCADET-1");
    assert_eq!(own3["task"]["waits"][0]["server_key"], "CADET-1");

    let own4: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-4", "--json"],
    ))
    .unwrap();
    assert_eq!(own4["task"]["waits"][0]["project"], "cadet");
    assert_eq!(own4["task"]["waits"][0]["key"], "CADET-1");
    assert!(own4["task"]["waits"][0].get("server_key").is_none());

    let own2_uid = own2["task"]["uid"].as_str().unwrap().to_string();
    ok(&m.studio(), &["--project", "work", "mv", "WOR-1", "done"]);
    let elig_before: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "ls", "--eligible", "--json"],
    ))
    .unwrap();
    let elig_keys: Vec<&str> = elig_before["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert_eq!(elig_keys, vec!["OWN-1"]);
    refused(
        &m.mac(),
        &[
            "--project",
            "own",
            "claim",
            "OWN-2",
            "--uid",
            &own2_uid,
            "--owner",
            "alice",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
        "studio/work/SWORK-1 (unfinished)",
    );

    ok(
        &m.studio(),
        &["--project", "work", "mv", "WOR-1", "shipped"],
    );
    let elig_after: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "ls", "--eligible", "--json"],
    ))
    .unwrap();
    let elig_keys_after: Vec<&str> = elig_after["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert_eq!(elig_keys_after, vec!["OWN-1", "OWN-2"]);
    ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "claim",
            "OWN-2",
            "--uid",
            &own2_uid,
            "--owner",
            "alice",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
    );

    ok(&m.studio(), &["--project", "base", "mv", "BAS-1", "done"]);
    let own5_show: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-5", "--json"],
    ))
    .unwrap();
    assert_eq!(own5_show["task"]["depends_on"][0]["project"], "rembase");
    assert_eq!(own5_show["task"]["depends_on"][0]["reason"], Value::Null);

    refused(
        &m.mac(),
        &[
            "--project",
            "studio/work",
            "depends",
            "add",
            "SWORK-1",
            "OWN-1",
        ],
        "does not match any project source `studio` shows",
    );
    refused(
        &m.mac(),
        &[
            "--project",
            "studio/work",
            "depends",
            "add",
            "SWORK-1",
            "own/OWN-1",
        ],
        "not among the projects source `studio` shows",
    );

    refused(
        &m.mac(),
        &[
            "--project",
            "own",
            "parent",
            "set",
            "OWN-1",
            "studio/work/WOR-1",
        ],
        "local project on this machine",
    );
    refused(
        &m.mac(),
        &["--project", "own", "parent", "set", "OWN-1", "SWORK-1"],
        "SWORK-1 does not match any project in this home",
    );
    refused(
        &m.mac(),
        &[
            "--project",
            "own",
            "add",
            "Child of remote",
            "--parent",
            "studio/work/WOR-1",
        ],
        "local project on this machine",
    );
    refused(
        &m.mac(),
        &["--project", "own", "depends", "add", "OWN-3", "own-1"],
        "did you mean OWN-1?",
    );

    let local_dst = m.dir.path().join("local-dst");
    ok(
        &m.mac(),
        &[
            "project",
            "add",
            "localdst",
            "--name",
            "Local Dest",
            "--backend",
            "markdown",
            "--path",
            local_dst.to_str().unwrap(),
            "--prefix",
            "LDST",
        ],
    );
    ok(
        &m.mac(),
        &["--project", "own", "transfer", "OWN-3", "--to", "localdst"],
    );
    let moved_local: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "localdst", "show", "LDST-1", "--json"],
    ))
    .unwrap();
    assert_eq!(moved_local["task"]["waits"][0]["project"], "studio/cadet");
    assert_eq!(moved_local["task"]["waits"][0]["key"], "SCADET-1");
    refused(
        &m.mac(),
        &[
            "--project",
            "localdst",
            "transfer",
            "LDST-1",
            "--to",
            "studio/work",
        ],
        "depends on remote prerequisite",
    );
}

#[test]
fn local_server_prerequisite_authority_isolation_and_unreachable_blocks_after_cached_success() {
    let mut m1 = Machines::studio_only();
    add_owner_field(&m1.dir.path().join("own/project.toml"));
    ok(
        &m1.studio(),
        &["--project", "work", "add", "Studio work task"],
    );
    let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
    m1.addr = l1.local_addr().unwrap().to_string();
    let s1 = ConfiguredStorage::open(m1.studio(), None).unwrap();
    m1.server = Some(Server::start_with(Arc::new(s1), l1));
    m1.add_source("studio", &[]);

    let studio_task: Value = serde_json::from_str(&ok(
        &m1.studio(),
        &["--project", "work", "show", "WOR-1", "--json"],
    ))
    .unwrap();
    let shared_uid = studio_task["task"]["uid"].as_str().unwrap().to_string();

    let m2 = Machines::studio_only();
    let other_dir = m2.dir.path().join("other-work");
    ok(
        &m2.studio(),
        &[
            "project",
            "add",
            "other",
            "--name",
            "Other",
            "--backend",
            "markdown",
            "--path",
            other_dir.to_str().unwrap(),
            "--prefix",
            "OTH",
        ],
    );
    std::fs::write(
        other_dir.join("cloned.md"),
        format!(
            "---\nuid: {shared_uid}\nkey: OTH-1\ntitle: \"Done on other\"\nstate: done\ncreated: 2026-12-01T00:00:00Z\nupdated: 2026-12-01T00:00:00Z\n---\n"
        ),
    )
    .unwrap();
    ok(&m2.studio(), &["--project", "other", "ls"]);
    let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let url2 = format!("http://{}", l2.local_addr().unwrap());
    let s2 = ConfiguredStorage::open(m2.studio(), Some(&["other".to_string()])).unwrap();
    let _srv2 = Server::start_with(Arc::new(s2), l2);
    cadet(&m1.mac())
        .args(["source", "add", "other", "--url", &url2, "--token-stdin"])
        .write_stdin(TOKEN)
        .assert()
        .success();

    let mirror_dir = m1.dir.path().join("mirror");
    ok(
        &m1.mac(),
        &[
            "project",
            "add",
            "mirror",
            "--name",
            "Mirror",
            "--backend",
            "markdown",
            "--path",
            mirror_dir.to_str().unwrap(),
            "--prefix",
            "MIR",
        ],
    );
    std::fs::write(
        mirror_dir.join("cloned.md"),
        format!(
            "---\nuid: {shared_uid}\nkey: MIR-1\ntitle: \"Done locally\"\nstate: done\ncreated: 2026-12-01T00:00:00Z\nupdated: 2026-12-01T00:00:00Z\n---\n"
        ),
    )
    .unwrap();
    ok(&m1.mac(), &["--project", "mirror", "ls"]);

    ok(&m1.mac(), &["--project", "own", "add", "Depends on studio"]);
    ok(
        &m1.mac(),
        &[
            "--project",
            "own",
            "depends",
            "add",
            "OWN-2",
            "studio/work/WOR-1",
        ],
    );
    let own2: Value = serde_json::from_str(&ok(
        &m1.mac(),
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap();
    let own2_uid = own2["task"]["uid"].as_str().unwrap().to_string();

    assert_eq!(own2["task"]["waits"][0]["project"], "studio/work");
    assert_eq!(own2["task"]["waits"][0]["reason"], "unfinished");
    refused(
        &m1.mac(),
        &[
            "--project",
            "own",
            "claim",
            "OWN-2",
            "--uid",
            &own2_uid,
            "--owner",
            "alice",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
        "studio/work/WOR-1 (unfinished)",
    );

    ok(&m1.studio(), &["--project", "work", "mv", "WOR-1", "done"]);
    ok(&m1.mac(), &["--project", "studio/work", "ls"]);
    let elig_online: Value = serde_json::from_str(&ok(
        &m1.mac(),
        &["--project", "own", "ls", "--eligible", "--json"],
    ))
    .unwrap();
    assert_eq!(elig_online["tasks"].as_array().unwrap().len(), 2);

    let port_listener = m1.stop_keeping_port();
    drop(port_listener);
    let elig_offline: Value = serde_json::from_str(&ok(
        &m1.mac(),
        &["--project", "own", "ls", "--eligible", "--json"],
    ))
    .unwrap();
    let offline_keys: Vec<&str> = elig_offline["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert_eq!(offline_keys, vec!["OWN-1"]);
    refused(
        &m1.mac(),
        &[
            "--project",
            "own",
            "claim",
            "OWN-2",
            "--uid",
            &own2_uid,
            "--owner",
            "alice",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
        "unreadable_project",
    );

    let _ = std::fs::remove_file(m1.mac().join("index.db"));
    let shown_no_index: Value = serde_json::from_str(&ok(
        &m1.mac(),
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap();
    assert_eq!(shown_no_index["task"]["waits"][0]["project"], "studio");
    assert_eq!(
        shown_no_index["task"]["waits"][0]["reason"],
        "unreadable_project"
    );

    let relistener = TcpListener::bind(&m1.addr).unwrap();
    let s1_again = ConfiguredStorage::open(m1.studio(), None).unwrap();
    m1.server = Some(Server::start_with(Arc::new(s1_again), relistener));
    let elig_recovered: Value = serde_json::from_str(&ok(
        &m1.mac(),
        &["--project", "own", "ls", "--eligible", "--json"],
    ))
    .unwrap();
    assert_eq!(elig_recovered["tasks"].as_array().unwrap().len(), 2);
    ok(
        &m1.mac(),
        &[
            "--project",
            "own",
            "claim",
            "OWN-2",
            "--uid",
            &own2_uid,
            "--owner",
            "alice",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
    );

    ok(
        &m1.mac(),
        &["--project", "own", "depends", "add", "OWN-2", "MIR-1"],
    );
    refused(
        &m1.mac(),
        &[
            "--project",
            "own",
            "depends",
            "remove",
            "OWN-2",
            &shared_uid,
        ],
        "matches multiple prerequisites",
    );
    let studio_link = format!("source:studio/{shared_uid}");
    ok(
        &m1.mac(),
        &[
            "--project",
            "own",
            "depends",
            "remove",
            "OWN-2",
            &studio_link,
        ],
    );
    let after_targeted_rm: Value = serde_json::from_str(&ok(
        &m1.mac(),
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap();
    let remaining_deps = after_targeted_rm["task"]["depends_on"].as_array().unwrap();
    assert_eq!(remaining_deps.len(), 1);
    assert_eq!(remaining_deps[0]["project"], "mirror");
    assert_eq!(remaining_deps[0]["uid"], shared_uid);
}

#[test]
fn local_server_prerequisite_follows_moves_keeps_deleted_broken_with_reused_key_and_removes_by_uid()
{
    let mut m = Machines::studio_only();
    add_owner_field(&m.dir.path().join("own/project.toml"));
    ok(
        &m.studio(),
        &["--project", "work", "add", "Movable work task"],
    );
    ok(
        &m.studio(),
        &["--project", "base", "add", "Existing base task"],
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m.addr = listener.local_addr().unwrap().to_string();
    let storage = ConfiguredStorage::open(m.studio(), None).unwrap();
    m.server = Some(Server::start_with(Arc::new(storage), listener));
    m.add_source("studio", &[]);

    ok(&m.mac(), &["--project", "own", "add", "Follow move"]);
    ok(&m.mac(), &["--project", "own", "add", "Follow old key"]);
    ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "depends",
            "add",
            "OWN-2",
            "studio/work/WOR-1",
        ],
    );
    let prereq_uid = serde_json::from_str::<Value>(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap()["task"]["depends_on"][0]["uid"]
        .as_str()
        .unwrap()
        .to_string();

    ok(
        &m.studio(),
        &["--project", "work", "transfer", "WOR-1", "--to", "base"],
    );
    let after_move: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap();
    assert_eq!(after_move["task"]["waits"][0]["project"], "studio/base");
    assert_eq!(after_move["task"]["waits"][0]["key"], "BAS-2");
    assert_eq!(after_move["task"]["waits"][0]["uid"], prereq_uid);
    assert_eq!(after_move["task"]["waits"][0]["reason"], "unfinished");

    ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "depends",
            "add",
            "OWN-3",
            "studio/work/WOR-1",
        ],
    );
    let own3_after: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-3", "--json"],
    ))
    .unwrap();
    assert_eq!(own3_after["task"]["waits"][0]["project"], "studio/base");
    assert_eq!(own3_after["task"]["waits"][0]["uid"], prereq_uid);

    ok(&m.studio(), &["--project", "base", "mv", "BAS-2", "done"]);
    let own2_done: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap();
    assert_eq!(own2_done["task"]["depends_on"][0]["project"], "studio/base");
    assert_eq!(own2_done["task"]["depends_on"][0]["reason"], Value::Null);

    ok(&m.studio(), &["--project", "base", "rm", "BAS-2"]);
    let reused_uid = cadet_core::TaskUid::generate();
    std::fs::write(
        m.dir.path().join("work/reused.md"),
        format!(
            "---\nuid: {}\nkey: WOR-1\ntitle: \"Reused key\"\nstate: done\ncreated: 2026-12-02T00:00:00Z\nupdated: 2026-12-02T00:00:00Z\n---\n",
            reused_uid.as_str()
        ),
    )
    .unwrap();
    ok(&m.studio(), &["--project", "work", "ls"]);

    let broken: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap();
    let own2_uid = broken["task"]["uid"].as_str().unwrap().to_string();
    assert_eq!(broken["task"]["waits"][0]["uid"], prereq_uid);
    assert_eq!(broken["task"]["waits"][0]["reason"], "not_found_in_source");
    refused(
        &m.mac(),
        &[
            "--project",
            "own",
            "claim",
            "OWN-2",
            "--uid",
            &own2_uid,
            "--owner",
            "alice",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
        "not_found_in_source",
    );

    ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "depends",
            "remove",
            "OWN-2",
            "studio/work/WOR-1",
        ],
    );
    let still_broken: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap();
    assert_eq!(still_broken["task"]["waits"][0]["uid"], prereq_uid);

    let port_listener = m.stop_keeping_port();
    drop(port_listener);
    ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "depends",
            "remove",
            "OWN-2",
            &prereq_uid,
        ],
    );
    let repaired: Value = serde_json::from_str(&ok(
        &m.mac(),
        &["--project", "own", "show", "OWN-2", "--json"],
    ))
    .unwrap();
    assert!(
        repaired["task"]["depends_on"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    ok(
        &m.mac(),
        &[
            "--project",
            "own",
            "claim",
            "OWN-2",
            "--uid",
            &own2_uid,
            "--owner",
            "alice",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
    );
}

fn spawn_mock_source(
    version_header: Option<&'static str>,
    body: &'static str,
) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let mut resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            if let Some(version) = version_header {
                resp.push_str(&format!("X-Cadet-Version: {version}\r\n"));
            }
            resp.push_str("\r\n");
            resp.push_str(body);
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (url, handle)
}

#[test]
fn source_ls_shows_storage_and_version_for_mixed_standalone_legacy_unknown_and_offline() {
    let mut m = Machines::new();
    let expected_version = ok(&m.mac(), &["--version"])
        .trim()
        .strip_prefix("cadet ")
        .unwrap()
        .to_string();

    let ls = ok(&m.mac(), &["source", "ls"]);
    assert!(
        ls.contains(&format!("version {expected_version}")),
        "expected version {expected_version} in:\n{ls}"
    );
    assert!(ls.contains("  studio/work  markdown"), "{ls}");
    assert!(ls.contains("  studio/base  sqlite"), "{ls}");
    assert!(
        !ls.contains(&m.path("work").to_string_lossy().to_string())
            && !ls.contains(&m.path("base").to_string_lossy().to_string()),
        "source ls leaked server paths:\n{ls}"
    );

    let standalone_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let standalone_url = format!("http://{}", standalone_listener.local_addr().unwrap());
    let standalone_storage =
        Arc::new(cadet_server::storage::sqlite::SqliteStorage::open_in_memory(60).unwrap());
    let _standalone = Server::start_with(standalone_storage, standalone_listener);
    let created = finish(
        cadet(&m.mac())
            .args([
                "project",
                "add",
                "solo-tmp",
                "--backend",
                "remote",
                "--url",
                &standalone_url,
                "--remote-project",
                "cloud",
                "--prefix",
                "CLD",
                "--token-stdin",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(created.ok, "{}", created.err);
    ok(&m.mac(), &["project", "rm", "solo-tmp"]);
    let added_solo = finish(
        cadet(&m.mac())
            .args([
                "source",
                "add",
                "solo",
                "--url",
                &standalone_url,
                "--token-stdin",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(added_solo.ok, "{}", added_solo.err);
    assert!(
        added_solo
            .out
            .contains(&format!("version {expected_version}"))
            && added_solo.out.contains("  solo/cloud  sqlite"),
        "{}",
        added_solo.out
    );

    let ls_both = ok(&m.mac(), &["source", "ls"]);
    assert!(ls_both.contains("  solo/cloud  sqlite"), "{ls_both}");

    let opted_dir = tempfile::tempdir().unwrap();
    let opted_root = opted_dir.path().canonicalize().unwrap();
    let opted_home = opted_root.join("srv-home");
    let opted_projects = opted_root.join("secret-opted-projects");
    std::fs::create_dir_all(&opted_home).unwrap();
    std::fs::write(opted_home.join("config.toml"), "").unwrap();
    std::fs::create_dir_all(&opted_projects).unwrap();
    let opted_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let opted_url = format!("http://{}", opted_listener.local_addr().unwrap());
    let opted_storage = Arc::new(
        ConfiguredStorage::open_with_options(
            opted_home,
            cadet_registry::ProjectFilter::parse(None, None).unwrap(),
            Some(cadet_server::config::ProjectCreation {
                root: opted_projects.clone(),
            }),
        )
        .unwrap(),
    );
    let _opted = Server::start_with(opted_storage, opted_listener);
    let added_opted = finish(
        cadet(&m.mac())
            .args([
                "source",
                "add",
                "opted",
                "--url",
                &opted_url,
                "--token-stdin",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(added_opted.ok, "{}", added_opted.err);
    let created_on_opted = ok(
        &m.mac(),
        &[
            "project",
            "add",
            "opted/fresh",
            "--prefix",
            "FRSH",
            "--name",
            "Fresh",
        ],
    );
    assert!(
        created_on_opted.contains("created project `opted/fresh`"),
        "{created_on_opted}"
    );
    let ls_opted = ok(&m.mac(), &["source", "ls"]);
    assert!(
        ls_opted.contains(&format!("{opted_url}  version {expected_version}")),
        "{ls_opted}"
    );
    assert!(ls_opted.contains("  opted/fresh  markdown"), "{ls_opted}");
    assert!(
        !ls_opted.contains(&opted_projects.to_string_lossy().to_string()),
        "source ls leaked projects_dir:\n{ls_opted}"
    );

    m.stop();
    let ls_offline = ok(&m.mac(), &["source", "ls"]);
    assert!(
        ls_offline.contains(&format!("version {expected_version}")),
        "{ls_offline}"
    );
    assert!(ls_offline.contains("  last answered 2"), "{ls_offline}");
    assert!(
        ls_offline.contains("  studio/work  markdown"),
        "{ls_offline}"
    );
    assert!(ls_offline.contains("  studio/base  sqlite"), "{ls_offline}");

    let (legacy_url, legacy_handle) = spawn_mock_source(
        None,
        r#"[{"id":"old","config_toml":"","config_version":1,"change_seq":0}]"#,
    );
    let added_legacy = finish(
        cadet(&m.mac())
            .args([
                "source",
                "add",
                "legacy",
                "--url",
                &legacy_url,
                "--token-stdin",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(added_legacy.ok, "{}", added_legacy.err);
    assert!(
        added_legacy.out.contains("version unknown")
            && added_legacy.out.contains("  legacy/old  unknown"),
        "{}",
        added_legacy.out
    );

    let (future_url, future_handle) = spawn_mock_source(
        Some("9.8.7+abcdef0"),
        r#"[{"id":"next","config_toml":"","config_version":1,"change_seq":0,"storage":"postgres"}]"#,
    );
    let added_future = finish(
        cadet(&m.mac())
            .args([
                "source",
                "add",
                "future",
                "--url",
                &future_url,
                "--token-stdin",
            ])
            .write_stdin(format!("{TOKEN}\n")),
    );
    assert!(added_future.ok, "{}", added_future.err);

    let ls_all = ok(&m.mac(), &["source", "ls"]);
    assert!(
        ls_all.contains(&format!("{legacy_url}  version unknown")),
        "{ls_all}"
    );
    assert!(ls_all.contains("  legacy/old  unknown"), "{ls_all}");
    assert!(
        ls_all.contains(&format!("{future_url}  version 9.8.7+abcdef0")),
        "{ls_all}"
    );
    assert!(ls_all.contains("  future/next  unknown"), "{ls_all}");

    legacy_handle.join().unwrap();
    future_handle.join().unwrap();
}
