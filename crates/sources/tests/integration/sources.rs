use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::get};
use cadet_registry::{CadetSource, Project, Registry};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::Storage;
use cadet_server::storage::sqlite::SqliteStorage;
use cadet_sources::{
    SourceError, check_source, find_project, forget_project, known_sources, open_cached,
    open_project, refresh_source, refresh_sources, remove_source, replace_source_token,
    save_source,
};
use cadet_store_sqlite::SqliteIndex;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use tokio::sync::oneshot;

const TOKEN: &str = "sources-test-token";
const QUIET: &dyn Fn(&str) = &|_| {};

struct Server {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    hold: Option<std::net::TcpListener>,
}

impl Server {
    fn start(router: Router) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = listener.try_clone().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (shutdown, stopped) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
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
        Self {
            addr,
            shutdown: Some(shutdown),
            thread: Some(thread),
            hold: Some(hold),
        }
    }

    // Stopping closes the server's own fd; the dup kept here holds the address bound while nothing accepts.
    fn into_silent_listener(mut self) -> std::net::TcpListener {
        let _ = self.shutdown.take().unwrap().send(());
        let _ = self.thread.take().unwrap().join();
        self.hold.take().unwrap()
    }

    fn listing(ids: &Arc<Mutex<Vec<&'static str>>>) -> Self {
        let ids = ids.clone();
        Self::start(Router::new().route(
            "/v1/projects",
            get(move || {
                let ids = ids.lock().unwrap().clone();
                let listed: Vec<_> = ids
                    .iter()
                    .map(|id| serde_json::json!({ "id": id, "config_toml": "", "config_version": 1, "change_seq": 1 }))
                    .collect();
                async move { Json(listed) }
            }),
        ))
    }

    fn cadet(ids: &[&str]) -> Self {
        let storage = SqliteStorage::open_in_memory(3600).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for id in ids {
            let config = format!(
                "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"ABC\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
            );
            rt.block_on(storage.create_project(id.to_string(), config))
                .unwrap();
        }
        Self::start(build_router(AppState::new(
            Arc::new(storage),
            TOKEN.into(),
            1 << 20,
        )))
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn source(url: &str) -> CadetSource {
    CadetSource {
        url: url.into(),
        projects: None,
        exclude: Vec::new(),
        token_env: None,
        renames: Default::default(),
    }
}

fn registry(home: &Path) -> Registry {
    Registry::load_from(home.to_path_buf()).unwrap()
}

fn add(reg: &mut Registry, name: &str, url: &str, now_ms: i64) {
    let checked = check_source(reg, name, source(url), Some(TOKEN.into()), false, QUIET).unwrap();
    save_source(reg, &checked, now_ms).unwrap();
}

fn known(reg: &Registry) -> Vec<(String, bool)> {
    known_sources(reg)
        .unwrap()
        .into_iter()
        .flat_map(|source| source.projects)
        .map(|known| (known.project.id, known.listed))
        .collect()
}

fn ids(ids: &[(&str, bool)]) -> Vec<(String, bool)> {
    ids.iter()
        .map(|(id, listed)| (id.to_string(), *listed))
        .collect()
}

#[test]
fn what_is_known_is_read_without_asking_the_source() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = registry(home.path());
    let server = Server::cadet(&["fleet", "notes"]);
    add(&mut reg, "studio", &server.url(), 1_000);

    let project = find_project(&reg, "studio/fleet", 0, QUIET)
        .unwrap()
        .unwrap();
    let lock = reg.lock_tasks(&project, |_| {}).unwrap();
    let opened = open_project(&reg, &project, &lock, None).unwrap();
    opened.app.reconcile(2_000).unwrap();
    drop((opened, lock));

    // A listener that never accepts would hang any request made from here on.
    let silent = server.into_silent_listener();
    silent.set_nonblocking(true).unwrap();

    let reg = registry(home.path());
    let sources = known_sources(&reg).unwrap();
    assert_eq!(sources[0].name, "studio");
    assert_eq!(sources[0].synced_ms, Some(1_000));
    let projects: Vec<_> = sources[0]
        .projects
        .iter()
        .map(|p| (p.project.id.as_str(), p.synced_ms))
        .collect();
    assert_eq!(
        projects,
        [("studio/fleet", Some(2_000)), ("studio/notes", None)]
    );
    assert!(
        find_project(&reg, "studio/notes", 0, QUIET)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        silent.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn cached_tasks_open_without_a_token_the_project_lock_or_the_source() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = registry(home.path());
    let server = Server::cadet(&["fleet"]);
    add(&mut reg, "studio", &server.url(), 1_000);
    let project = find_project(&reg, "studio/fleet", 0, QUIET)
        .unwrap()
        .unwrap();
    assert!(open_cached(&reg, &project).unwrap().is_none());

    let lock = reg.lock_tasks(&project, |_| {}).unwrap();
    let opened = open_project(&reg, &project, &lock, None).unwrap();
    opened.app.reconcile(2_000).unwrap();
    let added = opened.app.add("kept for later").unwrap();
    drop(server);
    std::fs::remove_file(home.path().join("credentials.toml")).unwrap();

    let cached = open_cached(&reg, &project).unwrap().unwrap();
    let list = cached.cached_list().unwrap();
    assert_eq!(list.config.name, "fleet");
    assert_eq!(list.synced_ms, Some(2_000));
    assert_eq!(list.tasks[0].title, "kept for later");
    assert!(list.eligibility[added.uid.as_str()].is_eligible);
    assert_eq!(
        cached.cached_detail(&added.uid).unwrap().task.key,
        added.key
    );

    let moved = Project {
        url: Some("http://127.0.0.1:1".into()),
        ..project.clone()
    };
    assert!(open_cached(&reg, &moved).unwrap().is_none());
    assert!(open_cached(&reg, &project).unwrap().is_some());
}

#[test]
fn failures_are_told_apart() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = registry(home.path());
    let good = Server::cadet(&["fleet"]);
    let web = Server::start(Router::new());
    let broken = Server::start(Router::new().route(
        "/v1/projects",
        get(|| async { StatusCode::INTERNAL_SERVER_ERROR.into_response() }),
    ));
    let gone_url = "http://127.0.0.1:2";
    for name in ["good", "rejects"] {
        add(&mut reg, name, &good.url(), 1);
    }
    let config = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "{config}\n[sources.odd]\ntype = \"todoist\"\n\n[sources.web]\ntype = \"cadet\"\nurl = \"{}\"\n\n[sources.broken]\ntype = \"cadet\"\nurl = \"{}\"\n\n[sources.gone]\ntype = \"cadet\"\nurl = \"{gone_url}\"\n\n[sources.untold]\ntype = \"cadet\"\nurl = \"http://127.0.0.1:1\"\n",
            web.url(),
            broken.url()
        ),
    )
    .unwrap();
    let mut credentials = format!(
        "[sources.good]\nurl = \"{0}\"\ntoken = \"{TOKEN}\"\n\n[sources.rejects]\nurl = \"{0}\"\ntoken = \"wrong-token\"\n",
        good.url()
    );
    for url in [&web.url(), &broken.url(), gone_url] {
        credentials.push_str(&format!("\n[servers.\"{url}\"]\ntoken = \"{TOKEN}\"\n"));
    }
    std::fs::write(home.path().join("credentials.toml"), credentials).unwrap();

    let reg = registry(home.path());
    let answers = refresh_sources(&reg, 2, QUIET);
    let of = |name: &str| {
        answers
            .iter()
            .find(|(source, _)| source == name)
            .map(|(_, answer)| answer.clone())
            .unwrap()
    };
    assert!(of("good").is_ok());
    assert!(matches!(of("rejects"), Err(SourceError::TokenRejected(_))));
    assert!(matches!(of("odd"), Err(SourceError::Config(_))));
    assert!(matches!(of("untold"), Err(SourceError::NoToken(_))));
    assert!(matches!(of("gone"), Err(SourceError::Unreachable(_))));
    assert!(matches!(of("web"), Err(SourceError::Failed(_))));
    assert!(matches!(of("broken"), Err(SourceError::Failed(_))));
    for (_, answer) in &answers {
        if let Err(err) = answer {
            let err = err.to_string();
            assert!(
                !err.contains("wrong-token") && !err.contains(TOKEN),
                "{err}"
            );
        }
    }
}

#[test]
fn a_project_the_source_stops_listing_is_kept_until_forgotten() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = registry(home.path());
    let served = Arc::new(Mutex::new(vec!["fleet", "notes"]));
    let server = Server::listing(&served);
    add(&mut reg, "studio", &server.url(), 1);
    let refused = forget_project(&mut reg, "studio/notes", |_, _| {}).unwrap_err();
    assert!(refused.to_string().contains("serves `notes`"), "{refused}");
    assert!(refused.to_string().contains("cadet source ls"), "{refused}");

    *served.lock().unwrap() = vec!["fleet"];
    refresh_source(&reg, "studio", 2, QUIET).unwrap();
    assert_eq!(
        known(&reg),
        ids(&[("studio/fleet", true), ("studio/notes", false)])
    );

    reg.update(|reg| {
        reg.default = Some("studio/notes".into());
        Ok(())
    })
    .unwrap();
    forget_project(&mut reg, "studio/notes", |_, _| {}).unwrap();
    assert_eq!(known(&reg), ids(&[("studio/fleet", true)]));
    assert_eq!(registry(home.path()).default, None);
}

#[test]
fn an_unseen_project_is_looked_for_once_the_source_may_have_it() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = registry(home.path());
    let served = Arc::new(Mutex::new(vec!["fleet"]));
    let server = Server::listing(&served);
    add(&mut reg, "studio", &server.url(), 1);

    let err = find_project(&reg, "studio/new", 2, QUIET).unwrap_err();
    assert!(matches!(err, SourceError::NotServed(_)));
    assert!(err.to_string().contains("it serves: studio/fleet"), "{err}");

    served.lock().unwrap().push("new");
    let found = find_project(&reg, "studio/new", 3, QUIET).unwrap();
    assert_eq!(found.unwrap().id, "studio/new");
    assert!(
        find_project(&reg, "nowhere/new", 3, QUIET)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_source_that_fails_its_check_is_not_saved() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry(home.path());
    let server = Server::cadet(&["fleet"]);
    let check = |url: &str, token: &str| {
        check_source(
            &reg,
            "studio",
            source(url),
            Some(token.into()),
            false,
            QUIET,
        )
        .err()
        .unwrap()
    };
    assert!(matches!(
        check(&server.url(), "wrong"),
        SourceError::TokenRejected(_)
    ));
    assert!(matches!(check("nonsense", TOKEN), SourceError::Config(_)));
    assert!(matches!(
        check("http://127.0.0.1:1", TOKEN),
        SourceError::Unreachable(_)
    ));
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn a_stored_token_does_not_follow_a_source_to_another_address() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = registry(home.path());
    let first = Server::cadet(&["fleet"]);
    let second = Server::cadet(&["other"]);
    add(&mut reg, "studio", &first.url(), 1);

    let err = check_source(&reg, "studio", source(&second.url()), None, true, QUIET)
        .err()
        .unwrap();
    assert!(matches!(err, SourceError::NoToken(_)), "{err}");

    let path = home.path().join("config.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, config.replace(&first.url(), &second.url())).unwrap();
    let mut reg = registry(home.path());
    let err = refresh_source(&reg, "studio", 2, QUIET).unwrap_err();
    assert!(
        err.to_string().contains("cadet source token studio"),
        "{err}"
    );
    assert_eq!(known(&reg), ids(&[]));

    replace_source_token(&mut reg, "studio", TOKEN.into(), 3, QUIET).unwrap();
    assert_eq!(known(&reg), ids(&[("studio/other", true)]));
}

#[test]
fn removing_a_source_clears_everything_kept_for_it_and_nothing_else() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = registry(home.path());
    let server = Server::cadet(&["fleet"]);
    add(&mut reg, "studio", &server.url(), 1);
    add(&mut reg, "other", &server.url(), 1);
    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    for id in ["studio/fleet", "studio/earlier", "other/fleet", "local"] {
        index.bind_source(id, "remote:x", None).unwrap();
        index.cache_project_config(id, "cached").unwrap();
    }
    remove_source(&mut reg, "studio", |_, _| {}).unwrap();

    let config = |id: &str| index.cached_project_config(id).unwrap().is_some();
    assert!(!config("studio/fleet") && !config("studio/earlier"));
    assert!(config("other/fleet") && config("local"));
    assert_eq!(known(&registry(home.path())), ids(&[("other/fleet", true)]));
    let credentials = std::fs::read_to_string(home.path().join("credentials.toml")).unwrap();
    assert!(
        credentials.trim_start().starts_with("[sources.other]"),
        "{}",
        credentials.lines().next().unwrap_or_default()
    );
    assert!(remove_source(&mut reg, "studio", |_, _| {}).is_err());
}

#[test]
fn a_local_project_hides_the_source_project_of_the_same_id() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = registry(home.path());
    let server = Server::cadet(&["fleet", "notes"]);
    add(&mut reg, "studio", &server.url(), 1);
    let path = home.path().join("config.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!("{config}\n[projects.\"studio/fleet\"]\npath = \"/tmp/x\"\n"),
    )
    .unwrap();
    let reg = registry(home.path());
    assert_eq!(known(&reg), ids(&[("studio/notes", true)]));
    assert_eq!(known_sources(&reg).unwrap()[0].hidden, ["studio/fleet"]);
    let found = find_project(&reg, "studio/fleet", 1, QUIET)
        .unwrap()
        .unwrap();
    assert_eq!(found.source, None);
}

#[test]
fn a_warning_about_the_connection_comes_before_the_token_is_sent() {
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let asked = events.clone();
    let server = Server::start(Router::new().route(
        "/v1/projects",
        get(move || {
            asked.lock().unwrap().push("asked".into());
            async { Json(serde_json::json!([])) }
        }),
    ));
    let url = format!("http://0.0.0.0:{}", server.addr.port());
    let warn = |warning: &str| {
        assert!(warning.contains("plain HTTP"), "{warning}");
        events.lock().unwrap().push("warned".into());
    };
    let home = tempfile::tempdir().unwrap();
    let mut reg = registry(home.path());
    let in_order = |what: &str| {
        let seen = std::mem::take(&mut *events.lock().unwrap());
        assert_eq!(seen, ["warned", "asked"], "{what}");
    };

    let checked = check_source(
        &reg,
        "studio",
        source(&url),
        Some(TOKEN.into()),
        false,
        &warn,
    )
    .unwrap();
    in_order("check_source");
    save_source(&mut reg, &checked, 1).unwrap();
    refresh_source(&reg, "studio", 2, &warn).unwrap();
    in_order("refresh_source");
    assert!(refresh_sources(&reg, 2, &warn)[0].1.is_ok());
    in_order("refresh_sources");
    assert!(find_project(&reg, "studio/new", 2, &warn).is_err());
    in_order("find_project");
    replace_source_token(&mut reg, "studio", TOKEN.into(), 3, &warn).unwrap();
    in_order("replace_source_token");
}

fn config_tmp(home: &Path) -> std::path::PathBuf {
    home.join(format!(".config.toml.tmp.{}", std::process::id()))
}

#[test]
fn a_removal_that_fails_at_any_step_can_be_run_again() {
    type Break = fn(&Path);
    type Repair = fn(&Path);
    let steps: [(&str, Break, Repair); 3] = [
        (
            "cached tasks",
            |home| {
                let db = rusqlite::Connection::open(home.join("index.db")).unwrap();
                db.execute_batch(
                    "CREATE TRIGGER stuck BEFORE DELETE ON project_configs
                     WHEN OLD.project = 'studio/notes'
                     BEGIN SELECT RAISE(ABORT, 'stuck'); END;",
                )
                .unwrap();
            },
            |home| {
                let db = rusqlite::Connection::open(home.join("index.db")).unwrap();
                db.execute_batch("DROP TRIGGER stuck;").unwrap();
            },
        ),
        (
            "token",
            |home| {
                let path = home.join("credentials.toml");
                std::fs::rename(&path, home.join("aside")).unwrap();
                std::fs::write(path, "not toml").unwrap();
            },
            |home| {
                std::fs::rename(home.join("aside"), home.join("credentials.toml")).unwrap();
            },
        ),
        (
            "config",
            |home| std::fs::create_dir(config_tmp(home)).unwrap(),
            |home| std::fs::remove_dir(config_tmp(home)).unwrap(),
        ),
    ];
    for (step, break_it, repair) in steps {
        let home = tempfile::tempdir().unwrap();
        let mut reg = registry(home.path());
        let server = Server::cadet(&["fleet", "notes"]);
        add(&mut reg, "studio", &server.url(), 1);
        for id in ["studio/fleet", "studio/notes"] {
            let index = SqliteIndex::open(&reg.index_path()).unwrap();
            index.bind_source(id, "remote:x", None).unwrap();
            index.cache_project_config(id, "cached").unwrap();
        }

        break_it(home.path());
        assert!(
            remove_source(&mut reg, "studio", |_, _| {}).is_err(),
            "{step}"
        );
        assert!(registry(home.path()).has_source("studio"), "{step}");

        repair(home.path());
        let mut reg = registry(home.path());
        remove_source(&mut reg, "studio", |_, _| {}).unwrap();
        assert!(!registry(home.path()).has_source("studio"), "{step}");
        let index = SqliteIndex::open(&reg.index_path()).unwrap();
        assert_eq!(
            index.source_project_ids("studio").unwrap(),
            Vec::<String>::new(),
            "{step}"
        );
        assert_eq!(
            index.cached_project_config("studio/notes").unwrap(),
            None,
            "{step}"
        );
        let credentials = std::fs::read_to_string(home.path().join("credentials.toml")).unwrap();
        assert_eq!(credentials, "", "{step}");
    }
}

#[test]
fn a_new_token_is_sent_nowhere_after_its_source_changed() {
    let home = tempfile::tempdir().unwrap();
    let mut seen = registry(home.path());
    let asked = Arc::new(Mutex::new(0));
    let counting = || {
        let count = asked.clone();
        Server::start(Router::new().fallback(move || {
            *count.lock().unwrap() += 1;
            async { Json(serde_json::json!([])) }
        }))
    };
    let (old, new) = (counting(), counting());
    add(&mut seen, "studio", &old.url(), 1);
    let config = home.path().join("config.toml");
    let before = std::fs::read_to_string(&config).unwrap();
    let credentials = || std::fs::read_to_string(home.path().join("credentials.toml")).unwrap();
    let stored = credentials();

    *asked.lock().unwrap() = 0;
    let moved = before.replace(&old.url(), &new.url());
    let variable = format!("{before}token_env = \"MINE\"\n");
    for (now, told) in [
        (
            moved.as_str(),
            format!("moved from {} to {}", old.url(), new.url()),
        ),
        (&variable, "`token_env` of source `studio` changed".into()),
        ("", "unknown source `studio`".into()),
    ] {
        std::fs::write(&config, now).unwrap();
        let err = replace_source_token(&mut seen.clone(), "studio", TOKEN.into(), 2, QUIET)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&told), "{err}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), now);
        assert_eq!(credentials(), stored);
    }
    assert_eq!(*asked.lock().unwrap(), 0);
}

#[test]
fn a_source_that_moves_while_its_new_token_is_checked_keeps_the_new_address() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config.toml");
    let moved = "[sources.studio]\ntype = \"cadet\"\nurl = \"https://elsewhere.example\"\n";
    let written = config.clone();
    let server = Server::start(Router::new().fallback(move || {
        std::fs::write(&written, moved).unwrap();
        async { Json(serde_json::json!([])) }
    }));
    let before = moved.replace("https://elsewhere.example", &server.url());
    std::fs::write(&config, before).unwrap();
    let err = replace_source_token(&mut registry(home.path()), "studio", TOKEN.into(), 1, QUIET)
        .unwrap_err();
    assert!(
        err.to_string().contains("to https://elsewhere.example"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), moved);
    assert!(!home.path().join("credentials.toml").exists());
}
