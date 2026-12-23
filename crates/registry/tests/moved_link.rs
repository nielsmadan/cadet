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

#[test]
fn a_database_is_not_opened_once_its_link_leads_to_another() {
    let dir = tempfile::tempdir().unwrap();
    let [first, second, link] = ["first.db", "second.db", "link.db"].map(|n| dir.path().join(n));
    std::fs::write(dir.path().join("link.toml"), CONFIG).unwrap();
    for db in [&first, &second] {
        point(&link, db);
        let registry = registered(dir.path(), "local-db", &link);
        let project = registry.find("work").unwrap();
        let lock = registry.lock_tasks(project, |_| {}).unwrap();
        let app = registry
            .open_local_app(project, &lock, MissingStore::Create)
            .unwrap();
        app.add("note").unwrap();
    }
    let registry = Registry::load_from(dir.path().to_path_buf()).unwrap();
    let project = registry.find("work").unwrap();
    let lock = registry.lock_tasks(project, |_| {}).unwrap();
    point(&link, &first);
    let opened = registry.open_local_app(project, &lock, MissingStore::Refuse);
    let error = opened.err().unwrap().to_string();
    assert!(error.contains("pointed at another database"), "{error}");
}
