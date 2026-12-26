use cadet_core::{Priority, Task, TaskKey, TaskUid};
use cadet_store_sqlite::SqliteIndex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Env {
    dir: tempfile::TempDir,
    cadet_home: PathBuf,
    home: PathBuf,
    git_config: PathBuf,
    neutral_dir: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cadet_home = dir.path().join("cadet-home");
        let home = dir.path().join("home");
        let git_config = dir.path().join("gitconfig");
        let neutral_dir = dir.path().join("neutral");
        std::fs::create_dir_all(&cadet_home).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&neutral_dir).unwrap();
        std::fs::write(&git_config, "").unwrap();
        Self {
            dir,
            cadet_home,
            home,
            git_config,
            neutral_dir,
        }
    }

    fn cmd(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cadet"));
        cmd.env("CADET_HOME", &self.cadet_home)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.home)
            .env("GIT_CONFIG_GLOBAL", &self.git_config)
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CADET_PROJECT")
            .env_remove("CADET_REMOTE_TOKEN")
            .current_dir(cwd)
            .args(args);
        cmd
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.cmd(cwd, args).output().unwrap()
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(cwd, args);
        assert!(
            out.status.success(),
            "{args:?} in {} failed:\nstdout: {}\nstderr: {}",
            cwd.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn fail(&self, cwd: &Path, args: &[&str], needle: &str) -> String {
        let out = self.run(cwd, args);
        assert!(
            !out.status.success(),
            "{args:?} in {} unexpectedly succeeded:\nstdout: {}",
            cwd.display(),
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(stderr.contains(needle), "{args:?}: {stderr}");
        stderr
    }

    fn add_markdown(&self, id: &str, prefix: &str) -> (PathBuf, PathBuf) {
        let tasks_dir = self.dir.path().join(format!("{id}-tasks"));
        let work_dir = self.dir.path().join(format!("{id}-repo"));
        std::fs::create_dir_all(&work_dir).unwrap();
        self.ok(
            &self.neutral_dir,
            &[
                "project",
                "add",
                id,
                "--backend",
                "markdown",
                "--path",
                tasks_dir.to_str().unwrap(),
                "--prefix",
                prefix,
                "--dir",
                work_dir.to_str().unwrap(),
            ],
        );
        (tasks_dir, work_dir)
    }

    fn add_local_db(&self, id: &str, prefix: &str) -> (PathBuf, PathBuf) {
        let db_path = self.dir.path().join(format!("{id}.db"));
        let work_dir = self.dir.path().join(format!("{id}-repo"));
        std::fs::create_dir_all(&work_dir).unwrap();
        self.ok(
            &self.neutral_dir,
            &[
                "project",
                "add",
                id,
                "--backend",
                "local-db",
                "--path",
                db_path.to_str().unwrap(),
                "--prefix",
                prefix,
                "--dir",
                work_dir.to_str().unwrap(),
            ],
        );
        (db_path, work_dir)
    }

    fn add_owner_field(&self, config_path: &Path) {
        let mut cfg = std::fs::read_to_string(config_path).unwrap();
        cfg.push_str("\n[[fields]]\nname = \"owner\"\ntype = \"string\"\nrequired = false\n");
        std::fs::write(config_path, cfg).unwrap();
    }

    fn clear_default_project(&self) {
        let config_path = self.cadet_home.join("config.toml");
        let raw = std::fs::read_to_string(&config_path).unwrap();
        let filtered: Vec<&str> = raw
            .lines()
            .filter(|line| !line.trim_start().starts_with("default ="))
            .collect();
        std::fs::write(&config_path, format!("{}\n", filtered.join("\n"))).unwrap();
    }

    fn show_json(&self, cwd: &Path, key: &str) -> Value {
        let out = self.ok(cwd, &["show", key, "--json"]);
        serde_json::from_str(&out).unwrap()
    }
}

#[cfg(unix)]
struct LockedDir(PathBuf);

#[cfg(unix)]
impl LockedDir {
    fn lock(path: PathBuf) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let guard = Self(path);
        if std::fs::read_dir(&guard.0).is_ok() {
            return None;
        }
        Some(guard)
    }
}

#[cfg(unix)]
impl Drop for LockedDir {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
struct LockedFile(PathBuf);

#[cfg(unix)]
impl LockedFile {
    fn lock(path: PathBuf, content: &str) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&path, content).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let guard = Self(path);
        if std::fs::read_to_string(&guard.0).is_ok() {
            return None;
        }
        Some(guard)
    }
}

#[cfg(unix)]
impl Drop for LockedFile {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn folder_of_a_operates_on_key_of_b_across_all_commands_and_preserves_current_output() {
    let env = Env::new();
    let (alpha_tasks, alpha_repo) = env.add_markdown("alpha", "ALF");
    let (beta_tasks, beta_repo) = env.add_markdown("beta", "BET");
    let (_gamma_tasks, _gamma_repo) = env.add_markdown("gamma", "GAM");
    env.add_owner_field(&alpha_tasks.join("project.toml"));
    env.add_owner_field(&beta_tasks.join("project.toml"));

    env.ok(&alpha_repo, &["add", "Alpha one"]);
    env.ok(&alpha_repo, &["add", "Alpha two"]);
    env.ok(&beta_repo, &["add", "Beta one"]);
    env.ok(&beta_repo, &["add", "Beta two"]);
    env.ok(&beta_repo, &["add", "Beta three"]);
    env.ok(&beta_repo, &["add", "Beta four"]);
    env.ok(&beta_repo, &["add", "Beta five"]);
    env.ok(&beta_repo, &["add", "Beta six"]);
    env.ok(&beta_repo, &["add", "Beta seven"]);

    let show_b = env.ok(&alpha_repo, &["show", "BET-1"]);
    assert!(show_b.starts_with("BET-1  Beta one\n"), "{show_b}");
    let show_b_json = env.show_json(&alpha_repo, "BET-1");
    assert_eq!(show_b_json["task"]["project"], "beta");
    assert_eq!(show_b_json["task"]["key"], "BET-1");
    let bet1_uid = show_b_json["task"]["uid"].as_str().unwrap().to_string();

    let set_b = env.ok(&alpha_repo, &["set", "BET-1", "title=Beta renamed"]);
    assert_eq!(set_b, "beta/BET-1  Beta renamed\n");
    let set_a = env.ok(&alpha_repo, &["set", "ALF-1", "title=Alpha renamed"]);
    assert_eq!(set_a, "ALF-1  Alpha renamed\n");

    let dep_add = env.ok(&alpha_repo, &["depends", "add", "BET-2", "BET-1"]);
    assert_eq!(dep_add, "beta/BET-2  Beta two\n");
    let dep_add_cross = env.ok(&alpha_repo, &["depends", "add", "BET-3", "ALF-1"]);
    assert_eq!(dep_add_cross, "beta/BET-3  Beta three\n");
    let dep_rm = env.ok(&alpha_repo, &["depends", "remove", "BET-3", "ALF-1"]);
    assert_eq!(dep_rm, "beta/BET-3  Beta three\n");

    let claim_b = env.ok(
        &alpha_repo,
        &[
            "claim", "BET-1", "--uid", &bet1_uid, "--owner", "alice", "--from", "todo", "--to",
            "doing",
        ],
    );
    assert_eq!(claim_b, "beta/BET-1  Beta renamed\n");
    let release_json_str = env.ok(
        &alpha_repo,
        &[
            "release", "BET-1", "--uid", &bet1_uid, "--owner", "alice", "--from", "doing", "--to",
            "todo", "--json",
        ],
    );
    let release_json: Value = serde_json::from_str(&release_json_str).unwrap();
    assert_eq!(release_json["task"]["project"], "beta");
    assert_eq!(release_json["task"]["key"], "BET-1");
    assert_eq!(release_json["task"]["state"], "todo");

    let mv_b = env.ok(&alpha_repo, &["mv", "BET-1", "doing"]);
    assert_eq!(mv_b, "beta/BET-1 -> doing\n");
    let mv_a = env.ok(&alpha_repo, &["mv", "ALF-1", "doing"]);
    assert_eq!(mv_a, "ALF-1 -> doing\n");

    let done_b = env.ok(&alpha_repo, &["done", "BET-1"]);
    assert_eq!(done_b, "beta/BET-1 done\nunblocked beta/BET-2  Beta two\n");
    let done_batch_b = env.ok(&alpha_repo, &["done", "BET-6", "BET-7"]);
    assert_eq!(done_batch_b, "beta/BET-6 done\nbeta/BET-7 done\n");
    let done_a = env.ok(&alpha_repo, &["done", "ALF-1"]);
    assert_eq!(done_a, "ALF-1 done\n");

    let body_path = env.dir.path().join("body.md");
    std::fs::write(&body_path, "Updated from folder A\n").unwrap();
    let edit_b = env.ok(
        &alpha_repo,
        &["edit", "BET-2", "--body-file", body_path.to_str().unwrap()],
    );
    assert_eq!(edit_b, "beta/BET-2\n");
    assert!(
        env.show_json(&alpha_repo, "BET-2")["task"]["body"]
            .as_str()
            .unwrap()
            .contains("Updated from folder A")
    );
    let edit_a = env.ok(
        &alpha_repo,
        &["edit", "ALF-2", "--body-file", body_path.to_str().unwrap()],
    );
    assert_eq!(edit_a, "");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let editor = env.dir.path().join("editor.sh");
        std::fs::write(
            &editor,
            "#!/bin/sh\nprintf '\\nEdited via editor\\n' >> \"$1\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = env
            .cmd(&alpha_repo, &["edit", "BET-3"])
            .env("EDITOR", &editor)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "beta/BET-3\n");
        assert!(
            env.show_json(&alpha_repo, "BET-3")["task"]["body"]
                .as_str()
                .unwrap()
                .contains("Edited via editor")
        );
    }

    let rm_b = env.ok(&alpha_repo, &["rm", "BET-3"]);
    assert_eq!(rm_b, "beta/BET-3 removed\n");
    let rm_a = env.ok(&alpha_repo, &["rm", "ALF-2"]);
    assert_eq!(rm_a, "ALF-2 removed\n");

    let dry_b = env.ok(
        &alpha_repo,
        &["transfer", "BET-4", "--to", "gamma", "--dry-run"],
    );
    assert_eq!(dry_b, "beta/BET-4 -> gamma  Beta four\n");
    let xfer_b = env.ok(&alpha_repo, &["transfer", "BET-4", "--to", "gamma"]);
    assert_eq!(xfer_b, "beta/BET-4 -> gamma/GAM-1  Beta four\n");

    let bet5 = env.show_json(&alpha_repo, "BET-5");
    let bet5_uid = bet5["task"]["uid"].as_str().unwrap();
    let transfers_dir = env.cadet_home.join("transfers");
    std::fs::create_dir_all(&transfers_dir).unwrap();
    let intent = cadet_app::OpenTransfer {
        version: 1,
        uid: bet5_uid.to_string(),
        source_project: "beta".into(),
        source_key: "BET-5".into(),
        source_revision: "rev".into(),
        target_project: "gamma".into(),
        target_is_remote: false,
        reserved_key: None,
        target_key: None,
        target_written_revision: None,
        target_written_text_hash: None,
        target_committed: false,
        source_path: None,
        source_text_hash: None,
        source_text: None,
        dropped_frontmatter_keys: Vec::new(),
        stage: cadet_app::TransferStage::Started,
        state_override: None,
        priority_override: None,
        drop_fields: false,
        with_sub_tasks: false,
        dropped_fields: Vec::new(),
        state_mapped_from: None,
        priority_mapped_from: None,
        batch_uids: Vec::new(),
        target_task: None,
        created_at: "2026-12-26T00:00:00Z".into(),
    };
    std::fs::write(
        transfers_dir.join(format!("{bet5_uid}.json")),
        serde_json::to_string_pretty(&intent).unwrap(),
    )
    .unwrap();
    let cancel_b = env.ok(&alpha_repo, &["transfer", "--cancel", "BET-5"]);
    assert_eq!(cancel_b, "cancelled transfer of beta/BET-5\n");

    let env_plain = env
        .cmd(&beta_repo, &["show", "1"])
        .env("CADET_PROJECT", "alpha")
        .output()
        .unwrap();
    assert!(
        env_plain.status.success(),
        "{}",
        String::from_utf8_lossy(&env_plain.stderr)
    );
    assert!(
        String::from_utf8(env_plain.stdout)
            .unwrap()
            .contains("ALF-1  Alpha renamed")
    );

    let env_show = env
        .cmd(&beta_repo, &["show", "BET-5"])
        .env("CADET_PROJECT", "alpha")
        .output()
        .unwrap();
    assert!(
        env_show.status.success(),
        "{}",
        String::from_utf8_lossy(&env_show.stderr)
    );
    assert!(
        String::from_utf8(env_show.stdout)
            .unwrap()
            .contains("BET-5  Beta five")
    );

    let env_bare_write = env
        .cmd(&beta_repo, &["mv", "BET-5", "doing"])
        .env("CADET_PROJECT", "alpha")
        .output()
        .unwrap();
    assert!(
        env_bare_write.status.success(),
        "{}",
        String::from_utf8_lossy(&env_bare_write.stderr)
    );
    assert_eq!(
        String::from_utf8(env_bare_write.stdout).unwrap(),
        "beta/BET-5 -> doing\n"
    );

    let env_qualified = env
        .cmd(&beta_repo, &["done", "beta/BET-5"])
        .env("CADET_PROJECT", "alpha")
        .output()
        .unwrap();
    assert!(
        env_qualified.status.success(),
        "{}",
        String::from_utf8_lossy(&env_qualified.stderr)
    );
    assert_eq!(
        String::from_utf8(env_qualified.stdout).unwrap(),
        "beta/BET-5 done\n"
    );
}

#[test]
fn folder_without_a_project_resolves_full_and_qualified_keys_and_refuses_plain_numbers() {
    let env = Env::new();
    let (_alpha_tasks, alpha_repo) = env.add_markdown("alpha", "ALF");
    let (_beta_tasks, beta_repo) = env.add_markdown("beta", "BET");
    env.ok(&alpha_repo, &["add", "Alpha task"]);
    env.ok(&beta_repo, &["add", "Beta task"]);
    env.clear_default_project();

    let shown = env.ok(&env.neutral_dir, &["show", "BET-1"]);
    assert!(shown.contains("BET-1  Beta task"), "{shown}");

    let done = env.ok(&env.neutral_dir, &["done", "BET-1"]);
    assert_eq!(done, "beta/BET-1 done\n");

    let qualified = env.ok(&env.neutral_dir, &["mv", "alpha/ALF-1", "doing"]);
    assert_eq!(qualified, "alpha/ALF-1 -> doing\n");

    env.fail(&env.neutral_dir, &["show", "1"], "no default project set");
    env.fail(
        &env.neutral_dir,
        &["show", "Alpha"],
        "no default project set",
    );
    env.fail(&env.neutral_dir, &["ls"], "no default project set");
    env.fail(
        &env.neutral_dir,
        &["show", "NOPE-1"],
        "no project with key prefix `NOPE`",
    );
}

#[test]
fn shared_prefix_in_two_projects_refuses_ambiguously_and_disambiguates_via_current_or_qualified() {
    let env = Env::new();
    let (_three_tasks, three_repo) = env.add_markdown("three", "THR");
    let one_tasks = env.dir.path().join("one-tasks");
    let two_tasks = env.dir.path().join("two-tasks");
    let one_repo = env.dir.path().join("one-repo");
    let two_repo = env.dir.path().join("two-repo");
    std::fs::create_dir_all(&one_tasks).unwrap();
    std::fs::create_dir_all(&two_tasks).unwrap();
    std::fs::create_dir_all(&one_repo).unwrap();
    std::fs::create_dir_all(&two_repo).unwrap();
    let cfg = |id: &str| {
        format!(
            "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"DUP\"\n\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
        )
    };
    std::fs::write(one_tasks.join("project.toml"), cfg("one")).unwrap();
    std::fs::write(two_tasks.join("project.toml"), cfg("two")).unwrap();
    let reg_path = env.cadet_home.join("config.toml");
    let mut reg_raw = std::fs::read_to_string(&reg_path).unwrap();
    reg_raw.push_str(&format!(
        "\n[projects.one]\nbackend = \"markdown\"\npath = \"{}\"\ndirs = [\"{}\"]\n\n[projects.two]\nbackend = \"markdown\"\npath = \"{}\"\ndirs = [\"{}\"]\n",
        one_tasks.display(),
        one_repo.display(),
        two_tasks.display(),
        two_repo.display(),
    ));
    std::fs::write(&reg_path, reg_raw).unwrap();

    env.ok(&one_repo, &["add", "One task"]);
    env.ok(&two_repo, &["add", "Two task"]);

    let err = env.fail(&three_repo, &["show", "DUP-1"], "one/DUP-1");
    assert!(err.contains("two/DUP-1"), "{err}");
    let err_write = env.fail(&three_repo, &["done", "DUP-1"], "one/DUP-1");
    assert!(err_write.contains("two/DUP-1"), "{err_write}");
    let err_flag = env.fail(
        &three_repo,
        &["--project", "three", "show", "DUP-1"],
        "belongs to another project (one, two), not `three`",
    );
    assert!(err_flag.contains("--project one show DUP-1"), "{err_flag}");
    assert!(err_flag.contains("--project two show DUP-1"), "{err_flag}");

    assert!(
        env.ok(&three_repo, &["show", "one/DUP-1"])
            .contains("One task")
    );
    assert_eq!(
        env.ok(&three_repo, &["done", "two/DUP-1"]),
        "two/DUP-1 done\n"
    );

    assert_eq!(env.ok(&one_repo, &["done", "DUP-1"]), "DUP-1 done\n");
    assert!(
        env.ok(&one_repo, &["show", "two/DUP-1"])
            .contains("Two task")
    );

    std::fs::write(two_tasks.join("project.toml"), "broken = [[[").unwrap();
    let shared_unreadable = env.fail(&three_repo, &["mv", "DUP-1", "doing"], "one/DUP-1");
    assert!(
        shared_unreadable.contains("two/DUP-1"),
        "{shared_unreadable}"
    );
    assert_eq!(env.show_json(&one_repo, "DUP-1")["task"]["state"], "done");

    let empty_body = env.dir.path().join("empty.md");
    std::fs::write(&empty_body, "   \n").unwrap();
    let empty_err = env.fail(
        &three_repo,
        &[
            "edit",
            "one/DUP-1",
            "--body-file",
            empty_body.to_str().unwrap(),
        ],
        "cadet edit one/DUP-1",
    );
    assert!(empty_err.contains("one/DUP-1"), "{empty_err}");

    std::fs::write(two_tasks.join("project.toml"), cfg("two")).unwrap();
    env.ok(&three_repo, &["add", "To shared"]);
    env.ok(&three_repo, &["transfer", "THR-1", "--to", "one"]);
    let moved_shared = env.fail(&three_repo, &["done", "THR-1"], "THR-1 moved to one/DUP-2");
    assert!(
        moved_shared.contains("run this command with one/DUP-2"),
        "{moved_shared}"
    );
}

#[test]
fn project_flag_with_foreign_key_refuses_and_gives_working_command() {
    let env = Env::new();
    let (_alpha_tasks, alpha_repo) = env.add_markdown("alpha", "ALF");
    let (_beta_tasks, beta_repo) = env.add_markdown("beta", "BET");
    env.ok(&alpha_repo, &["add", "Alpha task"]);
    env.ok(&beta_repo, &["add", "Beta task"]);

    let err = env.fail(
        &alpha_repo,
        &["--project", "alpha", "show", "BET-1"],
        "belongs to project `beta`, not `alpha`",
    );
    assert!(err.contains("cadet show BET-1"), "{err}");
    assert!(err.contains("cadet --project beta show BET-1"), "{err}");

    assert!(
        env.ok(&alpha_repo, &["show", "BET-1"])
            .contains("Beta task")
    );
    assert!(
        env.ok(&alpha_repo, &["--project", "beta", "show", "BET-1"])
            .contains("Beta task")
    );

    env.fail(
        &alpha_repo,
        &["--project", "alpha", "done", "beta/BET-1"],
        "conflicts with `--project alpha`",
    );

    assert_eq!(
        env.ok(&alpha_repo, &["--project", "alpha", "done", "alpha/ALF-1"]),
        "ALF-1 done\n"
    );

    env.ok(&alpha_repo, &["add", "Alpha second"]);
    env.fail(
        &alpha_repo,
        &["--project", "alpha", "done", "ALF-2", "BET-1"],
        "belongs to project `beta`",
    );
    assert_eq!(env.show_json(&alpha_repo, "ALF-2")["task"]["state"], "todo");

    let (legacy_tasks, legacy_repo) = env.add_markdown("legacy", "OLD");
    env.ok(&legacy_repo, &["add", "Carried task"]);
    let legacy_cfg = std::fs::read_to_string(legacy_tasks.join("project.toml")).unwrap();
    std::fs::write(
        legacy_tasks.join("project.toml"),
        legacy_cfg.replace("prefix = \"OLD\"", "prefix = \"LEG\""),
    )
    .unwrap();
    let (_reused_tasks, _reused_repo) = env.add_markdown("reused", "OLD");
    assert!(
        env.ok(&alpha_repo, &["--project", "legacy", "show", "OLD-1"])
            .contains("Carried task")
    );
}

#[test]
fn moved_key_once_and_twice_follows_from_any_folder_and_names_unique_new_key() {
    let env = Env::new();
    let (_a_tasks, a_repo) = env.add_markdown("a", "A");
    let (_b_tasks, b_repo) = env.add_markdown("b", "B");
    let (_c_tasks, c_repo) = env.add_markdown("c", "C");
    env.ok(&a_repo, &["add", "Traveler"]);
    env.ok(&a_repo, &["add", "Second"]);

    env.ok(&a_repo, &["transfer", "A-1", "--to", "b"]);
    let show_once = env.ok(&c_repo, &["show", "A-1"]);
    assert!(show_once.contains("A-1 is now b/B-1"), "{show_once}");
    assert!(show_once.contains("Traveler"), "{show_once}");

    let err_once = env.fail(&c_repo, &["done", "A-1"], "A-1 moved to b/B-1");
    assert!(err_once.contains("run this command with B-1"), "{err_once}");

    env.ok(&a_repo, &["transfer", "B-1", "--to", "c"]);
    let show_twice = env.ok(&b_repo, &["show", "A-1"]);
    assert!(show_twice.contains("A-1 is now c/C-1"), "{show_twice}");
    assert!(show_twice.contains("Traveler"), "{show_twice}");

    env.clear_default_project();
    let show_no_proj = env.ok(&env.neutral_dir, &["show", "A-1"]);
    assert!(show_no_proj.contains("A-1 is now c/C-1"), "{show_no_proj}");
    let err_twice = env.fail(&env.neutral_dir, &["set", "A-1", "title=No"], "c/C-1");
    assert!(
        err_twice.contains("run this command with C-1"),
        "{err_twice}"
    );

    let (old_tasks, old_repo) = env.add_markdown("legacy", "OLD");
    let (_new_tasks, new_repo) = env.add_markdown("fresh", "FRS");
    env.ok(&old_repo, &["add", "Moved out"]);
    env.ok(&old_repo, &["transfer", "OLD-1", "--to", "c"]);
    let legacy_cfg = std::fs::read_to_string(old_tasks.join("project.toml")).unwrap();
    std::fs::write(
        old_tasks.join("project.toml"),
        legacy_cfg.replace("prefix = \"OLD\"", "prefix = \"LEG\""),
    )
    .unwrap();
    let (_reused_tasks, reused_repo) = env.add_markdown("reused", "OLD");
    env.ok(&reused_repo, &["add", "Reused old prefix task"]);
    let from_legacy = env.ok(&old_repo, &["show", "OLD-1"]);
    assert!(
        from_legacy.contains("OLD-1 is now c/C-2"),
        "current project's transfer record must win: {from_legacy}"
    );
    let from_fresh = env.ok(&new_repo, &["show", "OLD-1"]);
    assert!(
        from_fresh.contains("Reused old prefix task"),
        "{from_fresh}"
    );
}

#[test]
fn multi_key_commands_refuse_mixed_projects_before_changing_anything() {
    let env = Env::new();
    let (_alpha_tasks, alpha_repo) = env.add_markdown("alpha", "ALF");
    let (_beta_tasks, beta_repo) = env.add_markdown("beta", "BET");
    let (_gamma_tasks, _gamma_repo) = env.add_markdown("gamma", "GAM");
    env.ok(&alpha_repo, &["add", "Alpha one"]);
    env.ok(&beta_repo, &["add", "Beta one"]);

    env.fail(
        &alpha_repo,
        &["transfer", "ALF-1", "BET-1", "--to", "gamma"],
        "keys belong to different projects",
    );
    assert_eq!(
        env.show_json(&alpha_repo, "ALF-1")["task"]["project"],
        "alpha"
    );
    assert_eq!(
        env.show_json(&alpha_repo, "BET-1")["task"]["project"],
        "beta"
    );

    env.fail(
        &alpha_repo,
        &["done", "ALF-1", "BET-1"],
        "keys belong to different projects",
    );
    assert_eq!(env.show_json(&alpha_repo, "ALF-1")["task"]["state"], "todo");
    assert_eq!(env.show_json(&alpha_repo, "BET-1")["task"]["state"], "todo");

    env.fail(
        &alpha_repo,
        &["done", "BET-1", ""],
        "a task argument is empty",
    );
    assert_eq!(env.show_json(&alpha_repo, "BET-1")["task"]["state"], "todo");

    env.fail(
        &alpha_repo,
        &["done", "BET-1", "1"],
        "keys belong to different projects",
    );
    assert_eq!(env.show_json(&alpha_repo, "ALF-1")["task"]["state"], "todo");
    assert_eq!(env.show_json(&alpha_repo, "BET-1")["task"]["state"], "todo");

    env.fail(
        &alpha_repo,
        &["rm", "ALF-1", "BET-1"],
        "keys belong to different projects",
    );
    assert_eq!(env.show_json(&alpha_repo, "ALF-1")["task"]["key"], "ALF-1");
    assert_eq!(env.show_json(&alpha_repo, "BET-1")["task"]["key"], "BET-1");
}

#[test]
fn plain_number_that_exists_in_both_projects_always_acts_on_current_project() {
    let env = Env::new();
    let (_alpha_tasks, alpha_repo) = env.add_markdown("alpha", "ALF");
    let (_beta_tasks, beta_repo) = env.add_markdown("beta", "BET");
    env.ok(&alpha_repo, &["add", "Alpha one"]);
    env.ok(&beta_repo, &["add", "Beta one"]);

    assert!(env.ok(&alpha_repo, &["show", "1"]).contains("ALF-1"));
    assert_eq!(env.ok(&alpha_repo, &["done", "1"]), "ALF-1 done\n");
    assert_eq!(env.show_json(&alpha_repo, "ALF-1")["task"]["state"], "done");
    assert_eq!(env.show_json(&alpha_repo, "BET-1")["task"]["state"], "todo");

    assert!(env.ok(&beta_repo, &["show", "1"]).contains("BET-1"));
    assert_eq!(env.ok(&beta_repo, &["done", "1"]), "BET-1 done\n");
    assert_eq!(env.show_json(&beta_repo, "BET-1")["task"]["state"], "done");
}

#[test]
fn unreadable_current_project_refuses_to_guess_another_project() {
    let env = Env::new();
    let (alpha_tasks, alpha_repo) = env.add_markdown("alpha", "ALF");
    let (_beta_tasks, beta_repo) = env.add_markdown("beta", "BET");
    let (db_path, db_repo) = env.add_local_db("ldb", "LDB");
    env.ok(&alpha_repo, &["add", "Alpha task"]);
    env.ok(&beta_repo, &["add", "Beta task"]);
    env.ok(&db_repo, &["add", "Local db task"]);

    let saved_alpha = std::fs::read_to_string(alpha_tasks.join("project.toml")).unwrap();
    std::fs::write(alpha_tasks.join("project.toml"), "broken = [[[").unwrap();
    env.fail(
        &alpha_repo,
        &["show", "BET-1"],
        "cannot check whether BET-1 belongs to current project `alpha`",
    );
    env.fail(
        &alpha_repo,
        &["done", "BET-1"],
        "cannot check whether BET-1 belongs to current project `alpha`",
    );
    assert_eq!(env.show_json(&beta_repo, "BET-1")["task"]["state"], "todo");

    assert!(
        env.ok(&alpha_repo, &["show", "beta/BET-1"])
            .contains("Beta task")
    );
    assert_eq!(
        env.ok(&alpha_repo, &["--project", "beta", "mv", "BET-1", "doing"]),
        "BET-1 -> doing\n"
    );
    std::fs::write(alpha_tasks.join("project.toml"), saved_alpha).unwrap();

    let xfer_path = alpha_tasks.join("transferred");
    std::fs::write(&xfer_path, "not a directory").unwrap();
    env.fail(
        &alpha_repo,
        &["done", "BET-1"],
        "cannot check whether BET-1 belongs to current project `alpha`",
    );
    std::fs::remove_file(&xfer_path).unwrap();

    #[cfg(unix)]
    if let Some(_locked) = LockedDir::lock(alpha_tasks.join("transferred")) {
        env.fail(
            &alpha_repo,
            &["done", "BET-1"],
            "cannot check whether BET-1 belongs to current project `alpha`",
        );
    }

    std::fs::write(&db_path, b"not a sqlite database").unwrap();
    env.fail(
        &db_repo,
        &["done", "BET-1"],
        "cannot check whether BET-1 belongs to current project `ldb`",
    );

    let reg_path = env.cadet_home.join("config.toml");
    let mut reg_raw = std::fs::read_to_string(&reg_path).unwrap();
    reg_raw = reg_raw.replace("default = \"alpha\"", "default = \"rem\"");
    reg_raw.push_str("\n[projects.rem]\nbackend = \"remote\"\nurl = \"http://127.0.0.1:1\"\n");
    std::fs::write(&reg_path, reg_raw).unwrap();
    let rem_err = env.fail(
        &env.neutral_dir,
        &["done", "BET-1"],
        "cannot check whether BET-1 belongs to current project `rem`",
    );
    assert!(rem_err.contains("beta/BET-1"), "{rem_err}");
    assert_eq!(env.show_json(&beta_repo, "BET-1")["task"]["state"], "doing");
}

#[test]
fn broken_third_project_does_not_break_valid_projects_and_is_named_when_key_not_found() {
    let env = Env::new();
    let (_alpha_tasks, alpha_repo) = env.add_markdown("alpha", "ALF");
    let (_beta_tasks, beta_repo) = env.add_markdown("beta", "BET");
    env.ok(&alpha_repo, &["add", "Alpha task"]);
    env.ok(&beta_repo, &["add", "Beta task"]);

    let broken_tasks = env.dir.path().join("broken-tasks");
    std::fs::create_dir_all(&broken_tasks).unwrap();
    std::fs::write(broken_tasks.join("project.toml"), "broken = [[[").unwrap();
    let reg_path = env.cadet_home.join("config.toml");
    let mut reg_raw = std::fs::read_to_string(&reg_path).unwrap();
    reg_raw.push_str(&format!(
        "\n[projects.broken]\nbackend = \"markdown\"\npath = \"{}\"\n",
        broken_tasks.display()
    ));
    std::fs::write(&reg_path, reg_raw).unwrap();

    let own_done = env.run(&alpha_repo, &["done", "ALF-1"]);
    assert!(own_done.status.success());
    assert_eq!(String::from_utf8(own_done.stdout).unwrap(), "ALF-1 done\n");
    assert!(
        !String::from_utf8(own_done.stderr)
            .unwrap()
            .contains("broken")
    );

    let foreign_show = env.run(&alpha_repo, &["show", "BET-1"]);
    assert!(foreign_show.status.success());
    assert!(
        !String::from_utf8(foreign_show.stderr)
            .unwrap()
            .contains("broken")
    );

    let foreign_done = env.run(&alpha_repo, &["done", "BET-1"]);
    assert!(foreign_done.status.success());
    assert_eq!(
        String::from_utf8(foreign_done.stdout).unwrap(),
        "beta/BET-1 done\n"
    );
    let foreign_stderr = String::from_utf8(foreign_done.stderr).unwrap();
    assert!(
        foreign_stderr.contains("could not check project(s) for prefix `BET`: broken"),
        "{foreign_stderr}"
    );

    let qual_mv = env.run(&alpha_repo, &["mv", "beta/BET-1", "doing"]);
    assert!(qual_mv.status.success());
    assert!(
        !String::from_utf8(qual_mv.stderr)
            .unwrap()
            .contains("broken")
    );

    let err = env.fail(&alpha_repo, &["show", "BRK-1"], "no task with key BRK-1");
    assert!(err.contains("could not read project(s): broken"), "{err}");

    env.clear_default_project();
    let err_no_proj = env.fail(
        &env.neutral_dir,
        &["show", "BRK-1"],
        "could not read project(s): broken",
    );
    assert!(
        err_no_proj.contains("no task with key BRK-1"),
        "{err_no_proj}"
    );
}

#[test]
fn corrupt_index_refuses_foreign_lookup_instead_of_silently_ignoring_cached_projects() {
    let env = Env::new();
    let (_alpha_tasks, alpha_repo) = env.add_markdown("alpha", "ALF");
    let (_beta_tasks, beta_repo) = env.add_markdown("beta", "BET");
    env.ok(&alpha_repo, &["add", "Alpha task"]);
    env.ok(&beta_repo, &["add", "Beta task"]);

    let reg_path = env.cadet_home.join("config.toml");
    let mut reg_raw = std::fs::read_to_string(&reg_path).unwrap();
    reg_raw.push_str(
        "\n[sources.studio]\ntype = \"cadet\"\nurl = \"http://127.0.0.1:1\"\ntoken_env = \"TEST_SOURCE_TOKEN\"\n",
    );
    std::fs::write(&reg_path, reg_raw).unwrap();

    let index_path = env.cadet_home.join("index.db");
    std::fs::write(&index_path, b"not a sqlite database").unwrap();
    let err = env.fail(&alpha_repo, &["done", "BET-1"], "index.db");
    assert!(err.contains("cannot open"), "{err}");
    std::fs::remove_file(&index_path).unwrap();
    assert_eq!(env.show_json(&beta_repo, "BET-1")["task"]["state"], "todo");
}

#[test]
fn unreachable_source_does_not_break_local_project_and_cached_source_key_resolves_offline() {
    let env = Env::new();
    let (_alpha_tasks, alpha_repo) = env.add_markdown("alpha", "ALF");
    env.ok(&alpha_repo, &["add", "Local task"]);

    let reg_path = env.cadet_home.join("config.toml");
    let mut reg_raw = std::fs::read_to_string(&reg_path).unwrap();
    reg_raw.push_str(
        "\n[sources.studio]\ntype = \"cadet\"\nurl = \"http://127.0.0.1:1\"\ntoken_env = \"TEST_SOURCE_TOKEN\"\n",
    );
    std::fs::write(&reg_path, reg_raw).unwrap();

    let index = SqliteIndex::open(&env.cadet_home.join("index.db")).unwrap();
    let now_ms = 1_766_700_000_000_i64;
    index
        .record_listing("studio", "http://127.0.0.1:1", &["work".into()], now_ms)
        .unwrap();
    index
        .bind_source(
            "studio/work",
            "remote:http://127.0.0.1:1/v1/projects/work",
            None,
        )
        .unwrap();
    index
        .cache_project_config(
            "studio/work",
            "[project]\nid = \"work\"\nname = \"Work\"\nprefix = \"WRK\"\n\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
        )
        .unwrap();
    let task = Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("WRK", 1),
        title: "Cached remote task".into(),
        state: "todo".into(),
        created: jiff::Timestamp::UNIX_EPOCH,
        updated: jiff::Timestamp::UNIX_EPOCH,
        due: None,
        priority: Priority::Normal,
        tags: Vec::new(),
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: BTreeMap::new(),
        body: String::new(),
    };
    index.cache_tasks("studio/work", &[task]).unwrap();
    index.record_sync("studio/work", now_ms).unwrap();
    drop(index);

    assert_eq!(env.ok(&alpha_repo, &["done", "ALF-1"]), "ALF-1 done\n");

    let show_out = env
        .cmd(&alpha_repo, &["show", "WRK-1"])
        .env("TEST_SOURCE_TOKEN", "dummy")
        .output()
        .unwrap();
    assert!(
        show_out.status.success(),
        "{}",
        String::from_utf8_lossy(&show_out.stderr)
    );
    let show_stdout = String::from_utf8(show_out.stdout).unwrap();
    let show_stderr = String::from_utf8(show_out.stderr).unwrap();
    assert!(
        show_stdout.contains("WRK-1  Cached remote task"),
        "{show_stdout}"
    );
    assert!(
        show_stderr.contains("source `studio` is unreachable"),
        "{show_stderr}"
    );

    let show_qual = env
        .cmd(&alpha_repo, &["show", "studio/work/WRK-1"])
        .env("TEST_SOURCE_TOKEN", "dummy")
        .output()
        .unwrap();
    assert!(
        show_qual.status.success(),
        "{}",
        String::from_utf8_lossy(&show_qual.stderr)
    );
    assert!(
        String::from_utf8(show_qual.stdout)
            .unwrap()
            .contains("WRK-1  Cached remote task")
    );

    let write_out = env
        .cmd(&alpha_repo, &["done", "WRK-1"])
        .env("TEST_SOURCE_TOKEN", "dummy")
        .output()
        .unwrap();
    assert!(!write_out.status.success());
    let write_stderr = String::from_utf8(write_out.stderr).unwrap();
    assert!(
        write_stderr.contains("source `studio` is unreachable")
            && write_stderr.contains("nothing was changed"),
        "{write_stderr}"
    );
}

#[test]
fn current_markdown_project_live_task_with_foreign_prefix_refuses_ambiguously() {
    let env = Env::new();
    let (cur_tasks, cur_repo) = env.add_markdown("cur", "CUR");
    let (_old_tasks, old_repo) = env.add_markdown("old", "OLD");
    env.ok(&old_repo, &["add", "Old project task"]);

    let carried_uid = TaskUid::generate();
    std::fs::write(
        cur_tasks.join("OLD-1.md"),
        format!(
            "---\nuid: {}\nkey: OLD-1\ntitle: Carried in cur\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n",
            carried_uid.as_str()
        ),
    )
    .unwrap();

    for args in [
        vec!["show", "OLD-1"],
        vec!["set", "OLD-1", "title=Should not change"],
        vec!["done", "OLD-1"],
        vec!["rm", "OLD-1"],
    ] {
        let err = env.fail(&cur_repo, &args, "OLD-1 matches multiple projects");
        assert!(err.contains("cur/OLD-1"), "{err}");
        assert!(err.contains("old/OLD-1"), "{err}");
    }

    assert_eq!(
        env.show_json(&cur_repo, "cur/OLD-1")["task"]["title"],
        "Carried in cur"
    );
    assert_eq!(
        env.show_json(&cur_repo, "cur/OLD-1")["task"]["state"],
        "todo"
    );
    assert_eq!(
        env.show_json(&old_repo, "OLD-1")["task"]["title"],
        "Old project task"
    );
    assert_eq!(env.show_json(&old_repo, "OLD-1")["task"]["state"], "todo");

    std::fs::write(
        cur_tasks.join("OLD-2.md"),
        "---\nkey: OLD-2\ntitle: Unadopted dropped file\nstate: todo\n---\n",
    )
    .unwrap();
    let unadopted_err = env.fail(
        &cur_repo,
        &["show", "OLD-2"],
        "OLD-2 matches multiple projects",
    );
    assert!(
        unadopted_err.contains("cur/OLD-2") && unadopted_err.contains("old/OLD-2"),
        "{unadopted_err}"
    );
    std::fs::remove_file(cur_tasks.join("OLD-2.md")).unwrap();

    let lone_uid = TaskUid::generate();
    std::fs::write(
        cur_tasks.join("LONE-1.md"),
        format!(
            "---\nuid: {}\nkey: LONE-1\ntitle: Unique carried task\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n",
            lone_uid.as_str()
        ),
    )
    .unwrap();
    assert!(
        env.ok(&cur_repo, &["show", "LONE-1"])
            .contains("Unique carried task")
    );
    assert_eq!(env.ok(&cur_repo, &["done", "LONE-1"]), "LONE-1 done\n");

    let old2_tasks = env.dir.path().join("old2-tasks");
    std::fs::create_dir_all(&old2_tasks).unwrap();
    std::fs::write(
        old2_tasks.join("project.toml"),
        "[project]\nid = \"old2\"\nname = \"Old2\"\nprefix = \"OLD\"\n\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    env.ok(
        &env.neutral_dir,
        &[
            "project",
            "add",
            "old2",
            "--backend",
            "markdown",
            "--path",
            old2_tasks.to_str().unwrap(),
            "--force",
        ],
    );
    let multi_err = env.fail(
        &cur_repo,
        &["show", "OLD-1"],
        "OLD-1 matches multiple projects",
    );
    assert!(
        multi_err.contains("cur/OLD-1")
            && multi_err.contains("old/OLD-1")
            && multi_err.contains("old2/OLD-1"),
        "{multi_err}"
    );

    assert!(
        env.ok(&cur_repo, &["show", "cur/OLD-1"])
            .contains("Carried in cur")
    );
    assert!(
        env.ok(&cur_repo, &["--project", "cur", "show", "OLD-1"])
            .contains("Carried in cur")
    );
    assert_eq!(env.ok(&cur_repo, &["done", "cur/OLD-1"]), "OLD-1 done\n");
    assert_eq!(
        env.show_json(&cur_repo, "cur/OLD-1")["task"]["state"],
        "done"
    );
    assert_eq!(env.show_json(&old_repo, "OLD-1")["task"]["state"], "todo");
    assert_eq!(
        env.ok(&cur_repo, &["--project", "cur", "rm", "OLD-1"]),
        "OLD-1 removed\n"
    );
    assert_eq!(
        env.show_json(&old_repo, "OLD-1")["task"]["title"],
        "Old project task"
    );
    assert_eq!(env.show_json(&old_repo, "OLD-1")["task"]["state"], "todo");

    env.ok(&env.neutral_dir, &["project", "rm", "old2"]);
    #[cfg(unix)]
    if let Some(_locked) = LockedFile::lock(
        cur_tasks.join("LOCKED-1.md"),
        "---\nkey: OLD-1\ntitle: Locked\nstate: todo\n---\n",
    ) {
        env.fail(
            &cur_repo,
            &["rm", "OLD-1"],
            "cannot check whether OLD-1 belongs to current project `cur`",
        );
        assert_eq!(
            env.show_json(&old_repo, "OLD-1")["task"]["title"],
            "Old project task"
        );
    }
}

#[test]
fn current_local_db_project_live_task_with_foreign_prefix_refuses_ambiguously() {
    let env = Env::new();
    let (db_path, cur_repo) = env.add_local_db("curdb", "OLD");
    env.ok(&cur_repo, &["add", "Carried in local db"]);

    let cfg_path = db_path.with_extension("toml");
    let cfg = std::fs::read_to_string(&cfg_path).unwrap();
    let updated_cfg = cfg.replace("prefix = \"OLD\"", "prefix = \"CUR\"");
    assert_ne!(cfg, updated_cfg);
    std::fs::write(&cfg_path, updated_cfg).unwrap();

    let (_old_tasks, old_repo) = env.add_markdown("old", "OLD");
    env.ok(&old_repo, &["add", "Old project task"]);

    for args in [
        vec!["show", "OLD-1"],
        vec!["set", "OLD-1", "title=Should not change"],
        vec!["done", "OLD-1"],
        vec!["rm", "OLD-1"],
    ] {
        let err = env.fail(&cur_repo, &args, "OLD-1 matches multiple projects");
        assert!(err.contains("curdb/OLD-1"), "{err}");
        assert!(err.contains("old/OLD-1"), "{err}");
    }

    assert_eq!(
        env.show_json(&cur_repo, "curdb/OLD-1")["task"]["title"],
        "Carried in local db"
    );
    assert_eq!(
        env.show_json(&cur_repo, "curdb/OLD-1")["task"]["state"],
        "todo"
    );
    assert_eq!(
        env.show_json(&old_repo, "OLD-1")["task"]["title"],
        "Old project task"
    );
    assert_eq!(env.show_json(&old_repo, "OLD-1")["task"]["state"], "todo");

    assert!(
        env.ok(&cur_repo, &["show", "curdb/OLD-1"])
            .contains("Carried in local db")
    );
    assert!(
        env.ok(&cur_repo, &["--project", "curdb", "show", "OLD-1"])
            .contains("Carried in local db")
    );
    assert_eq!(env.ok(&cur_repo, &["done", "curdb/OLD-1"]), "OLD-1 done\n");
    assert_eq!(
        env.show_json(&cur_repo, "curdb/OLD-1")["task"]["state"],
        "done"
    );
    assert_eq!(env.show_json(&old_repo, "OLD-1")["task"]["state"], "todo");
    assert_eq!(
        env.ok(&cur_repo, &["--project", "curdb", "rm", "OLD-1"]),
        "OLD-1 removed\n"
    );
    assert_eq!(
        env.show_json(&old_repo, "OLD-1")["task"]["title"],
        "Old project task"
    );
    assert_eq!(env.show_json(&old_repo, "OLD-1")["task"]["state"], "todo");
}

#[test]
fn depends_outside_current_project_requires_full_key_or_uid_for_remove() {
    let env = Env::new();
    let (_cur_tasks, cur_repo) = env.add_markdown("cur", "CUR");
    let (_wrk_tasks, wrk_repo) = env.add_markdown("wrk", "WRK");
    env.ok(&cur_repo, &["add", "Current one"]);
    env.ok(&cur_repo, &["add", "Current two"]);
    env.ok(&wrk_repo, &["add", "Work one"]);
    env.ok(&wrk_repo, &["add", "Work two"]);

    for args in [
        vec!["depends", "add", "WRK-1", "2"],
        vec!["depends", "add", "WRK-1", "Work two"],
        vec!["depends", "add", "wrk/WRK-1", "2"],
    ] {
        let err = env.fail(&cur_repo, &args, "outside the current project");
        assert!(err.contains("full key"), "{err}");
    }
    assert_eq!(
        env.show_json(&wrk_repo, "WRK-1")["task"]["depends_on"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    assert_eq!(
        env.ok(&cur_repo, &["depends", "add", "WRK-1", "WRK-2"]),
        "wrk/WRK-1  Work one\n"
    );
    assert_eq!(
        env.ok(&cur_repo, &["depends", "add", "WRK-1", "CUR-2"]),
        "wrk/WRK-1  Work one\n"
    );
    assert_eq!(
        env.show_json(&wrk_repo, "WRK-1")["task"]["depends_on"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    for args in [
        vec!["depends", "remove", "WRK-1", "2"],
        vec!["depends", "remove", "WRK-1", "Work two"],
        vec!["depends", "remove", "wrk/WRK-1", "2"],
    ] {
        let err = env.fail(&cur_repo, &args, "outside the current project");
        assert!(err.contains("full key") && err.contains("UID"), "{err}");
    }
    assert_eq!(
        env.show_json(&wrk_repo, "WRK-1")["task"]["depends_on"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let cur2_uid = env.show_json(&cur_repo, "CUR-2")["task"]["uid"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        env.ok(&cur_repo, &["depends", "remove", "WRK-1", "WRK-2"]),
        "wrk/WRK-1  Work one\n"
    );
    assert_eq!(
        env.ok(&cur_repo, &["depends", "remove", "WRK-1", &cur2_uid]),
        "wrk/WRK-1  Work one\n"
    );
    assert_eq!(
        env.show_json(&wrk_repo, "WRK-1")["task"]["depends_on"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    assert_eq!(
        env.ok(
            &cur_repo,
            &["--project", "wrk", "depends", "add", "WRK-1", "2"]
        ),
        "WRK-1  Work one\n"
    );
    assert_eq!(
        env.ok(
            &cur_repo,
            &["--project", "wrk", "depends", "remove", "WRK-1", "2"]
        ),
        "WRK-1  Work one\n"
    );
}

#[test]
fn third_project_refuses_when_another_known_project_holds_cached_live_key() {
    let env = Env::new();
    let (aaa_tasks, aaa_repo) = env.add_markdown("aaa", "OLD");
    env.ok(&aaa_repo, &["add", "Alpha old task"]);
    let aaa_cfg = std::fs::read_to_string(aaa_tasks.join("project.toml")).unwrap();
    std::fs::write(
        aaa_tasks.join("project.toml"),
        aaa_cfg.replace("prefix = \"OLD\"", "prefix = \"AAA\""),
    )
    .unwrap();

    let (_bbb_tasks, bbb_repo) = env.add_markdown("bbb", "OLD");
    env.ok(&bbb_repo, &["add", "Beta old task"]);

    let (_ccc_tasks, ccc_repo) = env.add_markdown("ccc", "CCC");
    env.ok(&ccc_repo, &["add", "Gamma task"]);

    for args in [
        vec!["show", "OLD-1"],
        vec!["done", "OLD-1"],
        vec!["rm", "OLD-1"],
    ] {
        let err = env.fail(&ccc_repo, &args, "OLD-1 matches multiple projects");
        assert!(err.contains("aaa/OLD-1"), "{err}");
        assert!(err.contains("bbb/OLD-1"), "{err}");
    }
    assert_eq!(
        env.show_json(&aaa_repo, "aaa/OLD-1")["task"]["state"],
        "todo"
    );
    assert_eq!(
        env.show_json(&bbb_repo, "bbb/OLD-1")["task"]["state"],
        "todo"
    );

    env.ok(&env.neutral_dir, &["project", "rm", "aaa"]);
    assert_eq!(env.ok(&ccc_repo, &["done", "OLD-1"]), "bbb/OLD-1 done\n");
    assert_eq!(env.show_json(&bbb_repo, "OLD-1")["task"]["state"], "done");
}

#[test]
fn unsynced_listed_source_project_counts_as_unreadable_and_warns_on_foreign_write() {
    let env = Env::new();
    let (_alpha_tasks, alpha_repo) = env.add_markdown("alpha", "ALF");
    let (_beta_tasks, beta_repo) = env.add_markdown("beta", "BET");
    env.ok(&alpha_repo, &["add", "Alpha task"]);
    env.ok(&beta_repo, &["add", "Beta task"]);

    let reg_path = env.cadet_home.join("config.toml");
    let mut reg_raw = std::fs::read_to_string(&reg_path).unwrap();
    reg_raw.push_str(
        "\n[sources.studio]\ntype = \"cadet\"\nurl = \"http://127.0.0.1:1\"\ntoken_env = \"TEST_SOURCE_TOKEN\"\n",
    );
    std::fs::write(&reg_path, reg_raw).unwrap();

    let index = SqliteIndex::open(&env.cadet_home.join("index.db")).unwrap();
    index
        .record_listing(
            "studio",
            "http://127.0.0.1:1",
            &["unsynced".into()],
            1_766_700_000_000,
        )
        .unwrap();
    drop(index);

    let show_out = env.run(&alpha_repo, &["show", "BET-1"]);
    assert!(show_out.status.success());
    assert!(
        !String::from_utf8(show_out.stderr)
            .unwrap()
            .contains("studio/unsynced")
    );

    let write_out = env.run(&alpha_repo, &["done", "BET-1"]);
    assert!(write_out.status.success());
    assert_eq!(
        String::from_utf8(write_out.stdout).unwrap(),
        "beta/BET-1 done\n"
    );
    let write_err = String::from_utf8(write_out.stderr).unwrap();
    assert!(
        write_err.contains("could not check project(s) for prefix `BET`: studio/unsynced"),
        "{write_err}"
    );

    let missing_err = env.fail(
        &alpha_repo,
        &["show", "UNK-1"],
        "could not read project(s): studio/unsynced",
    );
    assert!(
        missing_err.contains("no task with key UNK-1"),
        "{missing_err}"
    );
}
