use cadet_server::config::{Selection, Source, resolve_bind, select_source, startup_warnings};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const PROJECT: &str = "[project]\nid = \"notes\"\nname = \"Notes\"\nprefix = \"NOT\"\n\n\
                       [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n";

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for dir in ["home", "cwd", "notes"] {
            std::fs::create_dir(machine.path(dir)).unwrap();
        }
        std::fs::write(machine.path("notes/project.toml"), PROJECT).unwrap();
        machine
    }

    fn with_project() -> Self {
        let machine = Self::new();
        machine.register("home");
        machine
    }

    fn register(&self, home: &str) {
        std::fs::write(
            self.path(home).join("config.toml"),
            format!(
                "[projects.notes]\nbackend = \"markdown\"\npath = \"{}\"\n",
                self.path("notes").display()
            ),
        )
        .unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cadet-server"));
        command
            .env_clear()
            .env("CADET_HOME", self.path("home"))
            .env("CADET_SERVER_TOKEN", "startup-test-token")
            .env("NO_COLOR", "1")
            .env("PORT", "0")
            .current_dir(self.path("cwd"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn started(&self, args: &[&str], env: &[(&str, &Path)]) -> String {
        let mut child = ChildGuard(
            self.command()
                .args(args)
                .envs(env.iter().copied())
                .spawn()
                .unwrap(),
        );
        let log = log_until_listening(&mut child.0);
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        log
    }

    fn rejected(&self, args: &[&str]) -> String {
        let out = self.command().args(args).output().unwrap();
        assert!(!out.status.success());
        String::from_utf8(out.stderr).unwrap()
    }
}

fn log_until_listening(child: &mut Child) -> String {
    let mut log = String::new();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    while lines.read_line(&mut log).unwrap() > 0 {
        if log.contains("listening") {
            return log;
        }
    }
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut log)
        .unwrap();
    panic!("the server stopped before listening: {log}");
}

fn listening_address(log: &str) -> std::net::SocketAddr {
    let addr = log
        .lines()
        .find(|line| line.contains("cadet-server listening"))
        .and_then(|line| {
            line.split_whitespace()
                .find_map(|token| token.strip_prefix("bind="))
        })
        .unwrap_or_else(|| panic!("missing bind address in log: {log}"))
        .parse::<std::net::SocketAddr>()
        .unwrap_or_else(|err| panic!("invalid bind address in log ({err}): {log}"));
    assert_ne!(addr.port(), 0, "expected bound port in log: {log}");
    addr
}

#[test]
fn a_fresh_installation_serves_configured_projects_on_loopback() {
    let machine = Machine::with_project();
    let log = machine.started(&[], &[]);
    assert!(log.contains("serving configured projects"), "{log}");
    assert!(log.contains("projects=\"notes\""), "{log}");
    assert!(log.contains("bind=127.0.0.1:"), "{log}");
    assert!(!machine.path("cwd/cadet.db").exists());
}

#[test]
fn an_implicit_database_from_an_earlier_version_keeps_being_served() {
    let machine = Machine::with_project();
    machine.started(&["--db", "cadet.db"], &[]);

    let log = machine.started(&[], &[]);
    assert!(log.contains("serving the standalone database"), "{log}");
    assert!(log.contains("--config"), "{log}");
    assert!(log.contains("bind=0.0.0.0:"), "{log}");

    let config = machine.path("server.toml");
    std::fs::write(&config, "cadet_config = \"home/config.toml\"\n").unwrap();
    let log = machine.started(&["--config", config.to_str().unwrap()], &[]);
    assert!(log.contains("serving configured projects"), "{log}");
    let log = machine.started(&[], &[("CADET_SERVER_CONFIG", &config)]);
    assert!(log.contains("serving configured projects"), "{log}");
}

#[test]
fn a_named_database_is_served_standalone_whatever_is_configured() {
    let machine = Machine::with_project();
    let db = machine.path("named.db");
    for log in [
        machine.started(&["--db", db.to_str().unwrap()], &[]),
        machine.started(&[], &[("CADET_SERVER_DB", &db)]),
    ] {
        assert!(log.contains("serving a standalone database"), "{log}");
        assert!(log.contains("bind=0.0.0.0:"), "{log}");
    }
    assert!(db.exists());
}

#[test]
fn a_selection_that_cannot_be_honoured_stops_the_server() {
    let machine = Machine::with_project();
    let config = machine.path("server.toml");
    let config = config.to_str().unwrap();
    for (contents, message) in [
        ("project = [\"notes\"]", "unknown key `project`"),
        ("projects = []", "non-empty list"),
        ("projects = \"notes\"", "non-empty list"),
        ("projects = [\"notes\", 3]", "non-empty list"),
        ("projects = [\"nots\"]", "no such project"),
        ("cadet_config = 3", "must be a string"),
        ("cadet_config = \"notes/project.toml\"", "config.toml"),
        ("cadet_config = \"elsewhere/config.toml\"", "could not read"),
        ("projects = [", "server.toml"),
    ] {
        std::fs::write(config, contents).unwrap();
        let error = machine.rejected(&["--config", config]);
        assert!(error.contains(message), "{contents}: {error}");
    }
    assert!(
        machine
            .rejected(&["--config", "absent.toml"])
            .contains("absent.toml")
    );
    let both = machine.rejected(&["--config", config, "--db", "x.db"]);
    assert!(both.contains("set only one"), "{both}");
}

#[test]
fn a_machine_without_projects_is_told_how_to_start() {
    let machine = Machine::new();
    let error = machine.rejected(&[]);
    assert!(error.contains("cadet project add"), "{error}");
    assert!(error.contains("--db"), "{error}");
    std::fs::write(machine.path("home/config.toml"), "").unwrap();
    let error = machine.rejected(&[]);
    assert!(error.contains("no local project to serve"), "{error}");
}

#[test]
fn the_default_server_config_is_read_from_the_cadet_home() {
    let machine = Machine::with_project();
    std::fs::write(machine.path("home/server.toml"), "projects = [\"absent\"]").unwrap();
    assert!(machine.rejected(&[]).contains("cannot serve `absent`"));
    std::fs::write(machine.path("home/server.toml"), "projects = [\"notes\"]").unwrap();
    assert!(machine.started(&[], &[]).contains("projects=\"notes\""));
}

#[test]
fn a_server_config_can_select_another_cadet_home() {
    let machine = Machine::new();
    std::fs::create_dir(machine.path("other")).unwrap();
    machine.register("other");
    let config = machine.path("server.toml");
    for target in ["other/config.toml", "other"] {
        std::fs::write(&config, format!("cadet_config = \"{target}\"")).unwrap();
        let selection = Selection::load(Some(&config), machine.path("home")).unwrap();
        assert_eq!(selection.home, machine.path("other"));
        assert_eq!(selection.filter.projects, None);
        assert!(selection.filter.exclude.is_empty());
    }
    let log = machine.started(&["--config", config.to_str().unwrap()], &[]);
    assert!(log.contains("projects=\"notes\""), "{log}");
}

#[test]
fn an_explicit_choice_outranks_the_legacy_database() {
    let db = || Some(PathBuf::from("named.db"));
    let config = || Some(PathBuf::from("server.toml"));
    let configured = |server_config| Source::Configured { server_config };
    for legacy in [true, false] {
        assert_eq!(
            select_source(db(), None, || Ok(legacy)).unwrap(),
            Source::Standalone {
                db: "named.db".into()
            }
        );
        assert_eq!(
            select_source(None, config(), || Ok(legacy)).unwrap(),
            configured(config())
        );
        assert!(select_source(db(), config(), || Ok(legacy)).is_err());
    }
    assert_eq!(
        select_source(None, None, || Ok(true)).unwrap(),
        Source::LegacyStandalone {
            db: "cadet.db".into()
        }
    );
    assert_eq!(
        select_source(None, None, || Ok(false)).unwrap(),
        configured(None)
    );
}

#[test]
fn a_port_alone_does_not_widen_the_default_address() {
    let bind = |arg, port| resolve_bind(arg, port, "127.0.0.1").unwrap().to_string();
    assert_eq!(bind(None, None), "127.0.0.1:8080");
    assert_eq!(bind(None, Some("9000")), "127.0.0.1:9000");
    assert_eq!(bind(Some("0.0.0.0:7000"), Some("9000")), "0.0.0.0:7000");
}

#[cfg(unix)]
#[test]
fn only_an_implicit_choice_looks_for_the_legacy_database() {
    let machine = Machine::with_project();
    std::os::unix::fs::symlink("cadet.db", machine.path("cwd/cadet.db")).unwrap();
    for flag in ["--help", "--version"] {
        let out = machine.command().arg(flag).output().unwrap();
        assert!(out.status.success(), "{flag}: {out:?}");
    }
    let db = machine.path("named.db");
    machine.started(&["--db", db.to_str().unwrap()], &[]);
    let config = machine.path("server.toml");
    std::fs::write(&config, "projects = [\"notes\"]\ncadet_config = \"home\"\n").unwrap();
    machine.started(&["--config", config.to_str().unwrap()], &[]);
    assert!(
        machine
            .rejected(&[])
            .contains("could not check for cadet.db")
    );
}

#[test]
fn projects_of_a_source_are_not_served_onward() {
    let machine = Machine::with_project();
    let config = machine.path("home/config.toml");
    let local = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "default = \"studio/fleet\"\n{local}\n[sources.studio]\ntype = \"cadet\"\nurl = \"http://127.0.0.1:1\"\nprojects = [\"fleet\"]\n\n[sources.later]\ntype = \"unheard-of\"\n"
        ),
    )
    .unwrap();
    let log = machine.started(&[], &[]);
    assert!(log.contains("projects=\"notes\""), "{log}");

    let server = machine.path("server.toml");
    std::fs::write(
        &server,
        "cadet_config = \"home/config.toml\"\nprojects = [\"studio/fleet\"]\n",
    )
    .unwrap();
    let refused = machine.rejected(&["--config", server.to_str().unwrap()]);
    assert!(refused.contains("studio/fleet"), "{refused}");
}

#[cfg(unix)]
#[test]
fn a_server_whose_launch_directory_was_removed_still_records_writes() {
    use std::io::Write;
    let machine = Machine::with_project();
    let mut child = ChildGuard(
        machine
            .command()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .spawn()
            .unwrap(),
    );
    let address = listening_address(&log_until_listening(&mut child.0));
    std::fs::remove_dir(machine.path("cwd")).unwrap();
    let send = |method: &str, path: &str, body: &str| {
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        write!(
            stream,
            "{method} /v1/projects/notes/{path} HTTP/1.1\r\nHost: {address}\r\n\
             Authorization: Bearer startup-test-token\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    let head = machine.path("home/repos/notes.git/refs/heads/main");
    let mut heads = Vec::new();
    for number in 1..=2 {
        let uid = format!("01J0000000000000000000000{number}");
        let body = format!(
            r#"{{"task":{{"uid":"{uid}","key":"NOT-{number}","title":"new","state":"todo","created":"2026-01-01T00:00:00Z","updated":"2026-01-01T00:00:00Z","due":null,"priority":"normal","tags":[],"renumbered_from":null,"possible_duplicate_of":null,"depends_on":[],"fields":{{}},"body":""}},"expected_revision":null}}"#
        );
        send("POST", "next-key", r#"{"prefix":"NOT"}"#);
        let answer = send("PUT", &format!("tasks/{uid}"), &body);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(!answer.contains("x-cadet-unrecorded"), "{answer}");
        heads.push(std::fs::read_to_string(&head).unwrap());
    }
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    assert_ne!(heads[0], heads[1], "the second write is not in the history");
}

#[test]
fn wildcards_and_exclusions_in_server_config_control_startup() {
    let machine = Machine::new();
    for (id, prefix) in [
        ("team-a", "TA"),
        ("team-b", "TB"),
        ("private-x", "PX"),
        ("other", "OT"),
    ] {
        let dir = machine.path(id);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("project.toml"),
            format!(
                "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n\
                 [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
            ),
        )
        .unwrap();
    }
    let reg_toml = ["team-a", "team-b", "private-x", "other"]
        .iter()
        .map(|id| {
            format!(
                "[projects.{id}]\nbackend = \"markdown\"\npath = \"{}\"\n",
                machine.path(id).display()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(machine.path("home/config.toml"), reg_toml).unwrap();

    let server = machine.path("server.toml");
    std::fs::write(
        &server,
        "projects = [\"*\"]\nexclude = [\"private-*\", \"other\"]\n",
    )
    .unwrap();
    let log = machine.started(&["--config", server.to_str().unwrap()], &[]);
    assert!(log.contains("projects=\"team-a, team-b\""), "{log}");

    std::fs::write(&server, "projects = [\"future-*\"]\n").unwrap();
    let log = machine.started(&["--config", server.to_str().unwrap()], &[]);
    assert!(log.contains("future-*"), "{log}");
    assert!(log.contains("cadet-server listening"), "{log}");

    std::fs::write(
        &server,
        "projects = [\"team-a\"]\nexclude = [\"team-a\", \"typo\", \"ghost-*\"]\n",
    )
    .unwrap();
    let log = machine.started(&["--config", server.to_str().unwrap()], &[]);
    assert!(
        log.contains("project in `projects` is excluded by `exclude`"),
        "{log}"
    );
    assert!(log.contains("typo"), "{log}");
    assert!(log.contains("ghost-*"), "{log}");
    assert!(log.contains("cadet-server listening"), "{log}");

    std::fs::write(&server, "projects = [\"team-*\", \"missing\"]\n").unwrap();
    let err = machine.rejected(&["--config", server.to_str().unwrap()]);
    assert!(err.contains("cannot serve `missing`"), "{err}");

    for (contents, entry) in [
        ("projects = [\"bad/pat\"]\n", "bad/pat"),
        ("exclude = [\"bad?pat\"]\n", "bad?pat"),
    ] {
        std::fs::write(&server, contents).unwrap();
        let err = machine.rejected(&["--config", server.to_str().unwrap()]);
        assert!(err.contains("server.toml"), "{err}");
        assert!(err.contains(entry), "{err}");
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(unix)]
fn send_sigterm(pid: u32) {
    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "kill -TERM {pid} failed: {status}");
}

#[cfg(unix)]
fn wait_for_exit(child: &mut Child, limit: std::time::Duration) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("cadet-server did not exit within {limit:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn get_healthz(addr: std::net::SocketAddr) -> String {
    use std::io::Write;
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    write!(
        stream,
        "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[cfg(unix)]
#[test]
fn sigterm_stops_within_grace_with_a_half_sent_request_open() {
    use std::io::Write;
    use std::time::{Duration, Instant};

    let machine = Machine::new();
    let db = machine.path("shutdown.db");
    let mut child = ChildGuard(
        machine
            .command()
            .args(["--db", db.to_str().unwrap(), "--bind", "127.0.0.1:0"])
            .spawn()
            .unwrap(),
    );

    let mut lines = BufReader::new(child.0.stdout.take().unwrap());
    let mut log = String::new();
    let mut listening = false;
    while lines.read_line(&mut log).unwrap() > 0 {
        if log.contains("cadet-server listening") {
            listening = true;
            break;
        }
    }
    if !listening {
        child
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        panic!("the server stopped before listening: {log}");
    }
    let addr = listening_address(&log);
    let collector = std::thread::spawn(move || {
        let mut rest = String::new();
        let _ = lines.read_to_string(&mut rest);
        rest
    });

    let mut stalled = std::net::TcpStream::connect(addr).unwrap();
    stalled.write_all(b"GET /healthz HTTP/1.1\r\n").unwrap();
    let health = get_healthz(addr);
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");

    let started = Instant::now();
    send_sigterm(child.0.id());
    let status = wait_for_exit(&mut child.0, Duration::from_secs(10));
    let elapsed = started.elapsed();
    drop(stalled);

    let tail = collector.join().unwrap();
    let full_log = format!("{log}{tail}");
    assert!(status.success(), "exit={status}, log:\n{full_log}");
    assert!(
        elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(9),
        "expected shutdown around the 5s grace period, took {elapsed:?}\n{full_log}"
    );
    assert!(
        full_log.contains("shutdown grace period elapsed"),
        "expected grace-period warning in log:\n{full_log}"
    );
}

#[cfg(unix)]
#[test]
fn sigterm_exits_promptly_after_normal_request_completes() {
    use std::time::{Duration, Instant};

    let machine = Machine::new();
    let db = machine.path("graceful.db");
    let mut child = ChildGuard(
        machine
            .command()
            .args(["--db", db.to_str().unwrap(), "--bind", "127.0.0.1:0"])
            .spawn()
            .unwrap(),
    );
    let addr = listening_address(&log_until_listening(&mut child.0));

    let response = get_healthz(addr);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    let started = Instant::now();
    send_sigterm(child.0.id());
    let status = wait_for_exit(&mut child.0, Duration::from_secs(4));
    let elapsed = started.elapsed();
    assert!(status.success(), "exit={status}");
    assert!(
        elapsed < Duration::from_secs(3),
        "idle shutdown took too long: {elapsed:?}"
    );
}

#[cfg(unix)]
#[test]
fn three_hundred_half_open_connections_do_not_block_healthz() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    use std::io::Write;
    use std::time::Duration;

    let current = getrlimit(Resource::Nofile);
    if current.maximum.is_some_and(|max| max < 512) {
        return;
    }
    if current.current.is_some_and(|soft| soft < 512) {
        let desired = current.maximum.map_or(1024, |max| 1024u64.min(max));
        if setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(desired),
                maximum: current.maximum,
            },
        )
        .is_err()
        {
            return;
        }
    }

    let machine = Machine::new();
    let db = machine.path("half-open.db");
    let mut cmd = Command::new("/bin/sh");
    cmd.env_clear()
        .env("CADET_HOME", machine.path("home"))
        .env("CADET_SERVER_TOKEN", "startup-test-token")
        .env("NO_COLOR", "1")
        .current_dir(machine.path("cwd"))
        .args([
            "-c",
            "ulimit -Sn 256 && exec \"$@\"",
            "_",
            env!("CARGO_BIN_EXE_cadet-server"),
            "--db",
            db.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = ChildGuard(cmd.spawn().unwrap());
    let log = log_until_listening(&mut child.0);
    assert!(
        log.contains("raised open-file soft limit"),
        "expected server to raise soft limit from 256:\n{log}"
    );
    let addr = listening_address(&log);
    let initial = get_healthz(addr);
    assert!(initial.starts_with("HTTP/1.1 200"), "{initial}");

    let mut half_open = Vec::with_capacity(300);
    for _ in 0..300 {
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream.write_all(b"GET /healthz HTTP/1.1\r\n").unwrap();
        half_open.push(stream);
    }

    let mut health = std::net::TcpStream::connect(addr).unwrap();
    health
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(
        health,
        "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut health_resp = String::new();
    health.read_to_string(&mut health_resp).unwrap();
    assert!(
        health_resp.starts_with("HTTP/1.1 200"),
        "healthz failed under 300 half-open connections: {health_resp}"
    );

    let body = r#"{"id":"qa","config_toml":"[project]\nid = \"qa\"\nname = \"QA\"\nprefix = \"QA\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"}"#;
    let mut create = std::net::TcpStream::connect(addr).unwrap();
    create
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(
        create,
        "POST /v1/projects HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer startup-test-token\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut create_resp = String::new();
    create.read_to_string(&mut create_resp).unwrap();
    assert!(
        create_resp.starts_with("HTTP/1.1 201"),
        "write failed under 300 half-open connections: {create_resp}"
    );

    drop(half_open);
    send_sigterm(child.0.id());
    let status = wait_for_exit(&mut child.0, Duration::from_secs(4));
    assert!(status.success(), "exit={status}");
}

#[test]
fn startup_warnings_flag_short_tokens_and_non_loopback_binds() {
    let loopback: std::net::SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let loopback_v6: std::net::SocketAddr = "[::1]:8080".parse().unwrap();
    let all_v4: std::net::SocketAddr = "0.0.0.0:8080".parse().unwrap();
    let all_v6: std::net::SocketAddr = "[::]:8080".parse().unwrap();
    let lan: std::net::SocketAddr = "192.0.2.10:8080".parse().unwrap();

    assert!(startup_warnings(loopback, "0123456789abcdef").is_empty());
    assert!(startup_warnings(loopback_v6, "0123456789abcdef").is_empty());

    let short = startup_warnings(loopback, "x");
    assert_eq!(short.len(), 1);
    assert!(short[0].contains("shorter than 16 characters"), "{short:?}");

    let fifteen = startup_warnings(loopback, "0123456789abcde");
    assert_eq!(fifteen.len(), 1);
    assert!(
        fifteen[0].contains("shorter than 16 characters"),
        "{fifteen:?}"
    );

    let multibyte = startup_warnings(loopback, "éééééééé");
    assert_eq!(multibyte.len(), 1);
    assert!(
        multibyte[0].contains("shorter than 16 characters"),
        "{multibyte:?}"
    );

    for addr in [all_v4, all_v6, lan] {
        let exposed = startup_warnings(addr, "0123456789abcdef");
        assert_eq!(exposed.len(), 1, "{addr}: {exposed:?}");
        assert!(
            exposed[0].contains("non-loopback address without TLS"),
            "{addr}: {exposed:?}"
        );
    }

    let both = startup_warnings(all_v4, "x");
    assert_eq!(both.len(), 2);
    assert!(
        both.iter()
            .any(|w| w.contains("shorter than 16 characters")),
        "{both:?}"
    );
    assert!(
        both.iter()
            .any(|w| w.contains("non-loopback address without TLS")),
        "{both:?}"
    );
}

#[test]
fn server_warns_at_startup_on_short_token() {
    let machine = Machine::with_project();

    let clean = machine.started(&[], &[]);
    assert!(clean.contains("cadet-server listening"), "{clean}");
    assert!(!clean.contains("shorter than 16 characters"), "{clean}");
    assert!(
        !clean.contains("non-loopback address without TLS"),
        "{clean}"
    );

    let mut child = ChildGuard(
        machine
            .command()
            .env("CADET_SERVER_TOKEN", "x")
            .spawn()
            .unwrap(),
    );
    let short_log = log_until_listening(&mut child.0);
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    assert!(
        short_log.contains("shorter than 16 characters"),
        "{short_log}"
    );
    assert!(
        !short_log.contains("non-loopback address without TLS"),
        "{short_log}"
    );
}

#[test]
fn project_creation_settings_in_server_toml_are_validated_at_startup() {
    let machine = Machine::with_project();
    let config = machine.path("server.toml");
    let config_str = config.to_str().unwrap();
    let created_root = machine.path("created");
    std::fs::create_dir(&created_root).unwrap();
    let not_a_dir = machine.path("not-a-dir");
    std::fs::write(&not_a_dir, "file").unwrap();

    for (contents, expected) in [
        (
            "allow_project_creation = \"yes\"\n",
            "`allow_project_creation` must be a boolean",
        ),
        ("projects_dir = 42\n", "`projects_dir` must be a string"),
        (
            "projects_dir = \"   \"\n",
            "`projects_dir` must not be empty",
        ),
        (
            "allow_project_creation = true\n",
            "`allow_project_creation = true` requires `projects_dir`",
        ),
        (
            "allow_project_creation = true\nprojects_dir = \"missing-dir\"\n",
            "cannot be opened",
        ),
        (
            "allow_project_creation = true\nprojects_dir = \"not-a-dir\"\n",
            "is not a directory",
        ),
    ] {
        std::fs::write(&config, contents).unwrap();
        let err = machine.rejected(&["--config", config_str]);
        assert!(err.contains("server.toml"), "{contents}: {err}");
        assert!(err.contains(expected), "{contents}: {err}");
    }

    std::fs::write(
        &config,
        "cadet_config = \"home\"\nallow_project_creation = false\nprojects_dir = \"created\"\n",
    )
    .unwrap();
    let log = machine.started(&["--config", config_str], &[]);
    assert!(
        log.contains("`projects_dir` is set in server.toml while `allow_project_creation` is off"),
        "{log}"
    );
    assert!(!log.contains("remote project creation enabled"), "{log}");

    std::fs::write(
        &config,
        "cadet_config = \"home\"\nallow_project_creation = true\nprojects_dir = \"created\"\n",
    )
    .unwrap();
    let selection = Selection::load(Some(&config), machine.path("home")).unwrap();
    assert_eq!(
        selection.project_creation.as_ref().unwrap().root,
        std::fs::canonicalize(&created_root).unwrap()
    );
    assert!(selection.allows_empty_start());
    let log = machine.started(&["--config", config_str], &[]);
    assert!(log.contains("remote project creation enabled"), "{log}");

    std::fs::write(machine.path("home/config.toml"), "").unwrap();
    let empty_log = machine.started(&["--config", config_str], &[]);
    assert!(empty_log.contains("none matched yet"), "{empty_log}");
    assert!(
        empty_log.contains("remote project creation enabled"),
        "{empty_log}"
    );
}

#[test]
fn configured_server_identities_support_multi_device_rotation_revocation_and_fail_closed() {
    use std::io::Write;

    let machine = Machine::with_project();
    let local_db_dir = machine.path("ldb");
    std::fs::create_dir(&local_db_dir).unwrap();
    let local_db_dir = local_db_dir.canonicalize().unwrap();
    std::fs::write(
        local_db_dir.join("ldb.toml"),
        "[project]\nid = \"ldb\"\nname = \"Ldb\"\nprefix = \"LDB\"\n\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    cadet_backend_local_db::LocalDbBackend::initialize(&cadet_backend_local_db::Place::new(
        local_db_dir.join("ldb.db"),
        local_db_dir.join("ldb.toml"),
    ))
    .unwrap();
    let reg_path = machine.path("home/config.toml");
    let mut reg_src = std::fs::read_to_string(&reg_path).unwrap();
    reg_src.push_str(&format!(
        "\n[projects.ldb]\nbackend = \"local-db\"\npath = \"{}\"\n",
        local_db_dir.join("ldb.db").display()
    ));
    std::fs::write(&reg_path, reg_src).unwrap();

    let server_toml = machine.path("home/server.toml");
    let write_server_toml = |body: &str| std::fs::write(&server_toml, body).unwrap();
    let get = |addr: std::net::SocketAddr, path: &str, token: &str| {
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        resp
    };

    write_server_toml(
        r#"
retired_identities = ["former-user"]

[[identities]]
id = "alice"
kind = "individual"
token_envs = ["TOK_ALICE_LAPTOP", "TOK_ALICE_DESKTOP"]

[[identities]]
id = "sync-bot"
kind = "automated"
token_envs = ["TOK_SYNC_BOT"]
"#,
    );

    let mut child = ChildGuard(
        machine
            .command()
            .env_remove("CADET_SERVER_TOKEN")
            .env("TOK_ALICE_LAPTOP", "alice-laptop-secret-001")
            .env("TOK_ALICE_DESKTOP", "alice-desktop-secret-002")
            .env("TOK_SYNC_BOT", "sync-bot-secret-003")
            .spawn()
            .unwrap(),
    );
    let log = log_until_listening(&mut child.0);
    assert!(!log.contains("alice-laptop-secret-001"), "{log}");
    assert!(!log.contains("sync-bot-secret-003"), "{log}");
    let addr = listening_address(&log);

    let parse_config = |resp: &str| -> cadet_remote_protocol::ProjectConfigResponse {
        let (_, body) = resp
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("missing HTTP body separator: {resp}"));
        serde_json::from_str(body)
            .unwrap_or_else(|err| panic!("invalid ProjectConfigResponse ({err}): {body}"))
    };

    for token in ["alice-laptop-secret-001", "alice-desktop-secret-002"] {
        let id_resp = get(addr, "/v1/identity", token);
        assert!(id_resp.starts_with("HTTP/1.1 200"), "{id_resp}");
        assert!(
            id_resp.contains(r#"{"id":"alice","kind":"individual"}"#),
            "{id_resp}"
        );

        let md_cfg = get(addr, "/v1/projects/notes/config?identity_bound=true", token);
        assert!(md_cfg.starts_with("HTTP/1.1 200"), "{md_cfg}");
        assert!(parse_config(&md_cfg).checks_operations, "{md_cfg}");

        let legacy_cfg = get(addr, "/v1/projects/notes/config", token);
        assert!(legacy_cfg.starts_with("HTTP/1.1 200"), "{legacy_cfg}");
        assert!(!parse_config(&legacy_cfg).checks_operations, "{legacy_cfg}");
    }

    let bot_id = get(addr, "/v1/identity", "sync-bot-secret-003");
    assert!(bot_id.starts_with("HTTP/1.1 200"), "{bot_id}");
    assert!(
        bot_id.contains(r#"{"id":"sync-bot","kind":"automated"}"#),
        "{bot_id}"
    );
    let bot_cfg = get(
        addr,
        "/v1/projects/notes/config?identity_bound=true",
        "sync-bot-secret-003",
    );
    assert!(bot_cfg.starts_with("HTTP/1.1 200"), "{bot_cfg}");
    assert!(parse_config(&bot_cfg).checks_operations, "{bot_cfg}");

    let legacy_rejected = get(addr, "/v1/identity", "startup-test-token");
    assert!(
        legacy_rejected.starts_with("HTTP/1.1 401"),
        "{legacy_rejected}"
    );

    child.0.kill().unwrap();
    child.0.wait().unwrap();

    write_server_toml(
        r#"
retired_identities = ["former-user"]

[[identities]]
id = "alice"
kind = "individual"
token_envs = ["TOK_ALICE_DESKTOP"]
"#,
    );
    let mut rotated = ChildGuard(
        machine
            .command()
            .env("CADET_SERVER_TOKEN", "legacy-shared-secret-004")
            .env("TOK_ALICE_DESKTOP", "alice-desktop-secret-002")
            .spawn()
            .unwrap(),
    );
    let rotated_addr = listening_address(&log_until_listening(&mut rotated.0));
    assert!(
        get(rotated_addr, "/v1/identity", "alice-laptop-secret-001").starts_with("HTTP/1.1 401")
    );
    assert!(
        get(rotated_addr, "/v1/identity", "alice-desktop-secret-002")
            .contains(r#"{"id":"alice","kind":"individual"}"#)
    );
    assert!(
        get(rotated_addr, "/v1/identity", "legacy-shared-secret-004")
            .contains(r#"{"kind":"shared"}"#)
    );
    let shared_cfg = get(
        rotated_addr,
        "/v1/projects/notes/config",
        "legacy-shared-secret-004",
    );
    assert!(parse_config(&shared_cfg).checks_operations, "{shared_cfg}");
    rotated.0.kill().unwrap();
    rotated.0.wait().unwrap();

    let pasted_secret = "pasted_inline_secret_value_0123456789abcdef0";
    let duplicate_pasted_toml = format!(
        "[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"{pasted_secret}\", \"{pasted_secret}\"]\n"
    );
    for (body, extra_env, expected) in [
        (
            "[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken = \"inline-secret\"\n",
            &[][..],
            "not inline secrets",
        ),
        (
            duplicate_pasted_toml.as_str(),
            &[][..],
            "the configured token environment variable",
        ),
        (
            "retired_identities = [\"alice\"]\n[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"TOK_A\"]\n",
            &[("TOK_A", "valid-secret-00001")][..],
            "retired and cannot be reassigned",
        ),
        (
            "[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"TOK_A\"]\n[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"TOK_B\"]\n",
            &[
                ("TOK_A", "valid-secret-00001"),
                ("TOK_B", "valid-secret-00002"),
            ][..],
            "duplicate identity `alice`",
        ),
        (
            "[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"TOK_SHARED_VAR\"]\n[[identities]]\nid = \"bob\"\nkind = \"individual\"\ntoken_envs = [\"TOK_SHARED_VAR\"]\n",
            &[("TOK_SHARED_VAR", "valid-secret-00001")][..],
            "both reference `TOK_SHARED_VAR`",
        ),
        (
            "[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"TOK_A\"]\n[[identities]]\nid = \"bob\"\nkind = \"individual\"\ntoken_envs = [\"TOK_B\"]\n",
            &[
                ("TOK_A", "collision-secret-val"),
                ("TOK_B", "collision-secret-val"),
            ][..],
            "ambiguous credentials",
        ),
        (
            "[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"TOK_WS\"]\n",
            &[("TOK_WS", "bad secret with space")][..],
            "must not contain whitespace",
        ),
        (
            "[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"CADET_SERVER_TOKEN\"]\n",
            &[][..],
            "cannot use `CADET_SERVER_TOKEN`",
        ),
        (
            "[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"TOK_MISSING\"]\n",
            &[][..],
            "TOK_MISSING",
        ),
        (
            "[[identities]]\nid = \"alice\"\nkind = \"robot\"\ntoken_envs = [\"TOK_A\"]\n",
            &[("TOK_A", "valid-secret-00001")][..],
            "\"individual\" or \"automated\"",
        ),
    ] {
        write_server_toml(body);
        let out = machine
            .command()
            .env_remove("CADET_SERVER_TOKEN")
            .envs(extra_env.iter().copied())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{body}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains(expected), "{body}: {stderr}");
        assert!(!stderr.contains("collision-secret-val"), "{stderr}");
        assert!(!stderr.contains("inline-secret"), "{stderr}");
        assert!(!stderr.contains(pasted_secret), "{stderr}");
        assert!(!stderr.contains("bad secret with space"), "{stderr}");
    }

    write_server_toml(
        "[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"TOK_SHORT\"]\n",
    );
    let mut weak = ChildGuard(
        machine
            .command()
            .env_remove("CADET_SERVER_TOKEN")
            .env("TOK_SHORT", "short-tok")
            .spawn()
            .unwrap(),
    );
    let weak_log = log_until_listening(&mut weak.0);
    weak.0.kill().unwrap();
    weak.0.wait().unwrap();
    assert!(
        weak_log.contains("shorter than 16 characters"),
        "{weak_log}"
    );
    assert!(weak_log.contains("identity `alice`"), "{weak_log}");
    assert!(!weak_log.contains("short-tok"), "{weak_log}");

    write_server_toml(
        "[[identities]]\nid = \"alice\"\nkind = \"individual\"\ntoken_envs = [\"TOK_ALICE\"]\n",
    );
    let standalone_db = machine.path("standalone.db");
    let standalone_missing_token = machine
        .command()
        .arg("--db")
        .arg(&standalone_db)
        .env_remove("CADET_SERVER_TOKEN")
        .env("TOK_ALICE", "alice-standalone-secret-001")
        .output()
        .unwrap();
    assert!(!standalone_missing_token.status.success());
    let standalone_stderr = String::from_utf8(standalone_missing_token.stderr).unwrap();
    assert!(
        standalone_stderr.contains("CADET_SERVER_TOKEN"),
        "{standalone_stderr}"
    );

    let mut standalone = ChildGuard(
        machine
            .command()
            .arg("--db")
            .arg(&standalone_db)
            .env("CADET_SERVER_TOKEN", "standalone-shared-secret-001")
            .env("TOK_ALICE", "alice-standalone-secret-001")
            .spawn()
            .unwrap(),
    );
    let standalone_addr = listening_address(&log_until_listening(&mut standalone.0));
    assert!(
        get(
            standalone_addr,
            "/v1/identity",
            "alice-standalone-secret-001"
        )
        .starts_with("HTTP/1.1 401")
    );
    assert!(
        get(
            standalone_addr,
            "/v1/identity",
            "standalone-shared-secret-001"
        )
        .contains(r#"{"kind":"shared"}"#)
    );
    standalone.0.kill().unwrap();
    standalone.0.wait().unwrap();

    std::fs::copy(&standalone_db, machine.path("cwd/cadet.db")).unwrap();
    let legacy_missing_token = machine
        .command()
        .env_remove("CADET_SERVER_TOKEN")
        .env("TOK_ALICE", "alice-standalone-secret-001")
        .output()
        .unwrap();
    assert!(!legacy_missing_token.status.success());
    let legacy_stderr = String::from_utf8(legacy_missing_token.stderr).unwrap();
    assert!(
        legacy_stderr.contains("CADET_SERVER_TOKEN"),
        "{legacy_stderr}"
    );
}
