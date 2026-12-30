use cadet_app::App;
use cadet_backend_markdown::MarkdownBackend;
use cadet_core::{Backend, TaskFilter, TaskKey};
use cadet_store_sqlite::SqliteIndex;
use std::path::Path;

fn setup_markdown_project(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("project.toml"),
        "[project]\nid = \"p\"\nname = \"p\"\nprefix = \"P\"\n\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
}

fn open_rw(root: &Path, index_path: &Path) -> App {
    let index = SqliteIndex::open(index_path).unwrap();
    index
        .bind_source("p", &root.display().to_string(), None)
        .unwrap();
    App::new(
        Box::new(MarkdownBackend::new(root.to_path_buf())),
        index,
        None,
        "p".into(),
    )
}

fn open_ro(root: &Path, index_path: &Path) -> App {
    let index = SqliteIndex::open_read_only_if_current(index_path)
        .unwrap()
        .expect("index should be current and WAL-backed");
    assert!(
        index
            .source_matches("p", &root.display().to_string(), None)
            .unwrap()
    );
    App::new(
        Box::new(MarkdownBackend::new(root.to_path_buf())),
        index,
        None,
        "p".into(),
    )
}

#[test]
fn clean_markdown_reconcile_read_only_uses_zero_writes_and_reuses_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let index_path = tmp.path().join("index.db");
    setup_markdown_project(&proj);

    let rw = open_rw(&proj, &index_path);
    rw.reconcile(1_000).unwrap();
    let a = rw.add("First task").unwrap();
    let b = rw.add("Second task").unwrap();
    rw.change_dependency(&b.key, a.uid.as_str(), true).unwrap();
    rw.reconcile(2_000).unwrap();

    let ro = open_ro(&proj, &index_path);
    assert!(ro.reconcile_read_only().unwrap());

    let shown = ro.get_by_key(&b.key).unwrap();
    assert_eq!(shown.title, "Second task");
    let deps = ro.task_dependencies(&shown).unwrap();
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0].uid, a.uid.as_str());

    let mut all_rows = ro.list_filtered(false, &TaskFilter::default()).unwrap();
    let all_deps = ro.list_dependencies(&mut all_rows, false).unwrap();
    assert_eq!(all_rows.len(), 2);
    assert_eq!(all_deps.get(b.uid.as_str()).map(|v| v.len()), Some(1));

    let mut eligible_rows = ro.list_filtered(false, &TaskFilter::default()).unwrap();
    let _ = ro.list_dependencies(&mut eligible_rows, true).unwrap();
    assert_eq!(eligible_rows.len(), 1);
    assert_eq!(eligible_rows[0].key, a.key);

    assert!(ro.clear_index().is_err());
}

#[test]
fn reconcile_read_only_falls_back_on_direct_edits_stale_keys_pending_config_and_incomplete_scans() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let index_path = tmp.path().join("index.db");
    setup_markdown_project(&proj);

    let rw = open_rw(&proj, &index_path);
    rw.reconcile(1_000).unwrap();
    let task = rw.add("Original title").unwrap();
    rw.reconcile(2_000).unwrap();

    let file_path = Path::new(
        &MarkdownBackend::new(proj.clone())
            .location_of(task.uid.clone())
            .unwrap()
            .unwrap(),
    )
    .to_path_buf();

    let raw = std::fs::read_to_string(&file_path).unwrap();
    std::fs::write(&file_path, raw.replace("Original title", "Edited title")).unwrap();
    let ro = open_ro(&proj, &index_path);
    assert!(!ro.reconcile_read_only().unwrap());
    rw.reconcile(3_000).unwrap();
    assert_eq!(rw.get_by_key(&task.key).unwrap().title, "Edited title");
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    let raw = std::fs::read_to_string(&file_path).unwrap();
    std::fs::write(&file_path, raw.replace("key: P-1", "key: P-9")).unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    rw.reconcile(4_000).unwrap();
    assert_eq!(
        rw.get_by_key(&TaskKey::new("P", 9)).unwrap().title,
        "Edited title"
    );
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    let loose = proj.join("loose.md");
    std::fs::write(&loose, "---\ntitle: Loose note\nstate: todo\n---\n").unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    rw.reconcile(5_000).unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    std::fs::remove_file(&loose).unwrap();
    rw.reconcile(6_000).unwrap();
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    let cfg_path = proj.join("project.toml");
    let cfg_raw = std::fs::read_to_string(&cfg_path).unwrap();
    std::fs::write(
        &cfg_path,
        cfg_raw.replace("name = \"p\"", "name = \"renamed\""),
    )
    .unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    rw.reconcile(7_000).unwrap();
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let blocked = proj.join("unreadable.md");
        std::fs::write(&blocked, "---\ntitle: Secret\nstate: todo\n---\n").unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let ro_res = open_ro(&proj, &index_path).reconcile_read_only().unwrap();
        assert!(!ro_res);
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&blocked).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn reconcile_read_only_tracks_task_filter_exclude_and_unexclude_including_alias() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let index_path = tmp.path().join("index.db");
    setup_markdown_project(&proj);
    let base_cfg = std::fs::read_to_string(proj.join("project.toml")).unwrap();

    std::fs::create_dir_all(proj.join("visible")).unwrap();
    std::fs::create_dir_all(proj.join("hidden")).unwrap();

    let rw = open_rw(&proj, &index_path);
    rw.reconcile(1_000).unwrap();
    let keep = rw.add("Keep task").unwrap();
    let theirs_uid = cadet_core::TaskUid::generate();
    let theirs_key = TaskKey::new("P", 2);
    let theirs_path = proj.join("hidden/theirs.md");
    std::fs::write(
        &theirs_path,
        format!(
            "---\nuid: {}\nkey: {}\ntitle: \"Theirs task\"\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n",
            theirs_uid.as_str(),
            theirs_key
        ),
    )
    .unwrap();
    std::os::unix::fs::symlink(&theirs_path, proj.join("visible/alias.md")).unwrap();

    rw.reconcile(2_000).unwrap();
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    assert_eq!(
        open_ro(&proj, &index_path)
            .list_filtered(false, &TaskFilter::default())
            .unwrap()
            .len(),
        2
    );

    std::fs::write(
        proj.join("project.toml"),
        format!("{base_cfg}\n[tasks]\nexclude = [\"hidden/**\"]\n"),
    )
    .unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    assert!(
        MarkdownBackend::new(proj.clone())
            .get_at("visible/alias.md".into(), theirs_uid.clone())
            .unwrap()
            .is_none()
    );
    rw.reconcile(3_000).unwrap();

    let ro = open_ro(&proj, &index_path);
    assert!(ro.reconcile_read_only().unwrap());
    let rows = ro.list_filtered(false, &TaskFilter::default()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, keep.key);
    assert!(ro.get_by_key(&theirs_key).is_err());

    std::fs::write(proj.join("project.toml"), base_cfg).unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    rw.reconcile(4_000).unwrap();

    let ro_after = open_ro(&proj, &index_path);
    assert!(ro_after.reconcile_read_only().unwrap());
    let rows_after = ro_after
        .list_filtered(false, &TaskFilter::default())
        .unwrap();
    assert_eq!(rows_after.len(), 2);
    assert_eq!(
        ro_after.get_by_key(&theirs_key).unwrap().title,
        "Theirs task"
    );
}

#[test]
fn markdown_writes_keep_index_ready_for_clean_read_only_reconcile() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let index_path = tmp.path().join("index.db");
    setup_markdown_project(&proj);

    let rw = open_rw(&proj, &index_path);
    rw.reconcile(1_000).unwrap();

    let added = rw.add("Added task").unwrap();
    let ro = open_ro(&proj, &index_path);
    assert!(ro.reconcile_read_only().unwrap());
    assert_eq!(ro.get_by_key(&added.key).unwrap().title, "Added task");
    drop(ro);

    rw.update(
        &added.key,
        cadet_app::TaskChanges {
            title: Some("Updated task".into()),
            tags: Some(vec!["go".into()]),
            ..Default::default()
        },
    )
    .unwrap();
    let ro = open_ro(&proj, &index_path);
    assert!(ro.reconcile_read_only().unwrap());
    let updated = ro.get_by_key(&added.key).unwrap();
    assert_eq!(updated.title, "Updated task");
    assert_eq!(updated.tags, vec!["go"]);
    drop(ro);

    let second = rw.add("Second task").unwrap();
    rw.delete(&added.key).unwrap();
    let ro = open_ro(&proj, &index_path);
    assert!(ro.reconcile_read_only().unwrap());
    let rows = ro.list_filtered(false, &TaskFilter::default()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, second.key);
    drop(ro);

    let third = rw.add("Third task").unwrap();
    let loose = proj.join("loose-during-write.md");
    std::fs::write(&loose, "---\ntitle: Loose\nstate: todo\n---\n").unwrap();
    rw.update(
        &second.key,
        cadet_app::TaskChanges {
            title: Some("Second edited".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    std::fs::remove_file(&loose).unwrap();
    rw.reconcile(2_000).unwrap();
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    let third_path = Path::new(
        &MarkdownBackend::new(proj.clone())
            .location_of(third.uid.clone())
            .unwrap()
            .unwrap(),
    )
    .to_path_buf();
    std::fs::remove_file(&third_path).unwrap();
    rw.update(
        &second.key,
        cadet_app::TaskChanges {
            title: Some("Second edited again".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
}

#[test]
fn reconcile_read_only_enforces_durable_high_water_backfill_and_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let index_path = tmp.path().join("index.db");
    setup_markdown_project(&proj);
    let base_cfg = std::fs::read_to_string(proj.join("project.toml")).unwrap();

    let rw = open_rw(&proj, &index_path);
    rw.reconcile(1_000).unwrap();
    let first = rw.add("First").unwrap();
    let _second = rw.add("Second").unwrap();
    let third = rw.add("Third").unwrap();
    rw.delete(&third.key).unwrap();
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    let hw_path = proj.join(cadet_backend_markdown::HIGH_WATER_FILE);
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 3\n"
    );

    std::fs::remove_file(&hw_path).unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    rw.reconcile(2_000).unwrap();
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 3\n"
    );
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    std::fs::write(&hw_path, "high_water = 9\n").unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    rw.reconcile(3_000).unwrap();
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    let next = rw.add("After durable bump").unwrap();
    assert_eq!(next.key, TaskKey::new("P", 10));
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    std::fs::create_dir_all(proj.join("hidden")).unwrap();
    std::fs::write(
        proj.join("hidden/secret.md"),
        format!(
            "---\nuid: {}\nkey: P-12\ntitle: \"Hidden highest\"\nstate: todo\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n",
            cadet_core::TaskUid::generate().as_str()
        ),
    )
    .unwrap();
    rw.reconcile(4_000).unwrap();
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 12\n"
    );
    std::fs::write(
        proj.join("project.toml"),
        format!("{base_cfg}\n[tasks]\nexclude = [\"hidden/**\"]\n"),
    )
    .unwrap();
    rw.reconcile(5_000).unwrap();
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    std::fs::remove_file(&hw_path).unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    rw.reconcile(6_000).unwrap();
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 12\n"
    );
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    std::fs::remove_file(&hw_path).unwrap();
    rw.update(
        &first.key,
        cadet_app::TaskChanges {
            title: Some("First edited while hw missing".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!open_ro(&proj, &index_path).reconcile_read_only().unwrap());
    rw.reconcile(7_000).unwrap();
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 12\n"
    );
    assert!(open_ro(&proj, &index_path).reconcile_read_only().unwrap());

    std::fs::write(&hw_path, "high_water = not_a_number\n").unwrap();
    let err = open_ro(&proj, &index_path)
        .reconcile_read_only()
        .unwrap_err();
    assert!(
        matches!(
            err,
            cadet_app::AppError::Backend(cadet_core::BackendError::MalformedHighWater { .. })
        ),
        "{err:?}"
    );
}
