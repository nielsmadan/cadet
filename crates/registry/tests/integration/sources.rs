use cadet_registry::{BackendKind, CadetSource, Project, ProjectRename, Registry};
use std::path::Path;

fn load(home: &Path, config: &str) -> Registry {
    std::fs::write(home.join("config.toml"), config).unwrap();
    Registry::load_from(home.to_path_buf()).unwrap()
}

fn saved(home: &Path) -> String {
    std::fs::read_to_string(home.join("config.toml")).unwrap()
}

fn source(url: &str) -> CadetSource {
    CadetSource::cadet(url)
}

const LOCAL: &str = "[projects.notes]\npath = \"/tmp/notes\"\n";

#[test]
fn a_bad_source_leaves_local_projects_and_other_sources_usable() {
    let cases = [
        ("type = \"bad type\"", "invalid source `type`"),
        ("type = \"\"", "invalid source `type`"),
        (
            "type = \"cadet\"\nurl = \"http://h\"\naccount = \"  \"",
            "`account` must be a non-empty string",
        ),
        ("url = \"http://h\"", "missing `type`"),
        ("type = \"cadet\"", "missing `url`"),
        ("type = \"cadet\"\nurl = \"h\"", "invalid `url`"),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nprojects = []",
            "non-empty list",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nprojects = [\"a/b\"]",
            "invalid project pattern `a/b`",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nexclude = [\"a/b\"]",
            "invalid project pattern `a/b`",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nexclude = \"notes\"",
            "`exclude` must be a list",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\ntoken_env = \"A B\"",
            "environment variable",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\ntoken = \"hush\"",
            "cadet source token bad",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nrename = \"work\"",
            "`rename` must be a table",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nrename.work.prefix = \"  \"",
            "`rename.work`: `prefix` must not be empty",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nrename.work.prefix = \"own/OWN\"",
            "use a prefix without `/`, whitespace or control characters",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nrename.work.prefix = \"DAY PLAN\"",
            "use a prefix without `/`, whitespace or control characters",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nrename.work.prefix = \"DAY\\u001BPLAN\"",
            "use a prefix without `/`, whitespace or control characters",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nrename.work.name = 1",
            "`rename.work`: `name` must be a string",
        ),
        (
            "type = \"cadet\"\nurl = \"http://h\"\nrename.\"a/b\".prefix = \"A\"",
            "invalid project id",
        ),
    ];
    for (entry, expected) in cases {
        let home = tempfile::tempdir().unwrap();
        let reg = load(
            home.path(),
            &format!(
                "{LOCAL}\n[sources.bad]\n{entry}\n\n[sources.good]\ntype = \"cadet\"\nurl = \"HTTPS://Good.example/\"\n"
            ),
        );
        assert!(reg.find("notes").is_some());
        assert_eq!(
            reg.source("good").unwrap().endpoint(),
            "https://good.example"
        );
        let err = reg.source("bad").unwrap_err();
        assert!(err.contains("source `bad`"), "{err}");
        assert!(err.contains(expected), "{entry}: {err}");
        assert!(!err.contains("hush"), "{err}");
    }
}

#[test]
fn a_sources_key_of_the_wrong_shape_is_reported_only_when_a_source_is_asked_for() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = load(home.path(), &format!("sources = 3\n{LOCAL}"));
    assert!(reg.find("notes").is_some());
    let err = reg.source("studio").unwrap_err();
    assert!(err.contains("[sources.<name>]"), "{err}");
    let err = reg
        .update(|reg| reg.put_source("studio", &source("http://h"), false))
        .unwrap_err();
    assert!(err.contains("[sources.<name>]"), "{err}");
    assert!(saved(home.path()).starts_with("sources = 3"));
}

#[test]
fn a_source_project_is_built_from_its_source() {
    let home = tempfile::tempdir().unwrap();
    let reg = load(
        home.path(),
        "[sources.studio]\ntype = \"cadet\"\nurl = \"http://h:1\"\nprojects = [\"fleet\"]\ntoken_env = \"T\"\n",
    );
    let project = reg.source_project("studio", "fleet").unwrap();
    assert_eq!(project.id, "studio/fleet");
    assert_eq!(project.backend, BackendKind::Remote);
    assert_eq!(project.remote_id(), "fleet");
    assert_eq!(project.location(), "remote:http://h:1/v1/projects/fleet");
    assert_eq!(project.token_env.as_deref(), Some("T"));
    assert_eq!(project.source.as_deref(), Some("studio"));
    assert!(reg.projects.is_empty());

    let err = reg.source_project("studio", "notes").unwrap_err();
    assert!(err.contains("limited to fleet"), "{err}");
}

#[test]
fn edits_keep_comments_and_keys_this_version_does_not_know() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = load(
        home.path(),
        "# mine\n[sources.studio]\ntype = \"cadet\" # kind\nurl = \"http://old\"\ncolour = \"red\"\nprojects = [\"a\"]\n\n[sources.todo]\ntype = \"unheard-of\"\n",
    );
    reg.update(|reg| reg.put_source("studio", &source("http://new"), true))
        .unwrap();
    let text = saved(home.path());
    for kept in [
        "# mine",
        "# kind",
        "colour = \"red\"",
        "url = \"http://new\"",
        "type = \"unheard-of\"",
    ] {
        assert!(text.contains(kept), "{kept}: {text}");
    }
    assert_eq!(reg.source("studio").unwrap().projects, None);

    reg.update(|reg| Ok(reg.remove_source("studio"))).unwrap();
    let text = saved(home.path());
    assert!(!text.contains("[sources.studio]"), "{text}");
    assert!(text.contains("[sources.todo]"), "{text}");
}

#[test]
fn a_source_can_be_added_beside_inline_sources_and_to_an_empty_home() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = load(
        home.path(),
        "sources = { a = { type = \"cadet\", url = \"http://a\" } }\n",
    );
    reg.update(|reg| reg.put_source("b", &source("http://b"), false))
        .unwrap();
    let reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    assert_eq!(reg.source("a").unwrap().endpoint(), "http://a");
    assert_eq!(reg.source("b").unwrap().endpoint(), "http://b");

    let fresh = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(fresh.path().to_path_buf()).unwrap();
    reg.update(|reg| reg.put_source("studio", &source("http://h"), false))
        .unwrap();
    assert_eq!(
        saved(fresh.path()),
        "[sources.studio]\ntype = \"cadet\"\nurl = \"http://h\"\n"
    );
}

#[test]
fn a_name_already_used_by_a_source_or_by_local_ids_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = load(home.path(), "[projects.\"studio/fleet\"]\npath = \"/t\"\n");
    let mut put = |name: &str| {
        reg.update(|reg| reg.put_source(name, &source("http://h"), false))
            .unwrap_err()
    };
    assert!(put("studio").contains("studio/fleet"));
    assert!(put("a/b").contains("invalid source name"));

    reg.update(|reg| reg.put_source("other", &source("http://h"), false))
        .unwrap();
    let again = reg.update(|reg| reg.put_source("other", &source("http://i"), false));
    assert!(again.unwrap_err().contains("already exists"));
    assert!(
        reg.check_new_id("other/x")
            .unwrap_err()
            .contains("source `other`")
    );
    assert!(reg.check_new_id("else/x").is_ok());
}

#[test]
fn a_local_project_wins_over_a_source_project_of_the_same_id() {
    let home = tempfile::tempdir().unwrap();
    let reg = load(
        home.path(),
        "[projects.\"studio/fleet\"]\npath = \"/t\"\n\n[sources.studio]\ntype = \"cadet\"\nurl = \"http://h\"\n",
    );
    assert_eq!(reg.split_source_id("studio/fleet"), None);
    assert_eq!(
        reg.split_source_id("studio/notes"),
        Some(("studio", "notes"))
    );
    assert_eq!(reg.split_source_id("nowhere/notes"), None);
}

#[test]
fn the_task_lock_notices_a_source_that_moved_or_went_away() {
    let home = tempfile::tempdir().unwrap();
    let config = |url: &str| format!("[sources.studio]\ntype = \"cadet\"\nurl = \"{url}\"\n");
    let reg = load(home.path(), &config("http://h"));
    let project: Project = reg.source_project("studio", "fleet").unwrap();
    reg.lock_tasks(&project, |_| {}).unwrap();

    for changed in [
        config("http://elsewhere"),
        String::new(),
        format!(
            "{}\n[projects.\"studio/fleet\"]\npath = \"/t\"\n",
            config("http://h")
        ),
        format!("{}projects = [\"other\"]\n", config("http://h")),
    ] {
        std::fs::write(home.path().join("config.toml"), &changed).unwrap();
        let err = reg.lock_tasks(&project, |_| {}).unwrap_err().to_string();
        assert!(
            err.contains("moved or removed by another command"),
            "{changed}: {err}"
        );
    }
}

#[test]
fn removing_a_source_moves_the_default_off_its_projects() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = load(
        home.path(),
        &format!(
            "default = \"studio/fleet\"\n{LOCAL}\n[sources.studio]\ntype = \"cadet\"\nurl = \"http://h\"\n"
        ),
    );
    reg.update(|reg| Ok(reg.remove_source("studio"))).unwrap();
    assert_eq!(reg.default.as_deref(), Some("notes"));
}

#[test]
fn source_wildcards_and_exclusions_apply_and_refusals_name_the_setting() {
    let home = tempfile::tempdir().unwrap();
    let reg = load(
        home.path(),
        "[sources.studio]\ntype = \"cadet\"\nurl = \"http://h:1\"\nprojects = [\"*\"]\nexclude = [\"private-*\", \"secret\"]\n",
    );
    assert!(reg.source_project("studio", "work").is_ok());
    assert!(reg.source_project("studio", "Private-work").is_ok());

    let excluded_wild = reg.source_project("studio", "private-notes").unwrap_err();
    assert!(
        excluded_wild.contains("`exclude`") && excluded_wild.contains("private-*"),
        "{excluded_wild}"
    );
    let excluded_exact = reg.source_project("studio", "secret").unwrap_err();
    assert!(
        excluded_exact.contains("`exclude`") && excluded_exact.contains("secret"),
        "{excluded_exact}"
    );

    let reg2 = load(
        home.path(),
        "[sources.studio]\ntype = \"cadet\"\nurl = \"http://h:1\"\nprojects = [\"team-*\", \"solo\"]\nexclude = [\"solo\", \"team-private\"]\n",
    );
    assert!(reg2.source_project("studio", "team-open").is_ok());
    let clash = reg2.source_project("studio", "solo").unwrap_err();
    assert!(clash.contains("`exclude`"), "{clash}");
    let hidden_wild = reg2.source_project("studio", "team-private").unwrap_err();
    assert!(hidden_wild.contains("`exclude`"), "{hidden_wild}");
    let not_included = reg2.source_project("studio", "other").unwrap_err();
    assert!(not_included.contains("`projects`"), "{not_included}");
}

#[test]
fn put_source_round_trips_wildcards_and_exclude() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
    let mut src = CadetSource::cadet("http://h:1");
    src.projects = Some(vec!["*".into()]);
    src.exclude = vec!["private-*".into()];
    reg.update(|reg| reg.put_source("studio", &src, false))
        .unwrap();
    let reloaded = Registry::load_from(home.path().to_path_buf()).unwrap();
    let got = reloaded.source("studio").unwrap();
    assert_eq!(got.projects.as_deref(), Some(&["*".to_string()][..]));
    assert_eq!(got.exclude, vec!["private-*".to_string()]);

    reg.update(|reg| reg.put_source("studio", &source("http://h:1"), true))
        .unwrap();
    let text = saved(home.path());
    assert!(!text.contains("exclude"), "{text}");
    assert!(!text.contains("projects"), "{text}");
}

#[test]
fn a_rename_is_per_project_and_survives_replacing_the_source() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = load(
        home.path(),
        "[sources.office]\ntype = \"cadet\"\nurl = \"http://h\"\n\
         [sources.office.rename.\"work.a\"]\nname = 'Work' # my name\ncolour = 'blue'\n\
         [sources.other]\ntype = \"cadet\"\nurl = \"http://h\"\n\
         [sources.other.rename.\"work.a\"]\nprefix = 'OTHER'\n",
    );
    let id = "office/work.a";
    let rename = ProjectRename {
        prefix: Some("DESK".into()),
        name: Some("Work".into()),
    };
    reg.update(|reg| reg.put_rename(id, &rename)).unwrap();
    let mut replacement = source("http://h");
    replacement.exclude = vec!["work.*".into()];
    reg.update(|reg| reg.put_source("office", &replacement, true))
        .unwrap();
    assert_eq!(reg.project_rename(id), None);
    reg.update(|reg| reg.put_source("office", &source("http://h"), true))
        .unwrap();
    let reloaded = Registry::load_from(home.path().to_path_buf()).unwrap();
    assert_eq!(reloaded.project_rename(id), Some(&rename));
    assert_eq!(
        reloaded
            .project_rename("other/work.a")
            .unwrap()
            .prefix
            .as_deref(),
        Some("OTHER")
    );
    assert!(saved(home.path()).contains("name = 'Work' # my name"));
    reg.update(|reg| reg.put_rename(id, &ProjectRename::default()))
        .unwrap();
    assert!(saved(home.path()).contains("colour = 'blue'"));
    assert_eq!(reg.project_rename(id).unwrap(), &ProjectRename::default());
}

#[test]
fn a_source_in_an_inline_table_can_gain_and_lose_a_rename() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = load(
        home.path(),
        "sources = { office = { type = 'cadet', url = 'http://h' } }\n",
    );
    let rename = ProjectRename {
        prefix: Some("DAY".into()),
        name: None,
    };
    reg.update(|reg| reg.put_rename("office/work", &rename))
        .unwrap();
    let reloaded = Registry::load_from(home.path().to_path_buf()).unwrap();
    assert_eq!(reloaded.project_rename("office/work"), Some(&rename));
    reg.update(|reg| reg.put_rename("office/work", &ProjectRename::default()))
        .unwrap();
    let reloaded = Registry::load_from(home.path().to_path_buf()).unwrap();
    assert_eq!(reloaded.project_rename("office/work"), None);
}

#[test]
fn non_cadet_source_types_and_accounts_round_trip_and_bind_distinct_locations() {
    let home = tempfile::tempdir().unwrap();
    let mut reg = load(
        home.path(),
        "[sources.demo]\ntype = \"example\"\nurl = \"http://127.0.0.1:9\"\naccount = \"acct-1\"\n",
    );
    let cfg = reg.source("demo").unwrap();
    assert_eq!(cfg.kind, "example");
    assert_eq!(cfg.endpoint(), "http://127.0.0.1:9");
    assert_eq!(cfg.account.as_deref(), Some("acct-1"));

    let proj1 = reg.source_project("demo", "board").unwrap();
    let loc1 = reg.project_location(&proj1);
    assert_eq!(
        loc1,
        "source:v1:7=example:8=explicit:6=acct-1:18=http://127.0.0.1:9:5=board"
    );

    let mut updated = cfg.clone();
    updated.account = Some("acct-2".into());
    reg.update(|r| r.put_source("demo", &updated, true))
        .unwrap();
    let proj2 = reg.source_project("demo", "board").unwrap();
    let loc2 = reg.project_location(&proj2);
    assert_ne!(loc1, loc2);
    assert_eq!(
        loc2,
        "source:v1:7=example:8=explicit:6=acct-2:18=http://127.0.0.1:9:5=board"
    );
}
