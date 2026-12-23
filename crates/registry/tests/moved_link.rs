#![cfg(unix)]

use cadet_registry::{MissingStore, Registry};
use std::path::Path;

const CONFIG: &str = "[project]\nid = \"work\"\nprefix = \"WORK\"\n\
                      [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\n\
                      terminal = [\"done\"]\n";

fn point(link: &Path, to: &Path) {
    let _ = std::fs::remove_file(link);
    std::os::unix::fs::symlink(to, link).unwrap();
}

fn registered(home: &Path, backend: &str, path: &Path) -> Registry {
    let config = format!(
        "[projects.work]\nbackend = \"{backend}\"\npath = '{}'\n",
        path.display()
    );
    std::fs::write(home.join("config.toml"), config).unwrap();
    Registry::load_from(home.to_path_buf()).unwrap()
}

#[test]
fn a_markdown_project_keeps_using_the_folder_its_link_led_to() {
    let dir = tempfile::tempdir().unwrap();
    let [first, second, link] = ["first", "second", "link"].map(|name| dir.path().join(name));
    for folder in [&first, &second] {
        std::fs::create_dir(folder).unwrap();
        std::fs::write(folder.join("project.toml"), CONFIG).unwrap();
    }
    point(&link, &first);
    let registry = registered(dir.path(), "markdown", &link);
    let project = registry.find("work").unwrap();
    let lock = registry.lock_tasks(project, |_| {}).unwrap();
    point(&link, &second);
    let app = registry
        .open_local_app(project, &lock, MissingStore::Refuse)
        .unwrap();
    app.add("note").unwrap();
    assert!(first.join("note.md").exists());
    assert_eq!(std::fs::read_dir(&second).unwrap().count(), 1);
    let warnings = app.drain_warnings().join("\n");
    assert!(warnings.contains("cannot confirm that"), "{warnings}");
    drop(lock);
    assert!(registry.lock_tasks(project, |_| {}).is_err());
}

fn contents(path: &Path) -> Option<Vec<u8>> {
    std::fs::read(path).ok()
}

fn titles(app: &cadet_app::App) -> Vec<String> {
    app.reconcile(0).unwrap();
    let tasks = app.list(true).unwrap();
    tasks.into_iter().map(|task| task.title).collect()
}

#[test]
fn a_database_link_that_moves_leaves_its_new_target_untouched() {
    for missing in [MissingStore::Create, MissingStore::Refuse] {
        for target in ["absent", "blank", "another project's"] {
            let dir = tempfile::tempdir().unwrap();
            let [first, second, link] =
                ["first.db", "second.db", "link.db"].map(|name| dir.path().join(name));
            std::fs::write(dir.path().join("link.toml"), CONFIG).unwrap();
            let opened = |registry: &Registry, missing, moves: &dyn Fn()| {
                let project = registry.find("work").unwrap();
                let lock = registry.lock_tasks(project, |_| {}).unwrap();
                moves();
                registry.open_local_app(project, &lock, missing)
            };
            let fill = |db: &Path, title: &str| {
                point(&link, db);
                let registry = registered(dir.path(), "local-db", &link);
                let app = opened(&registry, MissingStore::Create, &|| {}).unwrap();
                app.add(title).unwrap();
            };
            match target {
                "blank" => std::fs::write(&second, "").unwrap(),
                "another project's" => fill(&second, "theirs"),
                _ => {}
            }
            let before = contents(&second);
            fill(&first, "ours");

            let registry = registered(dir.path(), "local-db", &link);
            let app = opened(&registry, missing, &|| point(&link, &second)).unwrap();
            app.add("more").unwrap();
            assert_eq!(titles(&app), ["ours", "more"], "{missing:?}, {target}");
            assert_eq!(contents(&second), before, "{missing:?}, {target}");
            let project = registry.find("work").unwrap();
            assert!(registry.lock_tasks(project, |_| {}).is_err());
        }
    }
}

#[test]
fn a_database_replaced_by_a_link_is_refused_before_anything_is_written() {
    for missing in [MissingStore::Create, MissingStore::Refuse] {
        for target in [None, Some("")] {
            let dir = tempfile::tempdir().unwrap();
            let [db, other] = ["work.db", "other.db"].map(|name| dir.path().join(name));
            std::fs::write(dir.path().join("work.toml"), CONFIG).unwrap();
            if let Some(text) = target {
                std::fs::write(&other, text).unwrap();
            }
            let registry = registered(dir.path(), "local-db", &db);
            let project = registry.find("work").unwrap();
            let lock = registry.lock_tasks(project, |_| {}).unwrap();
            point(&db, &other);
            assert!(registry.open_local_app(project, &lock, missing).is_err());
            assert_eq!(contents(&other), target.map(|text| text.into()));
        }
    }
}

#[test]
fn a_missing_database_is_created_where_its_link_leads_only_when_asked() {
    for blank in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        let [link, second] = ["link.db", "second.db"].map(|name| dir.path().join(name));
        let db = dir.path().join("data/work.db");
        std::fs::write(dir.path().join("link.toml"), CONFIG).unwrap();
        point(&link, Path::new("data/work.db"));
        if blank {
            std::fs::write(&db, "").unwrap();
        }
        let before = contents(&db);
        let registry = registered(dir.path(), "local-db", &link);
        let project = registry.find("work").unwrap();
        let lock = registry.lock_tasks(project, |_| {}).unwrap();
        let open = |missing| registry.open_local_app(project, &lock, missing);

        assert!(open(MissingStore::Refuse).is_err());
        assert_eq!(contents(&db), before);
        point(&link, &second);
        let app = open(MissingStore::Create).unwrap();
        app.add("note").unwrap();
        assert_eq!(titles(&app), ["note"]);
        assert!(db.exists());
        assert!(!second.exists());
        assert_eq!(titles(&open(MissingStore::Refuse).unwrap()), ["note"]);
    }
}
