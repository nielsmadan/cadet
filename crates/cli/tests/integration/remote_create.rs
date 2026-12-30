use crate::shared;

use assert_cmd::Command;
use cadet_registry::ProjectFilter;
use cadet_server::config::ProjectCreation;
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_server::storage::sqlite::SqliteStorage;
use cadet_server::storage::{
    BoxFuture, ProjectRecord, ScanResult, Storage, StorageError, WriteIntent, Written,
};
use predicates::prelude::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, mpsc};
use tokio::sync::oneshot;

const TOKEN: &str = "remote-create-test-token";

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

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent();
        let request = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}/v1{path}", self.url))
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

fn ok_with_stderr(home: &Path, args: &[&str]) -> (String, String) {
    let out = cadet(home).args(args).assert().success();
    (
        String::from_utf8(out.get_output().stdout.clone()).unwrap(),
        String::from_utf8(out.get_output().stderr.clone()).unwrap(),
    )
}

fn fail(home: &Path, args: &[&str]) -> String {
    let out = cadet(home).args(args).assert().failure();
    String::from_utf8(out.get_output().stderr.clone()).unwrap()
}

fn add_local(home: &Path, id: &str, path: &Path, prefix: &str) {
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
            "--name",
            id,
        ],
    );
}

fn add_source(home: &Path, name: &str, url: &str, extra: &[&str]) {
    let mut cmd = cadet(home);
    cmd.args(["source", "add", name, "--url", url, "--token-stdin"])
        .args(extra)
        .write_stdin(format!("{TOKEN}\n"))
        .assert()
        .success();
}

fn sample_project_toml(id: &str, prefix: &str) -> String {
    format!(
        "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
    )
}

struct Env {
    dir: tempfile::TempDir,
    server: Server,
}

impl Env {
    fn new(filter: ProjectFilter, enable_create: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let srv_home = dir.path().join("srv-home");
        let projects_dir = dir.path().join("new-projects");
        std::fs::create_dir_all(&projects_dir).unwrap();
        add_local(&srv_home, "work", &dir.path().join("existing/work"), "WOR");
        let creation = enable_create.then(|| ProjectCreation {
            root: std::fs::canonicalize(&projects_dir).unwrap(),
        });
        let storage = ConfiguredStorage::open_with_options(srv_home, filter, creation).unwrap();
        let server = Server::start(Arc::new(storage));
        Self { dir, server }
    }

    fn srv_home(&self) -> PathBuf {
        self.dir.path().join("srv-home")
    }

    fn cli_home(&self) -> PathBuf {
        self.dir.path().join("cli-home")
    }

    fn projects_dir(&self) -> PathBuf {
        self.dir.path().join("new-projects")
    }

    fn srv_config(&self) -> String {
        std::fs::read_to_string(self.srv_home().join("config.toml")).unwrap()
    }

    fn cli_config(&self) -> String {
        std::fs::read_to_string(self.cli_home().join("config.toml")).unwrap()
    }

    fn new_dir_entries(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.projects_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

#[test]
fn disabled_by_default_refuses_source_and_direct_with_or_without_force() {
    let env = Env::new(ProjectFilter::default(), false);
    add_source(&env.cli_home(), "studio", &env.server.url, &[]);
    let srv_before = env.srv_config();
    let cli_before = env.cli_config();

    for extra in [&[][..], &["--force"][..]] {
        let mut args = vec!["project", "add", "studio/fresh", "--prefix", "FRSH"];
        args.extend_from_slice(extra);
        let err = fail(&env.cli_home(), &args);
        assert!(err.contains("no such project is served here"), "{err}");
        assert!(err.contains("disabled"), "{err}");

        let mut direct = vec![
            "project",
            "add",
            "fresh",
            "--backend",
            "remote",
            "--url",
            &env.server.url,
            "--token",
            TOKEN,
            "--prefix",
            "FRSH",
        ];
        direct.extend_from_slice(extra);
        let err = fail(&env.cli_home(), &direct);
        assert!(err.contains("no such project is served here"), "{err}");
    }

    assert_eq!(env.srv_config(), srv_before);
    assert_eq!(env.cli_config(), cli_before);
    assert!(env.new_dir_entries().is_empty());
}

#[test]
fn create_add_close_works_without_server_restart_on_source_and_direct_remote() {
    let env = Env::new(ProjectFilter::default(), true);
    add_source(&env.cli_home(), "studio", &env.server.url, &[]);

    let created = ok(
        &env.cli_home(),
        &[
            "project",
            "add",
            "studio/alpha",
            "--prefix",
            "ALPH",
            "--name",
            "Alpha",
        ],
    );
    assert!(
        created.contains("created project `studio/alpha`"),
        "{created}"
    );
    assert!(env.projects_dir().join("alpha/project.toml").is_file());

    let added = ok(
        &env.cli_home(),
        &["--project", "studio/alpha", "add", "Ship remote create"],
    );
    assert!(added.contains("ALPH-1"), "{added}");
    let closed = ok(
        &env.cli_home(),
        &["--project", "studio/alpha", "done", "ALPH-1"],
    );
    assert!(closed.contains("ALPH-1"), "{closed}");

    let on_server = ok(
        &env.srv_home(),
        &["--project", "alpha", "show", "ALPH-1", "--json"],
    );
    let parsed: Value = serde_json::from_str(&on_server).unwrap();
    assert_eq!(parsed["task"]["state"], "done");
    assert_eq!(parsed["task"]["title"], "Ship remote create");

    // Direct `--backend remote` also works without restart.
    let direct = ok(
        &env.cli_home(),
        &[
            "project",
            "add",
            "beta",
            "--backend",
            "remote",
            "--url",
            &env.server.url,
            "--token",
            TOKEN,
            "--prefix",
            "BETA",
            "--name",
            "Beta",
        ],
    );
    assert!(direct.contains("created remote project `beta`"), "{direct}");
    ok(
        &env.cli_home(),
        &["--project", "beta", "add", "Direct task"],
    );
    ok(&env.cli_home(), &["--project", "beta", "done", "BETA-1"]);
    let beta_on_srv = ok(
        &env.srv_home(),
        &["--project", "beta", "show", "BETA-1", "--json"],
    );
    let beta_val: Value = serde_json::from_str(&beta_on_srv).unwrap();
    assert_eq!(beta_val["task"]["state"], "done");

    // Existing config edits and project deletion stay refused on the opted-in server.
    let (put_status, _) = env.server.request(
        "PUT",
        "/projects/alpha/config",
        Some(
            &json!({"config_toml": sample_project_toml("alpha", "ALPH"), "expected_version": null}),
        ),
    );
    assert_eq!(put_status, 409);
    let (del_status, _) = env.server.request("DELETE", "/projects/alpha", None);
    assert_eq!(del_status, 404);
}

#[test]
fn server_filter_refuses_without_force_and_creates_unshared_with_force() {
    let filter = ProjectFilter::parse(
        Some(&["work".into(), "team-*".into()]),
        Some(&["team-secret".into()]),
    )
    .unwrap();
    let env = Env::new(filter, true);
    add_source(&env.cli_home(), "studio", &env.server.url, &[]);
    let srv_before = env.srv_config();

    let err = fail(
        &env.cli_home(),
        &["project", "add", "studio/other", "--prefix", "OTHR"],
    );
    assert!(
        err.contains("server's `projects` setting in server.toml"),
        "{err}"
    );
    assert!(err.contains("--force"), "{err}");
    assert_eq!(env.srv_config(), srv_before);
    assert!(env.new_dir_entries().is_empty());

    let err = fail(
        &env.cli_home(),
        &["project", "add", "studio/team-secret", "--prefix", "TSEC"],
    );
    assert!(
        err.contains("server's `exclude` setting in server.toml"),
        "{err}"
    );
    assert!(err.contains("--force"), "{err}");
    assert_eq!(env.srv_config(), srv_before);
    assert!(env.new_dir_entries().is_empty());

    let (out, note) = ok_with_stderr(
        &env.cli_home(),
        &[
            "project",
            "add",
            "studio/other",
            "--prefix",
            "OTHR",
            "--force",
        ],
    );
    assert!(out.contains("created project `other`"), "{out}");
    assert!(note.contains("no client sees it yet"), "{note}");
    assert!(
        note.contains("server's `projects` setting in server.toml"),
        "{note}"
    );
    assert!(env.projects_dir().join("other/project.toml").is_file());
    assert!(env.srv_config().contains("[projects.other]"));

    let (_, listed) = env.server.request("GET", "/projects", None);
    let ids: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["work"]);

    let (out2, note2) = ok_with_stderr(
        &env.cli_home(),
        &[
            "project",
            "add",
            "studio/team-secret",
            "--prefix",
            "TSEC",
            "--force",
        ],
    );
    assert!(out2.contains("created project `team-secret`"), "{out2}");
    assert!(
        note2.contains("server's `exclude` setting in server.toml"),
        "{note2}"
    );
    assert!(
        env.projects_dir()
            .join("team-secret/project.toml")
            .is_file()
    );

    // Direct remote with --force outside server filter does not register a broken local entry.
    let cli_before_direct = env.cli_config();
    let (direct_out, direct_note) = ok_with_stderr(
        &env.cli_home(),
        &[
            "project",
            "add",
            "hidden-direct",
            "--backend",
            "remote",
            "--url",
            &env.server.url,
            "--token",
            TOKEN,
            "--prefix",
            "HDDR",
            "--force",
        ],
    );
    assert!(
        direct_out.contains("not shared by the server"),
        "{direct_out}"
    );
    assert!(
        direct_note.contains("server's `projects` setting in server.toml"),
        "{direct_note}"
    );
    assert_eq!(env.cli_config(), cli_before_direct);
    assert!(
        env.projects_dir()
            .join("hidden-direct/project.toml")
            .is_file()
    );
}

#[test]
fn client_filter_refuses_without_force_and_guides_scripts_with_force() {
    let env = Env::new(ProjectFilter::default(), true);
    add_source(
        &env.cli_home(),
        "studio",
        &env.server.url,
        &["--only", "team-*", "--exclude", "team-priv*"],
    );
    let srv_before = env.srv_config();
    let cli_before = env.cli_config();

    let err = fail(
        &env.cli_home(),
        &["project", "add", "studio/alpha", "--prefix", "ALPH"],
    );
    assert!(err.contains("this client's `projects` filter"), "{err}");
    assert!(err.contains("--force"), "{err}");
    assert_eq!(env.srv_config(), srv_before);
    assert!(env.new_dir_entries().is_empty());

    let err = fail(
        &env.cli_home(),
        &["project", "add", "studio/team-priv1", "--prefix", "TPRV"],
    );
    assert!(
        err.contains("this client's `exclude` filter (`team-priv*`)"),
        "{err}"
    );
    assert!(err.contains("--force"), "{err}");
    assert_eq!(env.srv_config(), srv_before);
    assert!(env.new_dir_entries().is_empty());

    // Non-interactive `--force` for client `projects` mismatch prints a working command.
    let (out, note) = ok_with_stderr(
        &env.cli_home(),
        &[
            "project",
            "add",
            "studio/alpha",
            "--prefix",
            "ALPH",
            "--force",
        ],
    );
    assert!(out.contains("created project `alpha`"), "{out}");
    assert_eq!(env.cli_config(), cli_before);
    assert!(note.contains("cadet source add studio"), "{note}");
    assert!(note.contains("--only 'team-*'"), "{note}");
    assert!(note.contains("--only alpha"), "{note}");
    assert!(note.contains("--exclude 'team-priv*'"), "{note}");
    assert!(note.contains("--force"), "{note}");

    // Running that printed filter update makes `studio/alpha` visible and usable.
    ok(
        &env.cli_home(),
        &[
            "source",
            "add",
            "studio",
            "--url",
            &env.server.url,
            "--only",
            "team-*",
            "--only",
            "alpha",
            "--exclude",
            "team-priv*",
            "--force",
        ],
    );
    let listed = ok(&env.cli_home(), &["project", "ls"]);
    assert!(listed.contains("studio/alpha"), "{listed}");
    ok(
        &env.cli_home(),
        &["--project", "studio/alpha", "add", "Visible now"],
    );

    // Non-interactive `--force` for client `exclude` mismatch names the exclusion.
    let cli_before_excl = env.cli_config();
    let (out, note) = ok_with_stderr(
        &env.cli_home(),
        &[
            "project",
            "add",
            "studio/team-priv1",
            "--prefix",
            "TPRV",
            "--force",
        ],
    );
    assert!(out.contains("created project `team-priv1`"), "{out}");
    assert_eq!(env.cli_config(), cli_before_excl);
    assert!(note.contains("`exclude` (`team-priv*`)"), "{note}");
    assert!(
        note.contains("adding it to `projects` would not show it"),
        "{note}"
    );

    // Non-interactive `--force` when BOTH `exclude` and `projects` hide the id names both.
    let env_both = Env::new(ProjectFilter::default(), true);
    add_source(
        &env_both.cli_home(),
        "studio",
        &env_both.server.url,
        &["--only", "team-*", "--exclude", "priv-*"],
    );
    let (out_both, note_both) = ok_with_stderr(
        &env_both.cli_home(),
        &[
            "project",
            "add",
            "studio/priv-one",
            "--prefix",
            "PRVO",
            "--force",
        ],
    );
    assert!(
        out_both.contains("created project `priv-one`"),
        "{out_both}"
    );
    assert!(note_both.contains("`exclude` (`priv-*`)"), "{note_both}");
    assert!(
        note_both.contains("adding it to `projects` alone would not show it"),
        "{note_both}"
    );

    // Inapplicable `--path` on `<source>/<id>` explains why clearly.
    let path_err = fail(
        &env.cli_home(),
        &[
            "project",
            "add",
            "studio/with-path",
            "--path",
            "/tmp/nope",
            "--prefix",
            "WPTH",
        ],
    );
    assert!(
        path_err.contains("--path does not apply when creating a project on source `studio`"),
        "{path_err}"
    );
}

#[cfg(unix)]
#[test]
fn interactive_offer_accepts_declines_and_skips_when_excluded() {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    let run_pty = |home: &Path, args: &[&str], answer: Option<&[u8]>| -> (bool, String) {
        let main = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&main).unwrap();
        unlockpt(&main).unwrap();
        let name = ptsname(&main, Vec::new()).unwrap();
        let terminal = std::fs::File::options()
            .read(true)
            .write(true)
            .open(name.to_str().unwrap())
            .unwrap();
        let mut child = shared::cadet(home)
            .args(args)
            .stdin(terminal.try_clone().unwrap())
            .stderr(terminal.try_clone().unwrap())
            .stdout(terminal.try_clone().unwrap())
            .spawn()
            .unwrap();
        drop(terminal);
        let mut main = std::fs::File::from(main);
        let mut reader = main.try_clone().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });

        let mut transcript = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        if let Some(reply) = answer {
            while !String::from_utf8_lossy(&transcript).contains("[y/N]") {
                let left = deadline.saturating_duration_since(Instant::now());
                let chunk = rx.recv_timeout(left).unwrap_or_else(|_| {
                    panic!(
                        "prompt did not appear: {}",
                        String::from_utf8_lossy(&transcript)
                    )
                });
                transcript.extend(chunk);
            }
            main.write_all(reply).unwrap();
            main.flush().unwrap();
        }
        let status = child.wait().unwrap();
        drop(main);
        while let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
            transcript.extend(chunk);
        }
        (
            status.success(),
            String::from_utf8_lossy(&transcript).into_owned(),
        )
    };

    let env = Env::new(ProjectFilter::default(), true);
    add_source(
        &env.cli_home(),
        "studio",
        &env.server.url,
        &["--only", "team-*", "--exclude", "team-priv*"],
    );

    // Accepting the offer adds `beta` to the client filter and makes `studio/beta` appear.
    let (ok_yes, out_yes) = run_pty(
        &env.cli_home(),
        &[
            "project",
            "add",
            "studio/beta",
            "--prefix",
            "BETA",
            "--name",
            "Beta",
            "--force",
        ],
        Some(b"y\n"),
    );
    assert!(ok_yes, "{out_yes}");
    assert!(
        out_yes.contains("added `beta` to source `studio`'s filter"),
        "{out_yes}"
    );
    assert!(
        env.cli_config().contains("\"beta\""),
        "{}",
        env.cli_config()
    );
    let listed = ok(&env.cli_home(), &["project", "ls"]);
    assert!(listed.contains("studio/beta"), "{listed}");
    ok(
        &env.cli_home(),
        &["--project", "studio/beta", "add", "After accept"],
    );

    // Declining leaves client settings untouched.
    let cfg_before_decline = env.cli_config();
    let (ok_no, out_no) = run_pty(
        &env.cli_home(),
        &[
            "project",
            "add",
            "studio/gamma",
            "--prefix",
            "GAMM",
            "--name",
            "Gamma",
            "--force",
        ],
        Some(b"n\n"),
    );
    assert!(ok_no, "{out_no}");
    assert!(
        out_no.contains("left source `studio`'s filter unchanged"),
        "{out_no}"
    );
    assert_eq!(env.cli_config(), cfg_before_decline);
    assert!(env.projects_dir().join("gamma/project.toml").is_file());

    // Excluded project never prompts to add to `projects` and names the exclusion.
    let cfg_before_excl = env.cli_config();
    let (ok_excl, out_excl) = run_pty(
        &env.cli_home(),
        &[
            "project",
            "add",
            "studio/team-priv2",
            "--prefix",
            "TPV2",
            "--name",
            "Priv2",
            "--force",
        ],
        None,
    );
    assert!(ok_excl, "{out_excl}");
    assert!(out_excl.contains("`exclude` (`team-priv*`)"), "{out_excl}");
    assert!(!out_excl.contains("[y/N]"), "{out_excl}");
    assert_eq!(env.cli_config(), cfg_before_excl);

    // Dual-hidden: server filter and client `projects` filter both do not match; accepting
    // updates the client filter and notes the project will appear once the server shares it.
    let srv_filter = ProjectFilter::parse(Some(&["work".into(), "team-*".into()]), None).unwrap();
    let dual = Env::new(srv_filter, true);
    add_source(
        &dual.cli_home(),
        "studio",
        &dual.server.url,
        &["--only", "team-*"],
    );
    let (ok_dual, out_dual) = run_pty(
        &dual.cli_home(),
        &[
            "project",
            "add",
            "studio/dual-hidden",
            "--prefix",
            "DUAL",
            "--name",
            "Dual",
            "--force",
        ],
        Some(b"y\n"),
    );
    assert!(ok_dual, "{out_dual}");
    assert!(
        out_dual.contains("server's `projects` setting in server.toml"),
        "{out_dual}"
    );
    assert!(
        out_dual.contains("it will appear as `studio/dual-hidden` once the server shares it"),
        "{out_dual}"
    );
    assert!(
        dual.cli_config().contains("\"dual-hidden\""),
        "{}",
        dual.cli_config()
    );
}

#[test]
fn collisions_are_refused_even_with_force_and_leave_existing_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let srv_home = dir.path().join("srv-home");
    let projects_dir = dir.path().join("new-projects");
    std::fs::create_dir_all(&projects_dir).unwrap();
    add_local(&srv_home, "work", &dir.path().join("existing/work"), "WOR");
    add_local(
        &srv_home,
        "secret",
        &dir.path().join("existing/secret"),
        "SEC",
    );
    ok(&srv_home, &["--project", "work", "add", "Keep work"]);
    ok(&srv_home, &["--project", "secret", "add", "Keep secret"]);

    // Pre-existing directory with a sentinel file inside `projects_dir`.
    let preexist = projects_dir.join("preexist");
    std::fs::create_dir(&preexist).unwrap();
    std::fs::write(preexist.join("sentinel.txt"), "do-not-touch").unwrap();
    let prefile = projects_dir.join("prefile");
    std::fs::write(&prefile, "keep-file").unwrap();
    #[cfg(unix)]
    let prelink = {
        let link = projects_dir.join("prelink");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();
        link
    };

    let filter = ProjectFilter::parse(None, Some(&["secret".into()])).unwrap();
    let storage = ConfiguredStorage::open_with_options(
        srv_home.clone(),
        filter,
        Some(ProjectCreation {
            root: std::fs::canonicalize(&projects_dir).unwrap(),
        }),
    )
    .unwrap();
    let server = Server::start(Arc::new(storage));
    let cli_home = dir.path().join("cli-home");
    add_source(&cli_home, "studio", &server.url, &[]);

    let work_cfg_before =
        std::fs::read_to_string(dir.path().join("existing/work/project.toml")).unwrap();
    let secret_cfg_before =
        std::fs::read_to_string(dir.path().join("existing/secret/project.toml")).unwrap();
    let srv_cfg_before = std::fs::read_to_string(srv_home.join("config.toml")).unwrap();

    // Existing shared id refused with and without --force.
    for extra in [&[][..], &["--force"][..]] {
        let mut args = vec!["project", "add", "studio/work", "--prefix", "NEWW"];
        args.extend_from_slice(extra);
        let err = fail(&cli_home, &args);
        assert!(err.contains("already exists"), "{err}");
    }

    // Existing unshared id: refused by filter without --force; refused as existing with --force.
    let err = fail(
        &cli_home,
        &["project", "add", "studio/secret", "--prefix", "NSEC"],
    );
    assert!(err.contains("exclude"), "{err}");
    let err = fail(
        &cli_home,
        &[
            "project",
            "add",
            "studio/secret",
            "--prefix",
            "NSEC",
            "--force",
        ],
    );
    assert!(err.contains("already exists"), "{err}");

    // Existing shared prefix (case-insensitive) refused even with --force.
    let err = fail(
        &cli_home,
        &[
            "project",
            "add",
            "studio/other1",
            "--prefix",
            "wor",
            "--force",
        ],
    );
    assert!(err.contains("already used by project `work`"), "{err}");

    // Existing unshared prefix (case-insensitive) refused even with --force without naming `secret`.
    let err = fail(
        &cli_home,
        &[
            "project",
            "add",
            "studio/other2",
            "--prefix",
            "sec",
            "--force",
        ],
    );
    assert!(err.contains("already in use on this server"), "{err}");
    assert!(
        !err.contains("secret"),
        "must not leak unshared project id: {err}"
    );

    // Pre-existing folder, file, symlink, and nested registered Markdown path are refused.
    let err = fail(
        &cli_home,
        &[
            "project",
            "add",
            "studio/preexist",
            "--prefix",
            "PREX",
            "--force",
        ],
    );
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(
        std::fs::read_to_string(preexist.join("sentinel.txt")).unwrap(),
        "do-not-touch"
    );

    let err = fail(
        &cli_home,
        &[
            "project",
            "add",
            "studio/prefile",
            "--prefix",
            "PRFL",
            "--force",
        ],
    );
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(std::fs::read_to_string(&prefile).unwrap(), "keep-file");

    #[cfg(unix)]
    {
        let err = fail(
            &cli_home,
            &[
                "project",
                "add",
                "studio/prelink",
                "--prefix",
                "PRLK",
                "--force",
            ],
        );
        assert!(err.contains("already exists"), "{err}");
        assert!(prelink.symlink_metadata().unwrap().file_type().is_symlink());
    }

    // Descendant registered Markdown path (even if its folder is currently missing on disk)
    // still produces the specific folder-overlap refusal rather than a generic unreadability error.
    let desc_dir = tempfile::tempdir().unwrap();
    let desc_home = desc_dir.path().join("srv");
    let desc_projects = desc_dir.path().join("new-projects");
    std::fs::create_dir_all(&desc_projects).unwrap();
    add_local(&desc_home, "seed", &desc_dir.path().join("seed"), "SEED");
    let descendant = desc_projects.join("nested-child/tasks");
    add_local(&desc_home, "nested-desc", &descendant, "DESC");
    std::fs::remove_dir_all(desc_projects.join("nested-child")).unwrap();
    let desc_storage = ConfiguredStorage::open_with_options(
        desc_home,
        ProjectFilter::default(),
        Some(ProjectCreation {
            root: std::fs::canonicalize(&desc_projects).unwrap(),
        }),
    )
    .unwrap();
    let desc_server = Server::start(Arc::new(desc_storage));
    let (desc_status, desc_body) = desc_server.request(
        "POST",
        "/projects",
        Some(&json!({
            "id": "nested-child",
            "config_toml": sample_project_toml("nested-child", "NSTC"),
            "force": true,
        })),
    );
    assert_eq!(desc_status, 409, "{desc_body}");
    assert!(
        desc_body["message"]
            .as_str()
            .unwrap()
            .contains("overlaps an existing project"),
        "{desc_body}"
    );
    assert!(!desc_projects.join("nested-child").exists());

    // Creating inside an ancestor Markdown project folder is also refused.
    let ancestor_dir = tempfile::tempdir().unwrap();
    let anc_home = ancestor_dir.path().join("srv");
    let anc_root = ancestor_dir.path().join("parent-proj");
    add_local(&anc_home, "parent", &anc_root, "PRNT");
    let anc_sub = anc_root.join("sub");
    std::fs::create_dir_all(&anc_sub).unwrap();
    let anc_storage = ConfiguredStorage::open_with_options(
        anc_home,
        ProjectFilter::default(),
        Some(ProjectCreation {
            root: std::fs::canonicalize(&anc_sub).unwrap(),
        }),
    )
    .unwrap();
    let anc_server = Server::start(Arc::new(anc_storage));
    let (anc_status, anc_body) = anc_server.request(
        "POST",
        "/projects",
        Some(&json!({
            "id": "inside",
            "config_toml": sample_project_toml("inside", "INSD"),
            "force": true,
        })),
    );
    assert_eq!(anc_status, 409, "{anc_body}");
    assert!(
        anc_body["message"]
            .as_str()
            .unwrap()
            .contains("overlaps an existing project"),
        "{anc_body}"
    );
    assert!(!anc_sub.join("inside").exists());

    assert_eq!(
        std::fs::read_to_string(dir.path().join("existing/work/project.toml")).unwrap(),
        work_cfg_before
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("existing/secret/project.toml")).unwrap(),
        secret_cfg_before
    );
    assert_eq!(
        std::fs::read_to_string(srv_home.join("config.toml")).unwrap(),
        srv_cfg_before
    );
    assert!(!projects_dir.join("other1").exists());
    assert!(!projects_dir.join("other2").exists());
}

#[test]
fn unreadable_local_store_blocks_creation_until_recovered_while_client_remote_entry_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let srv_home = dir.path().join("srv-home");
    let projects_dir = dir.path().join("new-projects");
    std::fs::create_dir_all(&projects_dir).unwrap();

    let work_path = dir.path().join("existing/work");
    let work_moved = dir.path().join("existing/work.moved");
    let notes_db = dir.path().join("existing/notes.db");
    let notes_toml = dir.path().join("existing/notes.toml");
    let notes_toml_moved = dir.path().join("existing/notes.toml.moved");
    let secret_path = dir.path().join("existing/secret");
    let secret_moved = dir.path().join("existing/secret.moved");

    add_local(&srv_home, "work", &work_path, "WOR");
    ok(
        &srv_home,
        &[
            "project",
            "add",
            "notes",
            "--backend",
            "local-db",
            "--path",
            notes_db.to_str().unwrap(),
            "--prefix",
            "NOT",
            "--name",
            "Notes",
        ],
    );
    add_local(&srv_home, "secret", &secret_path, "SEC");

    // Add an unrelated client-only remote project entry to the server's config.toml (no cache).
    let cfg_path = srv_home.join("config.toml");
    let mut srv_cfg = std::fs::read_to_string(&cfg_path).unwrap();
    srv_cfg
        .push_str("\n[projects.client-only]\nbackend = \"remote\"\nurl = \"http://127.0.0.1:1\"\n");
    std::fs::write(&cfg_path, &srv_cfg).unwrap();

    let filter = ProjectFilter::parse(None, Some(&["secret".into()])).unwrap();
    let storage = ConfiguredStorage::open_with_options(
        srv_home.clone(),
        filter,
        Some(ProjectCreation {
            root: std::fs::canonicalize(&projects_dir).unwrap(),
        }),
    )
    .unwrap();
    let server = Server::start(Arc::new(storage));
    let cli_home = dir.path().join("cli-home");
    add_source(&cli_home, "studio", &server.url, &[]);

    // Unrelated client-only remote entry must not block creating a local project on the server.
    let created = ok(
        &cli_home,
        &["project", "add", "studio/clean", "--prefix", "CLEN"],
    );
    assert!(
        created.contains("created project `studio/clean`"),
        "{created}"
    );

    // 1. Move a shared Markdown store away: creation is refused with and without --force,
    // leaving registry and projects_dir unchanged, while known collisions still report specifically.
    std::fs::rename(&work_path, &work_moved).unwrap();
    let reg_before = std::fs::read_to_string(&cfg_path).unwrap();
    for extra in [&[][..], &["--force"][..]] {
        let mut args = vec!["project", "add", "studio/dup-wor", "--prefix", "WOR"];
        args.extend_from_slice(extra);
        let err = fail(&cli_home, &args);
        assert!(err.contains("cannot verify prefix uniqueness"), "{err}");
    }
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), reg_before);
    assert!(!projects_dir.join("dup-wor").exists());

    // Known collision against another readable store (`notes`) still reports specifically.
    let known_err = fail(
        &cli_home,
        &[
            "project",
            "add",
            "studio/dup-not",
            "--prefix",
            "NOT",
            "--force",
        ],
    );
    assert!(
        known_err.contains("already used by project `notes`"),
        "{known_err}"
    );
    assert!(!projects_dir.join("dup-not").exists());

    // After restoring `work`, same prefix hits the known collision and a free prefix succeeds.
    std::fs::rename(&work_moved, &work_path).unwrap();
    let collision_after = fail(
        &cli_home,
        &["project", "add", "studio/dup-wor", "--prefix", "WOR"],
    );
    assert!(
        collision_after.contains("already used by project `work`"),
        "{collision_after}"
    );
    ok(
        &cli_home,
        &["project", "add", "studio/after-md", "--prefix", "AFMD"],
    );

    // 2. Unreadable local-db project config blocks creation until restored.
    std::fs::rename(&notes_toml, &notes_toml_moved).unwrap();
    let reg_before_db = std::fs::read_to_string(&cfg_path).unwrap();
    let db_err = fail(
        &cli_home,
        &[
            "project",
            "add",
            "studio/after-db",
            "--prefix",
            "AFDB",
            "--force",
        ],
    );
    assert!(
        db_err.contains("cannot verify prefix uniqueness"),
        "{db_err}"
    );
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), reg_before_db);
    assert!(!projects_dir.join("after-db").exists());
    std::fs::rename(&notes_toml_moved, &notes_toml).unwrap();
    ok(
        &cli_home,
        &["project", "add", "studio/after-db", "--prefix", "AFDB"],
    );

    // 3. Unreadable hidden local project blocks creation with and without --force without
    // leaking its name, and retry works once restored.
    std::fs::rename(&secret_path, &secret_moved).unwrap();
    let reg_before_secret = std::fs::read_to_string(&cfg_path).unwrap();
    for extra in [&[][..], &["--force"][..]] {
        let mut args = vec!["project", "add", "studio/dup-sec", "--prefix", "SEC"];
        args.extend_from_slice(extra);
        let err = fail(&cli_home, &args);
        assert!(err.contains("cannot verify prefix uniqueness"), "{err}");
        assert!(
            !err.contains("secret"),
            "must not leak hidden project name: {err}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(&cfg_path).unwrap(),
        reg_before_secret
    );
    assert!(!projects_dir.join("dup-sec").exists());

    std::fs::rename(&secret_moved, &secret_path).unwrap();
    let hidden_collision = fail(
        &cli_home,
        &[
            "project",
            "add",
            "studio/dup-sec",
            "--prefix",
            "SEC",
            "--force",
        ],
    );
    assert!(
        hidden_collision.contains("already in use on this server"),
        "{hidden_collision}"
    );
    assert!(!hidden_collision.contains("secret"), "{hidden_collision}");
    ok(
        &cli_home,
        &["project", "add", "studio/after-sec", "--prefix", "AFSC"],
    );
}

#[test]
fn confined_project_names_cannot_escape_projects_dir() {
    let env = Env::new(ProjectFilter::default(), true);
    add_source(&env.cli_home(), "studio", &env.server.url, &[]);
    let srv_before = env.srv_config();

    for bad_id in [
        "",
        ".",
        "..",
        ".hidden",
        "..hidden",
        "a..b",
        "a/b",
        "../escape",
        "a\\b",
        "has space",
    ] {
        let (status, body) = env.server.request(
            "POST",
            "/projects",
            Some(&json!({
                "id": bad_id,
                "config_toml": sample_project_toml("safe", "SAFE"),
                "force": true,
            })),
        );
        assert_eq!(status, 400, "{bad_id}: {body}");
        assert_eq!(body["code"], "bad_request", "{bad_id}: {body}");
    }

    for bad_arg in [
        "studio/.hidden",
        "studio/a..b",
        "studio/../escape",
        "studio/a/b",
    ] {
        let err = fail(
            &env.cli_home(),
            &["project", "add", bad_arg, "--prefix", "BAD"],
        );
        assert!(err.contains("invalid project id"), "{bad_arg}: {err}");
    }

    assert_eq!(env.srv_config(), srv_before);
    assert!(env.new_dir_entries().is_empty());
    assert!(!env.dir.path().join("escape").exists());
}

#[test]
fn simultaneous_creation_keeps_winner_intact_and_leaves_no_loser_debris() {
    let env = Env::new(ProjectFilter::default(), true);

    // 1. Two clients race on the same project id.
    let barrier = Barrier::new(2);
    let results: Vec<(u16, Value)> = std::thread::scope(|scope| {
        let handles: Vec<_> = ["A", "B"]
            .into_iter()
            .map(|tag| {
                let server = &env.server;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    server.request(
                        "POST",
                        "/projects",
                        Some(&json!({
                            "id": "race-same",
                            "config_toml": sample_project_toml("race-same", &format!("RC{tag}")),
                            "force": false,
                        })),
                    )
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(
        results.iter().filter(|(s, _)| *s == 201).count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        results.iter().filter(|(s, _)| *s == 409).count(),
        1,
        "{results:?}"
    );
    assert!(env.projects_dir().join("race-same/project.toml").is_file());
    ok(
        &env.srv_home(),
        &["--project", "race-same", "add", "Winner lives"],
    );

    // 2. Two clients race with different ids but the same prefix.
    let barrier2 = Barrier::new(2);
    let prefix_results: Vec<(String, u16)> = std::thread::scope(|scope| {
        let handles: Vec<_> = ["race-p1", "race-p2"]
            .into_iter()
            .map(|id| {
                let server = &env.server;
                let barrier = &barrier2;
                scope.spawn(move || {
                    barrier.wait();
                    let (status, _) = server.request(
                        "POST",
                        "/projects",
                        Some(&json!({
                            "id": id,
                            "config_toml": sample_project_toml(id, "DUPP"),
                            "force": false,
                        })),
                    );
                    (id.to_string(), status)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(
        prefix_results.iter().filter(|(_, s)| *s == 201).count(),
        1,
        "{prefix_results:?}"
    );
    assert_eq!(
        prefix_results.iter().filter(|(_, s)| *s == 409).count(),
        1,
        "{prefix_results:?}"
    );
    let winner = prefix_results
        .iter()
        .find(|(_, s)| *s == 201)
        .unwrap()
        .0
        .clone();
    let loser = prefix_results
        .iter()
        .find(|(_, s)| *s == 409)
        .unwrap()
        .0
        .clone();
    assert!(
        env.projects_dir()
            .join(&winner)
            .join("project.toml")
            .is_file()
    );
    assert!(!env.projects_dir().join(&loser).exists());
}

#[cfg(unix)]
#[test]
fn failed_registry_save_cleans_up_created_dir_without_touching_others() {
    use std::os::unix::fs::PermissionsExt;

    let env = Env::new(ProjectFilter::default(), true);
    let keep = env.projects_dir().join("existing-unrelated");
    std::fs::create_dir(&keep).unwrap();
    std::fs::write(keep.join("note.txt"), "keep").unwrap();

    // Pre-create locks dir so lock acquisition works, then make srv_home read-only so atomic
    // temp-file write of config.toml fails.
    let locks_dir = env.srv_home().join("locks");
    std::fs::create_dir_all(&locks_dir).unwrap();
    std::fs::set_permissions(env.srv_home(), std::fs::Permissions::from_mode(0o555)).unwrap();

    let (status, body) = env.server.request(
        "POST",
        "/projects",
        Some(&json!({
            "id": "rolled-back",
            "config_toml": sample_project_toml("rolled-back", "ROLL"),
            "force": false,
        })),
    );
    std::fs::set_permissions(env.srv_home(), std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(status, 503, "{body}");
    assert!(!env.projects_dir().join("rolled-back").exists());
    assert_eq!(
        std::fs::read_to_string(keep.join("note.txt")).unwrap(),
        "keep"
    );
}

struct LegacyConfiguredStorage(ConfiguredStorage);

impl Storage for LegacyConfiguredStorage {
    fn checks_operations(&self) -> bool {
        self.0.checks_operations()
    }
    fn supports_transfer(&self) -> bool {
        self.0.supports_transfer()
    }
    fn health_check(&self) -> BoxFuture<'_, Result<(), StorageError>> {
        self.0.health_check()
    }
    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StorageError>> {
        self.0.list_projects()
    }
    fn create_project(
        &self,
        _id: String,
        _config_toml: String,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        Box::pin(async {
            Err(StorageError::Conflict(
                "no such project is served here, and this server serves projects configured on \
                 its own machine — create projects and change their configuration there"
                    .into(),
            ))
        })
    }
    fn get_project(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<Option<ProjectRecord>, StorageError>> {
        self.0.get_project(project_id)
    }
    fn save_project_config(
        &self,
        project_id: &str,
        config_toml: String,
        expected_version: Option<i64>,
    ) -> BoxFuture<'_, Result<ProjectRecord, StorageError>> {
        self.0
            .save_project_config(project_id, config_toml, expected_version)
    }
    fn allocate_key_number(
        &self,
        project_id: &str,
        prefix: &str,
    ) -> BoxFuture<'_, Result<u32, StorageError>> {
        self.0.allocate_key_number(project_id, prefix)
    }
    fn get_task(
        &self,
        project_id: &str,
        uid: cadet_core::TaskUid,
    ) -> BoxFuture<'_, Result<Option<cadet_core::Task>, StorageError>> {
        self.0.get_task(project_id, uid)
    }
    fn put_task(
        &self,
        project_id: &str,
        task: cadet_core::Task,
        expected: Option<cadet_core::Revision>,
        intent: WriteIntent,
    ) -> BoxFuture<'_, Result<(cadet_core::Revision, Written), StorageError>> {
        self.0.put_task(project_id, task, expected, intent)
    }
    fn delete_task(
        &self,
        project_id: &str,
        uid: cadet_core::TaskUid,
        expected: Option<cadet_core::Revision>,
        command: Option<cadet_core::TaskUid>,
    ) -> BoxFuture<'_, Result<Written, StorageError>> {
        self.0.delete_task(project_id, uid, expected, command)
    }
    fn scan(
        &self,
        project_id: &str,
        since: Option<&str>,
    ) -> BoxFuture<'_, Result<ScanResult, StorageError>> {
        self.0.scan(project_id, since)
    }
    fn unowned_task_uids(
        &self,
        project_id: &str,
    ) -> BoxFuture<'_, Result<Vec<cadet_core::TaskUid>, StorageError>> {
        self.0.unowned_task_uids(project_id)
    }
}

#[test]
fn old_clients_and_old_servers_remain_compatible() {
    // 1. Old client (no `force` field in POST JSON) against new opted-in configured server.
    let filter = ProjectFilter::parse(Some(&["work".into(), "team-*".into()]), None).unwrap();
    let env = Env::new(filter, true);

    let (status_ok, body_ok) = env.server.request(
        "POST",
        "/projects",
        Some(&json!({
            "id": "team-legacy",
            "config_toml": sample_project_toml("team-legacy", "TLEG"),
        })),
    );
    assert_eq!(status_ok, 201, "{body_ok}");
    assert!(body_ok.get("not_shared_reason").is_none(), "{body_ok}");

    let (status_refused, body_refused) = env.server.request(
        "POST",
        "/projects",
        Some(&json!({
            "id": "outside-legacy",
            "config_toml": sample_project_toml("outside-legacy", "OUTL"),
        })),
    );
    assert_eq!(status_refused, 409, "{body_refused}");
    assert_eq!(body_refused["code"], "conflict", "{body_refused}");
    assert!(!env.projects_dir().join("outside-legacy").exists());

    // 2. New client against simulated old configured server gets clear refusal.
    let old_dir = tempfile::tempdir().unwrap();
    let old_srv_home = old_dir.path().join("srv");
    add_local(&old_srv_home, "work", &old_dir.path().join("work"), "WOR");
    let old_storage = LegacyConfiguredStorage(ConfiguredStorage::open(old_srv_home, None).unwrap());
    let old_server = Server::start(Arc::new(old_storage));
    let cli_home = old_dir.path().join("cli");
    add_source(&cli_home, "legacy", &old_server.url, &[]);

    let err = fail(
        &cli_home,
        &[
            "project",
            "add",
            "legacy/newproj",
            "--prefix",
            "NEWP",
            "--force",
        ],
    );
    assert!(
        err.contains("create projects and change their configuration there"),
        "{err}"
    );

    // 3. New client creating via source against a standalone SQLite server works.
    let standalone = Server::start(Arc::new(SqliteStorage::open_in_memory(60).unwrap()));
    add_source(&cli_home, "solo", &standalone.url, &[]);
    let out = ok(
        &cli_home,
        &[
            "project",
            "add",
            "solo/fresh",
            "--prefix",
            "FRSH",
            "--name",
            "Fresh",
        ],
    );
    assert!(out.contains("created project `solo/fresh`"), "{out}");
    ok(
        &cli_home,
        &["--project", "solo/fresh", "add", "Standalone task"],
    );
    cadet(&cli_home)
        .args(["--project", "solo/fresh", "ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("FRSH-1"));
}
