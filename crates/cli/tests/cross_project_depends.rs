use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Barrier};

struct Home {
    dir: tempfile::TempDir,
    root: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            root: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, project: Option<&str>, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cadet"));
        cmd.env("CADET_HOME", self.dir.path())
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        if let Some(p) = project {
            cmd.args(["--project", p]);
        }
        cmd.args(args).output().unwrap()
    }

    fn ok(&self, project: Option<&str>, args: &[&str]) -> String {
        let out = self.run(project, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn fail(&self, project: Option<&str>, args: &[&str], needle: &str) {
        let out = self.run(project, args);
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(needle), "{args:?}: {stderr}");
    }

    fn add_markdown(&self, id: &str, prefix: &str) -> std::path::PathBuf {
        let path = self.root.path().join(id);
        self.ok(
            None,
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

    fn add_local_db(&self, id: &str, prefix: &str) -> std::path::PathBuf {
        let path = self.root.path().join(format!("{id}.db"));
        self.ok(
            None,
            &[
                "project",
                "add",
                id,
                "--backend",
                "local-db",
                "--path",
                path.to_str().unwrap(),
                "--prefix",
                prefix,
            ],
        );
        path
    }

    fn show(&self, project: &str, key: &str) -> Value {
        let out = self.ok(Some(project), &["show", key, "--json"]);
        serde_json::from_str::<Value>(&out).unwrap()["task"].clone()
    }

    fn eligible_keys(&self, project: &str) -> Vec<String> {
        let out = self.ok(Some(project), &["ls", "--eligible", "--json"]);
        let val: Value = serde_json::from_str(&out).unwrap();
        val["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["key"].as_str().unwrap().to_string())
            .collect()
    }
}

fn add_owner_and_shipped(config_path: &Path, terminal_shipped: bool) {
    let mut cfg = std::fs::read_to_string(config_path).unwrap();
    if terminal_shipped {
        cfg = cfg
            .replace("\"done\"]\ninitial", "\"done\", \"shipped\"]\ninitial")
            .replace("terminal = [\"done\"]", "terminal = [\"shipped\"]");
    }
    cfg.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n");
    std::fs::write(config_path, cfg).unwrap();
}

#[test]
fn markdown_and_local_db_cross_project_link_finish_reopen_and_different_terminal() {
    let h = Home::new();
    let alpha_dir = h.add_markdown("alpha", "ALF");
    let beta_db = h.add_local_db("beta", "BET");
    add_owner_and_shipped(&alpha_dir.join("project.toml"), false);
    add_owner_and_shipped(&beta_db.with_extension("toml"), true);

    h.ok(Some("alpha"), &["add", "Alpha task"]);
    h.ok(Some("beta"), &["add", "Beta task"]);

    h.ok(Some("alpha"), &["depends", "add", "ALF-1", "BET-1"]);
    h.ok(Some("alpha"), &["add", "Alpha root"]);
    h.ok(Some("beta"), &["add", "Beta child"]);
    h.ok(Some("beta"), &["depends", "add", "BET-2", "ALF-2"]);

    let shown = h.show("alpha", "ALF-1");
    assert_eq!(shown["waits"][0]["project"], "beta");
    assert_eq!(shown["waits"][0]["key"], "BET-1");
    assert_eq!(shown["waits"][0]["reason"], "unfinished");
    assert_eq!(h.eligible_keys("alpha"), vec!["ALF-2"]);

    h.ok(Some("beta"), &["mv", "BET-1", "done"]);
    assert_eq!(h.eligible_keys("alpha"), vec!["ALF-2"]);
    let uid = shown["uid"].as_str().unwrap().to_string();
    h.fail(
        Some("alpha"),
        &[
            "claim", "ALF-1", "--uid", &uid, "--owner", "bob", "--from", "todo", "--to", "doing",
        ],
        "beta/BET-1 (unfinished)",
    );

    h.ok(Some("beta"), &["mv", "BET-1", "shipped"]);
    assert_eq!(h.eligible_keys("alpha"), vec!["ALF-1", "ALF-2"]);

    h.ok(Some("beta"), &["mv", "BET-1", "doing"]);
    assert_eq!(h.eligible_keys("alpha"), vec!["ALF-2"]);

    h.ok(Some("alpha"), &["mv", "ALF-2", "done"]);
    assert_eq!(h.eligible_keys("beta"), vec!["BET-2", "BET-1"]);
    let bet2 = h.show("beta", "BET-2");
    h.ok(
        Some("beta"),
        &[
            "claim",
            "BET-2",
            "--uid",
            bet2["uid"].as_str().unwrap(),
            "--owner",
            "alice",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
    );
}

#[test]
fn ambiguous_prefix_and_remote_prerequisite_are_refused_and_project_prefix_disambiguates() {
    let h = Home::new();
    let one_dir = h.root.path().join("one");
    let two_dir = h.root.path().join("two");
    let _three_dir = h.add_markdown("three", "THR");
    std::fs::create_dir_all(&one_dir).unwrap();
    std::fs::create_dir_all(&two_dir).unwrap();
    let cfg = |id: &str| {
        format!(
            "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"DUP\"\n\n[workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
        )
    };
    std::fs::write(one_dir.join("project.toml"), cfg("one")).unwrap();
    std::fs::write(two_dir.join("project.toml"), cfg("two")).unwrap();
    let config_path = h.dir.path().join("config.toml");
    let mut reg_cfg = std::fs::read_to_string(&config_path).unwrap();
    reg_cfg.push_str(&format!(
        "\n[projects.one]\nbackend = \"markdown\"\npath = \"{}\"\n\n[projects.two]\nbackend = \"markdown\"\npath = \"{}\"\n\n[projects.rem]\nbackend = \"remote\"\nurl = \"http://127.0.0.1:1\"\n",
        one_dir.display(),
        two_dir.display()
    ));
    std::fs::write(&config_path, reg_cfg).unwrap();

    h.ok(Some("one"), &["add", "One task"]);
    h.ok(Some("two"), &["add", "Two task"]);
    h.ok(Some("three"), &["add", "Three task"]);

    let err = String::from_utf8(
        h.run(Some("three"), &["depends", "add", "THR-1", "DUP-1"])
            .stderr,
    )
    .unwrap();
    assert!(
        err.contains("one") && err.contains("two") && err.contains("<project>/DUP-1"),
        "{err}"
    );

    h.ok(Some("three"), &["depends", "add", "THR-1", "one/DUP-1"]);
    let shown = h.show("three", "THR-1");
    assert_eq!(shown["waits"][0]["project"], "one");
    assert_eq!(shown["waits"][0]["key"], "DUP-1");

    h.fail(
        Some("three"),
        &["depends", "add", "THR-1", "rem/REM-1"],
        "local project on this machine",
    );
}

#[test]
fn unreadable_other_project_and_unreadable_file_keep_wait_without_touching_files() {
    let h = Home::new();
    let alpha_dir = h.add_markdown("alpha", "ALF");
    let beta_dir = h.add_markdown("beta", "BET");
    let gamma_db = h.add_local_db("gamma", "GAM");
    add_owner_and_shipped(&alpha_dir.join("project.toml"), false);

    h.ok(Some("alpha"), &["add", "Alpha task"]);
    h.ok(Some("alpha"), &["add", "Alpha to gamma"]);
    h.ok(Some("beta"), &["add", "Beta task"]);
    h.ok(Some("gamma"), &["add", "Gamma task"]);

    h.ok(Some("alpha"), &["depends", "add", "ALF-1", "BET-1"]);
    h.ok(Some("alpha"), &["depends", "add", "ALF-2", "GAM-1"]);

    h.ok(Some("beta"), &["mv", "BET-1", "done"]);
    h.ok(Some("gamma"), &["mv", "GAM-1", "done"]);
    assert_eq!(h.eligible_keys("alpha"), vec!["ALF-1", "ALF-2"]);

    let db_bytes_before = std::fs::read(&gamma_db).unwrap();
    let db_mtime_before = std::fs::metadata(&gamma_db).unwrap().modified().unwrap();
    assert!(!beta_dir.join(".git").exists());

    assert_eq!(h.eligible_keys("alpha"), vec!["ALF-1", "ALF-2"]);
    assert_eq!(std::fs::read(&gamma_db).unwrap(), db_bytes_before);
    assert_eq!(
        std::fs::metadata(&gamma_db).unwrap().modified().unwrap(),
        db_mtime_before
    );
    assert!(!beta_dir.join(".git").exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let stray = beta_dir.join("broken.md");
        std::fs::write(&stray, "---\ntitle: broken\n---\n").unwrap();
        std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o000)).unwrap();
        let alf1 = h.show("alpha", "ALF-1");
        assert_eq!(alf1["waits"][0]["reason"], "incomplete_snapshot");
        assert_eq!(alf1["waits"][0]["project"], "beta");
        h.fail(
            Some("alpha"),
            &[
                "claim",
                "ALF-1",
                "--uid",
                alf1["uid"].as_str().unwrap(),
                "--owner",
                "bob",
                "--from",
                "todo",
                "--to",
                "doing",
            ],
            "broken.md",
        );
        std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&stray).unwrap();
    }
    let alf1 = h.show("alpha", "ALF-1");

    std::fs::remove_dir_all(&beta_dir).unwrap();
    h.fail(
        Some("alpha"),
        &[
            "claim",
            "ALF-1",
            "--uid",
            alf1["uid"].as_str().unwrap(),
            "--owner",
            "bob",
            "--from",
            "todo",
            "--to",
            "doing",
        ],
        "unreadable_project",
    );
    let gam = h.ok(Some("gamma"), &["ls", "--all", "--json"]);
    assert!(gam.contains("GAM-1"), "{gam}");
}

#[test]
fn three_project_cycle_and_hand_written_cycle_are_caught_and_delete_is_refused() {
    let h = Home::new();
    let a_dir = h.add_markdown("pa", "AAA");
    let _b_dir = h.add_markdown("pb", "BBB");
    let _c_dir = h.add_markdown("pc", "CCC");

    h.ok(Some("pa"), &["add", "Task A"]);
    h.ok(Some("pb"), &["add", "Task B"]);
    h.ok(Some("pc"), &["add", "Task C"]);

    h.ok(Some("pa"), &["depends", "add", "AAA-1", "BBB-1"]);
    h.ok(Some("pb"), &["depends", "add", "BBB-1", "CCC-1"]);
    h.fail(Some("pc"), &["depends", "add", "CCC-1", "AAA-1"], "cycle");

    h.fail(Some("pb"), &["rm", "BBB-1"], "depends on it");

    std::fs::remove_dir_all(&a_dir).unwrap();
    h.fail(
        Some("pb"),
        &["rm", "BBB-1"],
        "cannot check references from project `pa`",
    );

    let x_dir = h.add_markdown("px", "XXX");
    let y_dir = h.add_markdown("py", "YYY");
    h.ok(Some("px"), &["add", "Task X"]);
    h.ok(Some("py"), &["add", "Task Y"]);
    let x_uid = h.show("px", "XXX-1")["uid"].as_str().unwrap().to_string();
    let y_uid = h.show("py", "YYY-1")["uid"].as_str().unwrap().to_string();

    let x_file = std::fs::read_dir(&x_dir)
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().is_some_and(|ext| ext == "md"))
        .unwrap()
        .path();
    let y_file = std::fs::read_dir(&y_dir)
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().is_some_and(|ext| ext == "md"))
        .unwrap()
        .path();
    let x_src = std::fs::read_to_string(&x_file).unwrap();
    let y_src = std::fs::read_to_string(&y_file).unwrap();
    std::fs::write(
        &x_file,
        x_src.replacen("\n---\n", &format!("\ndepends_on: [\"{y_uid}\"]\n---\n"), 1),
    )
    .unwrap();
    std::fs::write(
        &y_file,
        y_src.replacen("\n---\n", &format!("\ndepends_on: [\"{x_uid}\"]\n---\n"), 1),
    )
    .unwrap();

    assert!(h.eligible_keys("px").is_empty());
    assert!(h.eligible_keys("py").is_empty());
    assert_eq!(h.show("px", "XXX-1")["waits"][0]["reason"], "cycle");
    assert_eq!(h.show("py", "YYY-1")["waits"][0]["reason"], "cycle");
}

#[test]
fn opposite_claims_in_two_projects_finish_concurrently_without_waiting_for_second_lock() {
    let h = Home::new();
    let a_dir = h.add_markdown("pa", "AAA");
    let b_dir = h.add_markdown("pb", "BBB");
    add_owner_and_shipped(&a_dir.join("project.toml"), false);
    add_owner_and_shipped(&b_dir.join("project.toml"), false);

    h.ok(Some("pa"), &["add", "Done in A"]);
    h.ok(Some("pa"), &["mv", "AAA-1", "done"]);
    h.ok(Some("pb"), &["add", "Done in B"]);
    h.ok(Some("pb"), &["mv", "BBB-1", "done"]);

    h.ok(Some("pa"), &["add", "Claim in A"]);
    h.ok(Some("pb"), &["add", "Claim in B"]);
    h.ok(Some("pa"), &["depends", "add", "AAA-2", "BBB-1"]);
    h.ok(Some("pb"), &["depends", "add", "BBB-2", "AAA-1"]);

    let a_uid = h.show("pa", "AAA-2")["uid"].as_str().unwrap().to_string();
    let b_uid = h.show("pb", "BBB-2")["uid"].as_str().unwrap().to_string();

    let barrier = Arc::new(Barrier::new(2));
    let home = h.dir.path().to_path_buf();
    let root = h.root.path().to_path_buf();

    let run_claim = |proj: &'static str, key: &'static str, uid: String, owner: &'static str| {
        let barrier = barrier.clone();
        let home = home.clone();
        let root = root.clone();
        std::thread::spawn(move || {
            barrier.wait();
            Command::new(env!("CARGO_BIN_EXE_cadet"))
                .env("CADET_HOME", &home)
                .env("HOME", &root)
                .env("XDG_CONFIG_HOME", &root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args([
                    "--project",
                    proj,
                    "claim",
                    key,
                    "--uid",
                    &uid,
                    "--owner",
                    owner,
                    "--from",
                    "todo",
                    "--to",
                    "doing",
                ])
                .output()
                .unwrap()
        })
    };

    let t1 = run_claim("pa", "AAA-2", a_uid, "alice");
    let t2 = run_claim("pb", "BBB-2", b_uid, "bob");
    let o1 = t1.join().unwrap();
    let o2 = t2.join().unwrap();
    assert!(
        o1.status.success(),
        "{}",
        String::from_utf8_lossy(&o1.stderr)
    );
    assert!(
        o2.status.success(),
        "{}",
        String::from_utf8_lossy(&o2.stderr)
    );
}

#[test]
fn done_unblocks_task_with_terminal_foreign_prerequisite() {
    let h = Home::new();
    h.add_markdown("pa", "AAA");
    h.add_markdown("pb", "BBB");

    h.ok(Some("pa"), &["add", "Local blocker"]);
    h.ok(Some("pa"), &["add", "Waiting task"]);
    h.ok(Some("pb"), &["add", "Foreign prereq"]);
    h.ok(Some("pb"), &["done", "BBB-1"]);
    h.ok(Some("pa"), &["depends", "add", "AAA-2", "AAA-1"]);
    h.ok(Some("pa"), &["depends", "add", "AAA-2", "BBB-1"]);

    let out = h.ok(Some("pa"), &["done", "AAA-1", "--json"]);
    let val: Value = serde_json::from_str(&out).unwrap();
    let unblocked: Vec<&str> = val["unblocked"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["key"].as_str())
        .collect();
    assert_eq!(unblocked, vec!["AAA-2"]);
}

#[test]
fn local_chain_and_roundtrip_chain_across_projects() {
    let h = Home::new();
    let alpha_dir = h.add_markdown("alpha", "ALF");
    h.add_local_db("beta", "BET");
    add_owner_and_shipped(&alpha_dir.join("project.toml"), false);

    h.ok(Some("alpha"), &["add", "Alpha 1"]);
    h.ok(Some("alpha"), &["add", "Alpha 2"]);
    h.ok(Some("alpha"), &["add", "Alpha 3"]);
    h.ok(Some("beta"), &["add", "Beta 1"]);
    h.ok(Some("beta"), &["add", "Beta 2"]);

    h.ok(Some("alpha"), &["depends", "add", "ALF-2", "BET-2"]);
    h.ok(Some("alpha"), &["depends", "add", "ALF-3", "ALF-2"]);

    let shown3 = h.show("alpha", "ALF-3");
    assert_eq!(shown3["waits"][0]["key"], "ALF-2");
    assert_eq!(shown3["waits"][0]["reason"], "unfinished");
    let ls3: Value = serde_json::from_str(&h.ok(Some("alpha"), &["ls", "--json"])).unwrap();
    let row3 = ls3["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "ALF-3")
        .unwrap();
    assert_eq!(row3["waits"][0]["reason"], "unfinished");
    assert!(!h.eligible_keys("alpha").contains(&"ALF-3".to_string()));
    let uid3 = shown3["uid"].as_str().unwrap().to_string();
    h.fail(
        Some("alpha"),
        &[
            "claim", "ALF-3", "--uid", &uid3, "--owner", "bob", "--from", "todo", "--to", "doing",
        ],
        "ALF-2 (unfinished)",
    );

    h.ok(Some("beta"), &["done", "BET-2"]);
    h.ok(Some("alpha"), &["done", "ALF-2"]);

    let shown3 = h.show("alpha", "ALF-3");
    assert!(shown3["waits"].as_array().unwrap().is_empty());
    let ls3: Value = serde_json::from_str(&h.ok(Some("alpha"), &["ls", "--json"])).unwrap();
    let row3 = ls3["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "ALF-3")
        .unwrap();
    assert!(row3["waits"].as_array().unwrap().is_empty());
    assert!(h.eligible_keys("alpha").contains(&"ALF-3".to_string()));
    h.ok(
        Some("alpha"),
        &[
            "claim", "ALF-3", "--uid", &uid3, "--owner", "bob", "--from", "todo", "--to", "doing",
        ],
    );

    h.ok(Some("beta"), &["depends", "add", "BET-1", "ALF-2"]);
    h.ok(Some("beta"), &["done", "BET-1"]);
    h.ok(Some("alpha"), &["depends", "add", "ALF-1", "BET-1"]);

    let shown1 = h.show("alpha", "ALF-1");
    assert!(shown1["waits"].as_array().unwrap().is_empty());
    let ls1: Value = serde_json::from_str(&h.ok(Some("alpha"), &["ls", "--json"])).unwrap();
    let row1 = ls1["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "ALF-1")
        .unwrap();
    assert!(row1["waits"].as_array().unwrap().is_empty());
    assert!(h.eligible_keys("alpha").contains(&"ALF-1".to_string()));
    let uid1 = shown1["uid"].as_str().unwrap().to_string();
    h.ok(
        Some("alpha"),
        &[
            "claim", "ALF-1", "--uid", &uid1, "--owner", "bob", "--from", "todo", "--to", "doing",
        ],
    );
}

#[test]
fn older_local_db_without_store_id_can_be_read_as_prerequisite() {
    let h = Home::new();
    let alpha_dir = h.add_markdown("alpha", "ALF");
    let beta_db = h.add_local_db("beta", "BET");
    add_owner_and_shipped(&alpha_dir.join("project.toml"), false);

    h.ok(Some("alpha"), &["add", "Alpha task"]);
    h.ok(Some("beta"), &["add", "Beta task"]);

    let conn = rusqlite::Connection::open(&beta_db).unwrap();
    conn.execute("DELETE FROM meta WHERE k = 'store_id'", [])
        .unwrap();
    drop(conn);

    h.ok(Some("alpha"), &["depends", "add", "ALF-1", "BET-1"]);
    let shown = h.show("alpha", "ALF-1");
    assert_eq!(shown["waits"][0]["reason"], "unfinished");
    assert!(h.eligible_keys("alpha").is_empty());

    h.ok(Some("beta"), &["done", "BET-1"]);
    assert_eq!(h.eligible_keys("alpha"), vec!["ALF-1"]);
    let uid = shown["uid"].as_str().unwrap().to_string();
    h.ok(
        Some("alpha"),
        &[
            "claim", "ALF-1", "--uid", &uid, "--owner", "bob", "--from", "todo", "--to", "doing",
        ],
    );
}

#[test]
fn own_prefix_case_mismatch_keeps_did_you_mean_hint() {
    let h = Home::new();
    h.add_markdown("alpha", "ALF");
    h.ok(Some("alpha"), &["add", "First"]);
    h.ok(Some("alpha"), &["add", "Second"]);
    h.fail(
        Some("alpha"),
        &["depends", "add", "ALF-2", "alf-1"],
        "did you mean ALF-1?",
    );
}

#[test]
fn delete_checks_cached_links_of_broken_foreign_file() {
    let h = Home::new();
    h.add_markdown("alf", "ALF");
    let gam_dir = h.add_markdown("gam", "GAM");

    h.ok(Some("alf"), &["add", "Alpha target"]);
    h.ok(Some("gam"), &["add", "Gamma broken"]);
    h.ok(Some("gam"), &["add", "Gamma local"]);
    h.ok(Some("gam"), &["depends", "add", "GAM-1", "ALF-1"]);
    h.ok(Some("gam"), &["depends", "add", "GAM-1", "GAM-2"]);
    h.ok(Some("gam"), &["ls"]);

    let gam1_file = std::fs::read_dir(&gam_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.extension().is_some_and(|e| e == "md")
                && std::fs::read_to_string(p).unwrap().contains("key: GAM-1")
        })
        .unwrap();
    let src = std::fs::read_to_string(&gam1_file).unwrap();
    std::fs::write(&gam1_file, format!("<<<<<<< HEAD\n{src}")).unwrap();

    h.fail(Some("gam"), &["rm", "GAM-2"], "depends on it");
    h.fail(Some("alf"), &["rm", "ALF-1"], "depends on it");
}

#[test]
fn duplicate_uid_reached_through_foreign_task_blocks_consistently() {
    let h = Home::new();
    let alf_dir = h.add_markdown("alf", "ALF");
    h.add_markdown("bet", "BET");
    let gam_dir = h.add_markdown("gam", "GAM");
    add_owner_and_shipped(&alf_dir.join("project.toml"), false);

    for i in 1..=5 {
        h.ok(Some("alf"), &["add", &format!("Alpha {i}")]);
    }
    for i in 1..=5 {
        h.ok(Some("bet"), &["add", &format!("Beta {i}")]);
    }
    h.ok(Some("gam"), &["add", "Gamma dup"]);

    h.ok(Some("alf"), &["depends", "add", "ALF-4", "ALF-3"]);
    h.ok(Some("bet"), &["depends", "add", "BET-5", "ALF-3"]);
    h.ok(Some("alf"), &["depends", "add", "ALF-5", "BET-5"]);

    let alf3_uid = h.show("alf", "ALF-3")["uid"].as_str().unwrap().to_string();
    let gam1_file = std::fs::read_dir(&gam_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "md"))
        .unwrap();
    let gam_src = std::fs::read_to_string(&gam1_file).unwrap();
    let gam_uid = h.show("gam", "GAM-1")["uid"].as_str().unwrap().to_string();
    std::fs::write(&gam1_file, gam_src.replace(&gam_uid, &alf3_uid)).unwrap();
    h.ok(Some("gam"), &["ls"]);

    h.ok(Some("alf"), &["done", "ALF-3"]);
    h.ok(Some("bet"), &["done", "BET-5"]);

    let shown4 = h.show("alf", "ALF-4");
    assert_eq!(shown4["waits"][0]["reason"], "ambiguous_uid");
    let shown5 = h.show("alf", "ALF-5");
    assert_eq!(shown5["waits"][0]["reason"], "invalid_dependency");
    let elig = h.eligible_keys("alf");
    assert!(!elig.contains(&"ALF-4".to_string()), "{elig:?}");
    assert!(!elig.contains(&"ALF-5".to_string()), "{elig:?}");
    let uid5 = shown5["uid"].as_str().unwrap().to_string();
    h.fail(
        Some("alf"),
        &[
            "claim", "ALF-5", "--uid", &uid5, "--owner", "bob", "--from", "todo", "--to", "doing",
        ],
        "invalid_dependency",
    );
}

#[test]
fn unreadable_hinted_project_blocks_even_when_other_project_has_uid() {
    let h = Home::new();
    let alf_dir = h.add_markdown("alf", "ALF");
    let bet_dir = h.add_markdown("bet", "BET");
    let gam_dir = h.add_markdown("gam", "GAM");
    add_owner_and_shipped(&alf_dir.join("project.toml"), false);

    h.ok(Some("alf"), &["add", "Alpha local"]);
    h.ok(Some("alf"), &["add", "Alpha waits foreign"]);
    h.ok(Some("alf"), &["add", "Alpha waits local"]);
    h.ok(Some("bet"), &["add", "Beta target"]);
    h.ok(Some("gam"), &["add", "Gamma dup"]);

    h.ok(Some("alf"), &["depends", "add", "ALF-2", "BET-1"]);
    h.ok(Some("alf"), &["depends", "add", "ALF-3", "ALF-1"]);
    h.ok(Some("bet"), &["done", "BET-1"]);
    h.ok(Some("alf"), &["done", "ALF-1"]);

    let bet_uid = h.show("bet", "BET-1")["uid"].as_str().unwrap().to_string();
    let alf1_uid = h.show("alf", "ALF-1")["uid"].as_str().unwrap().to_string();

    let gam_file = std::fs::read_dir(&gam_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "md"))
        .unwrap();
    let gam_src = std::fs::read_to_string(&gam_file).unwrap();
    let gam_uid = h.show("gam", "GAM-1")["uid"].as_str().unwrap().to_string();
    std::fs::write(&gam_file, gam_src.replace(&gam_uid, &bet_uid)).unwrap();
    h.ok(Some("gam"), &["ls"]);
    std::fs::remove_dir_all(&gam_dir).unwrap();

    let shown2 = h.show("alf", "ALF-2");
    assert_eq!(shown2["waits"][0]["reason"], "unreadable_project");
    assert!(!h.eligible_keys("alf").contains(&"ALF-2".to_string()));
    let uid2 = shown2["uid"].as_str().unwrap().to_string();
    h.fail(
        Some("alf"),
        &[
            "claim", "ALF-2", "--uid", &uid2, "--owner", "bob", "--from", "todo", "--to", "doing",
        ],
        "unreadable_project",
    );

    let bet_file = std::fs::read_dir(&bet_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "md"))
        .unwrap();
    let bet_src = std::fs::read_to_string(&bet_file).unwrap();
    std::fs::write(&bet_file, bet_src.replace(&bet_uid, &alf1_uid)).unwrap();
    h.ok(Some("bet"), &["ls"]);
    std::fs::remove_dir_all(&bet_dir).unwrap();

    let shown3 = h.show("alf", "ALF-3");
    assert_eq!(shown3["waits"][0]["reason"], "unreadable_project");
    assert!(!h.eligible_keys("alf").contains(&"ALF-3".to_string()));
    let uid3 = shown3["uid"].as_str().unwrap().to_string();
    h.fail(
        Some("alf"),
        &[
            "claim", "ALF-3", "--uid", &uid3, "--owner", "bob", "--from", "todo", "--to", "doing",
        ],
        "unreadable_project",
    );
}

#[test]
fn project_id_with_slash_resolves_by_last_slash() {
    let h = Home::new();
    h.add_markdown("alf", "ALF");
    h.add_markdown("team/core", "COR");
    h.ok(Some("alf"), &["add", "Alpha task"]);
    h.ok(Some("team/core"), &["add", "Core task"]);
    h.ok(Some("alf"), &["depends", "add", "ALF-1", "team/core/COR-1"]);
    let shown = h.show("alf", "ALF-1");
    assert_eq!(shown["waits"][0]["project"], "team/core");
    assert_eq!(shown["waits"][0]["key"], "COR-1");
}

#[test]
fn local_db_without_task_dependencies_table_is_readable_for_delete_and_links() {
    let h = Home::new();
    let alf_dir = h.add_markdown("alf", "ALF");
    let beta_db = h.add_local_db("beta", "BET");
    add_owner_and_shipped(&alf_dir.join("project.toml"), false);
    h.ok(Some("alf"), &["add", "Alpha task"]);
    h.ok(Some("alf"), &["add", "Alpha deletable"]);
    h.ok(Some("beta"), &["add", "Beta task"]);

    let conn = rusqlite::Connection::open(&beta_db).unwrap();
    conn.execute_batch("DROP TABLE task_dependencies").unwrap();
    drop(conn);

    h.ok(Some("alf"), &["rm", "ALF-2"]);
    h.ok(Some("alf"), &["depends", "add", "ALF-1", "BET-1"]);
    let shown = h.show("alf", "ALF-1");
    assert_eq!(shown["waits"][0]["project"], "beta");
    assert_eq!(shown["waits"][0]["reason"], "unfinished");
    assert!(h.eligible_keys("alf").is_empty());

    h.ok(Some("beta"), &["done", "BET-1"]);
    assert_eq!(h.eligible_keys("alf"), vec!["ALF-1"]);
}
