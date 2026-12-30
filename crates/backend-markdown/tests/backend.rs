use cadet_backend_markdown::{MarkdownBackend, markdown_files_under};
use cadet_core::conformance::*;
use cadet_core::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const CFG: &str = r#"
[project]
id = "p"
name = "P"
prefix = "P"
[workflow]
states = ["todo", "done"]
initial = "todo"
terminal = ["done"]
[[fields]]
name = "owner"
type = "str"
[[fields]]
name = "estimate"
type = "int"
[[fields]]
name = "labels"
type = "list<string>"
"#;

fn setup() -> (tempfile::TempDir, MarkdownBackend) {
    let d = setup_with_config(CFG);
    let b = MarkdownBackend::new(d.path().to_path_buf());
    (d, b)
}

fn setup_with_config(config: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("project.toml"), config).unwrap();
    d
}

fn backend_at(root: &Path) -> MarkdownBackend {
    MarkdownBackend::new(root.to_path_buf())
}

fn write_task_file(root: &Path, name: &str, uid: &TaskUid, title: &str) {
    std::fs::write(
        root.join(name),
        format!(
            "---\nuid: {}\nkey: P-1\ntitle: {title}\nstate: todo\ncreated: 1970-01-01T00:00:00Z\nupdated: 1970-01-01T00:00:00Z\n---\nbody\n",
            uid.as_str()
        ),
    )
    .unwrap();
}

fn write_task_file_with_due(root: &Path, name: &str, uid: &TaskUid, due: Option<&str>) {
    let due = due
        .map(|value| format!("due: {value}\n"))
        .unwrap_or_default();
    std::fs::write(
        root.join(name),
        format!(
            "---\nuid: {}\nkey: P-1\ntitle: Task\nstate: todo\ncreated: 1970-01-01T00:00:00Z\nupdated: 1970-01-01T00:00:00Z\n{due}---\nbody\n",
            uid.as_str()
        ),
    )
    .unwrap();
}

fn frontmatter_line<'a>(raw: &'a str, key: &str) -> &'a str {
    let prefix = format!("{key}:");
    raw.lines().find(|line| line.starts_with(&prefix)).unwrap()
}

fn write_malformed_task_file(root: &Path, name: &str) {
    std::fs::write(
        root.join(name),
        "---\nuid: not-a-ulid\nkey: P-1\ntitle: Broken\nstate: todo\n---\nbody\n",
    )
    .unwrap();
}

#[cfg(unix)]
struct LockedDir {
    root: PathBuf,
    locked: PathBuf,
    _tmp: Option<tempfile::TempDir>,
}

#[cfg(unix)]
impl LockedDir {
    fn new() -> Option<Self> {
        let tmp = tempfile::tempdir().unwrap();
        let mut locked = Self::inside(tmp.path())?;
        locked._tmp = Some(tmp);
        Some(locked)
    }

    fn inside(root: &Path) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;

        let locked = root.join("sub");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("note.md"), "note\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
            eprintln!(
                "skipped: this user reads a 0o000 directory, so the unreadable-directory guard was never exercised"
            );
            return None;
        }

        Some(Self {
            root: root.to_path_buf(),
            locked,
            _tmp: None,
        })
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn locked(&self) -> &Path {
        &self.locked
    }
}

#[cfg(unix)]
impl Drop for LockedDir {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;

        let _ = std::fs::set_permissions(&self.locked, std::fs::Permissions::from_mode(0o755));
    }
}

fn assert_malformed_project_config(err: BackendError, root: &Path) {
    let expected_path = root.join("project.toml").display().to_string();
    let rendered = err.to_string();
    assert!(rendered.contains(&expected_path), "{rendered}");
    assert!(rendered.contains("project config"), "{rendered}");
    assert!(!rendered.contains("task file"), "{rendered}");

    let BackendError::MalformedProjectConfig { path, .. } = err else {
        panic!("expected malformed project config, got {rendered}");
    };
    assert_eq!(path, expected_path);
    assert!(Path::new(&path).is_absolute());
}

fn task(title: &str) -> Task {
    Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("P", 1),
        title: title.into(),
        state: "todo".into(),
        created: jiff::Timestamp::UNIX_EPOCH,
        updated: jiff::Timestamp::UNIX_EPOCH,
        due: None,
        priority: Priority::Normal,
        tags: vec![],
        renumbered_from: None,
        possible_duplicate_of: None,
        depends_on: Vec::new(),
        parent: None,
        fields: BTreeMap::new(),
        body: "notes\n".into(),
    }
}

/// A task exercising every field the round-trip contract covers, not just
/// the three a bare `task()` sets.
fn rich(title: &str) -> Task {
    let mut t = task(title);
    t.due = Some("2026-09-01".into());
    t.priority = Priority::High;
    t.tags = vec!["home".into(), "errands".into()];
    t.fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    t.fields.insert("estimate".into(), FieldValue::Int(3));
    t.fields.insert(
        "labels".into(),
        FieldValue::List(vec!["a".into(), "b".into()]),
    );
    t
}

#[test]
fn markdown_files_returns_paths_in_sorted_order() {
    let (d, b) = setup();
    let b_path = d.path().join("b.md");
    let a_path = d.path().join("a.md");
    let c_path = d.path().join("c.md");
    std::fs::write(&b_path, "b\n").unwrap();
    std::fs::write(&a_path, "a\n").unwrap();
    std::fs::write(&c_path, "c\n").unwrap();

    assert_eq!(b.markdown_files().unwrap(), vec![a_path, b_path, c_path]);
}

#[test]
fn markdown_files_skips_dot_entries() {
    let (d, b) = setup();
    let keep = d.path().join("keep.md");
    let hidden = d.path().join(".hidden");
    std::fs::create_dir(&hidden).unwrap();
    std::fs::write(hidden.join("inside.md"), "inside\n").unwrap();
    std::fs::write(d.path().join(".foo.md"), "foo\n").unwrap();
    std::fs::write(&keep, "keep\n").unwrap();

    assert_eq!(b.markdown_files().unwrap(), vec![keep]);
}

#[cfg(unix)]
#[test]
fn markdown_files_errors_on_unreadable_subdirectory() {
    let Some(locked) = LockedDir::new() else {
        return;
    };
    let b = backend_at(locked.root());

    assert!(b.markdown_files().is_err());
}

#[cfg(unix)]
#[test]
fn markdown_files_unreadable_subdirectory_error_names_the_directory() {
    let Some(locked) = LockedDir::new() else {
        return;
    };
    let b = backend_at(locked.root());

    let rendered = b.markdown_files().unwrap_err().to_string();

    assert!(
        rendered.contains(&locked.locked().display().to_string()),
        "{rendered}"
    );
}

#[test]
fn markdown_files_under_returns_limit_plus_one_paths() {
    let d = tempfile::tempdir().unwrap();
    for i in 0..6 {
        std::fs::write(d.path().join(format!("{i}.md")), "note\n").unwrap();
    }

    let found = markdown_files_under(d.path(), Some(3)).unwrap();

    assert_eq!(found.len(), 4);
    assert!(
        found
            .iter()
            .all(|path| path.extension().is_some_and(|ext| ext == "md"))
    );
}

#[cfg(unix)]
#[test]
fn a_walk_lists_each_real_file_once_under_a_path_that_does_not_depend_on_the_order() {
    use std::os::unix::fs::symlink;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("project");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir_all(d.path().join("shared/deep")).unwrap();
    for file in ["project/sub/real.md", "shared/one.md", "shared/deep/two.md"] {
        std::fs::write(d.path().join(file), "note\n").unwrap();
    }
    for (target, link) in [
        ("sub/real.md", "0-file.md"),
        ("sub", "0-folder"),
        (".", "loop"),
        ("nowhere", "dead"),
        ("nowhere.md", "dead.md"),
        ("../shared", "a-shared"),
        ("../shared", "b-shared"),
        ("../shared/one.md", "z-one.md"),
    ] {
        symlink(target, root.join(link)).unwrap();
    }
    symlink("..", d.path().join("shared/deep/up")).unwrap();
    let pipe = std::process::Command::new("mkfifo")
        .arg(root.join("pipe.md"))
        .status();
    assert!(pipe.unwrap().success());

    let mut found = markdown_files_under(&root, None).unwrap();
    found.sort();

    let expected = [
        "a-shared/deep/two.md",
        "a-shared/one.md",
        "dead.md",
        "sub/real.md",
    ];
    assert_eq!(found, expected.map(|file| root.join(file)));
}

#[test]
fn loads_project_config() {
    let (_d, b) = setup();
    assert_eq!(b.load_project().unwrap().prefix, "P");
}

#[test]
fn malformed_project_config_errors_name_the_config_with_an_absolute_path() {
    let d = setup_with_config("not [ valid toml");
    let uid = TaskUid::generate();
    write_task_file(d.path(), "task.md", &uid, "Task");

    assert_malformed_project_config(backend_at(d.path()).load_project().unwrap_err(), d.path());
    assert_malformed_project_config(backend_at(d.path()).scan(None).unwrap_err(), d.path());
    assert_malformed_project_config(backend_at(d.path()).get(uid).unwrap_err(), d.path());
}

#[test]
fn empty_vault_lookups_fail_on_malformed_project_config() {
    let d = setup_with_config("not [ valid toml");
    let uid = TaskUid::generate();

    assert_malformed_project_config(backend_at(d.path()).get(uid.clone()).unwrap_err(), d.path());
    assert_malformed_project_config(backend_at(d.path()).location_of(uid).unwrap_err(), d.path());
}

#[test]
fn uidless_vault_lookups_fail_on_malformed_project_config() {
    let d = setup_with_config("not [ valid toml");
    std::fs::write(
        d.path().join("uidless.md"),
        "---\nstate: todo\ntitle: Missing uid\n---\nbody\n",
    )
    .unwrap();
    let uid = TaskUid::generate();

    assert_malformed_project_config(backend_at(d.path()).get(uid.clone()).unwrap_err(), d.path());
    assert_malformed_project_config(backend_at(d.path()).location_of(uid).unwrap_err(), d.path());
}

#[test]
fn path_for_still_skips_malformed_task_files_before_the_target() {
    let (d, b) = setup();
    write_malformed_task_file(d.path(), "aaa-broken.md");
    let target = task("Target");
    b.put(target.clone(), None, PutOptions::default()).unwrap();

    let got = b.get(target.uid.clone()).unwrap().unwrap();

    assert_eq!(got.uid, target.uid);
    assert_eq!(got.title, "Target");
}

#[test]
fn scan_observes_malformed_task_files_as_adoption_candidates() {
    let (d, b) = setup();
    write_malformed_task_file(d.path(), "broken.md");

    match b.scan(None).unwrap() {
        ChangeSet::Snapshot {
            snapshot, tasks, ..
        } => {
            assert!(snapshot.complete);
            assert!(tasks.is_empty());
            assert_eq!(snapshot.observed.len(), 1);
            let observed = &snapshot.observed[0];
            assert_eq!(observed.uid, None);
            assert_eq!(observed.path, "broken.md");
        }
        _ => panic!("fs backend must return a Snapshot"),
    }
}

#[test]
fn put_then_get_round_trips() {
    let (_d, b) = setup();
    let t = task("Buy milk");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let got = b.get(t.uid.clone()).unwrap().unwrap();
    assert_eq!(got.title, "Buy milk");
    assert_eq!(got.state, "todo");
    assert_eq!(got.uid, t.uid);
}

#[test]
fn read_normalizes_parseable_due_dates() {
    let (d, b) = setup();
    let cases = [
        ("plain.md", "2026-8-10", "2026-08-10"),
        ("quoted.md", "\"2026-8-10\"", "2026-08-10"),
        ("canonical.md", "2026-08-10", "2026-08-10"),
    ];

    for (name, due, expected) in cases {
        let uid = TaskUid::generate();
        write_task_file_with_due(d.path(), name, &uid, Some(due));

        let got = b.get(uid).unwrap().unwrap();

        assert_eq!(got.due.as_deref(), Some(expected));
    }
}

#[test]
fn read_keeps_unparseable_due_and_scan_returns_the_task() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    write_task_file_with_due(d.path(), "banana.md", &uid, Some("banana"));

    let got = b.get(uid.clone()).unwrap().unwrap();
    assert_eq!(got.due.as_deref(), Some("banana"));

    match b.scan(None).unwrap() {
        ChangeSet::Snapshot { tasks, .. } => {
            let scanned = tasks.values().find(|task| task.uid == uid).unwrap();
            assert_eq!(scanned.due.as_deref(), Some("banana"));
        }
        _ => panic!("fs backend must return a Snapshot"),
    }
}

fn write_task_file_with_due_block(root: &Path, name: &str, uid: &TaskUid, due_block: &str) {
    std::fs::write(
        root.join(name),
        format!(
            "---\nuid: {}\nkey: P-1\ntitle: Task\nstate: todo\ncreated: 1970-01-01T00:00:00Z\nupdated: 1970-01-01T00:00:00Z\n{due_block}---\nbody\n",
            uid.as_str()
        ),
    )
    .unwrap();
}

#[test]
fn read_treats_a_blank_due_as_absent() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    write_task_file_with_due(d.path(), "blank.md", &uid, Some(""));

    let got = b.get(uid).unwrap().unwrap();

    assert_eq!(got.due, None);
}

#[test]
fn read_treats_a_block_list_due_as_absent() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    write_task_file_with_due_block(d.path(), "listed.md", &uid, "due:\n  - 2026-08-10\n");

    let got = b.get(uid).unwrap().unwrap();

    assert_eq!(got.due, None);
}

/// The fixture spells the line `due:` with no trailing space on purpose.
/// `splice` emits `due: ` for `("due", Some(String::new()))`, so a fixture
/// written that way cannot tell an omitted edit from an emitted empty one.
#[test]
fn write_preserves_a_blank_due_line_on_state_change() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("blank.md");
    write_task_file_with_due_block(d.path(), "blank.md", &uid, "due:\n");

    let mut got = b.get(uid).unwrap().unwrap();
    got.state = "done".into();
    b.put(got, None, PutOptions::default()).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(frontmatter_line(&after, "due"), "due:");
    assert_eq!(frontmatter_line(&after, "state"), "state: done");
}

/// A `due` Cadet never read is a `due` Cadet must not rewrite: `splice`
/// removing the key would take its indented continuation lines with it, so a
/// plain state change would erase a date the author hand-wrote in a shape
/// Cadet does not itself emit.
#[test]
fn write_preserves_a_block_list_due_on_state_change() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("listed.md");
    write_task_file_with_due_block(d.path(), "listed.md", &uid, "due:\n  - 2026-08-10\n");

    let mut got = b.get(uid).unwrap().unwrap();
    got.state = "done".into();
    b.put(got, None, PutOptions::default()).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.contains("\ndue:\n  - 2026-08-10\n"), "{after}");
    assert_eq!(frontmatter_line(&after, "state"), "state: done");
}

#[test]
fn write_an_explicit_due_replaces_a_block_list_due() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("listed.md");
    write_task_file_with_due_block(d.path(), "listed.md", &uid, "due:\n  - 2026-08-10\n");

    let mut got = b.get(uid.clone()).unwrap().unwrap();
    got.due = Some("2026-08-11".into());
    b.put(
        got,
        None,
        PutOptions {
            normalize_due_spelling: true,
            ..Default::default()
        },
    )
    .unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(frontmatter_line(&after, "due"), "due: 2026-08-11");
    assert_eq!(
        b.get(uid).unwrap().unwrap().due.as_deref(),
        Some("2026-08-11")
    );
}

#[test]
fn read_keeps_missing_due_absent() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    write_task_file_with_due(d.path(), "no-due.md", &uid, None);

    let got = b.get(uid).unwrap().unwrap();

    assert_eq!(got.due, None);
}

#[test]
fn reading_non_padded_due_does_not_rewrite_the_file() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("hand-written.md");
    write_task_file_with_due(d.path(), "hand-written.md", &uid, Some("2026-8-10"));
    let before = std::fs::read_to_string(&path).unwrap();

    let got = b.get(uid).unwrap().unwrap();

    assert_eq!(got.due.as_deref(), Some("2026-08-10"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), before);
}

#[test]
fn write_preserves_unquoted_non_padded_due_on_state_change() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("hand-written.md");
    write_task_file_with_due(d.path(), "hand-written.md", &uid, Some("2026-8-10"));
    let before = std::fs::read_to_string(&path).unwrap();

    let mut got = b.get(uid).unwrap().unwrap();
    got.state = "done".into();
    b.put(got, None, PutOptions::default()).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        frontmatter_line(&after, "due"),
        frontmatter_line(&before, "due")
    );
}

#[test]
fn write_keeps_an_aligned_due_line() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("aligned.md");
    write_task_file_with_due(d.path(), "aligned.md", &uid, Some("  2026-8-10"));
    assert_eq!(
        frontmatter_line(&std::fs::read_to_string(&path).unwrap(), "due"),
        "due:   2026-8-10"
    );

    let mut got = b.get(uid.clone()).unwrap().unwrap();
    got.state = "done".into();
    b.put(got, None, PutOptions::default()).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(frontmatter_line(&after, "due"), "due:   2026-8-10");
    assert_eq!(
        b.get(uid).unwrap().unwrap().due.as_deref(),
        Some("2026-08-10")
    );
}

#[test]
fn write_preserves_quoted_non_padded_due_on_state_change() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("quoted.md");
    write_task_file_with_due(d.path(), "quoted.md", &uid, Some("\"2026-8-10\""));
    let before = std::fs::read_to_string(&path).unwrap();

    let mut got = b.get(uid).unwrap().unwrap();
    got.state = "done".into();
    b.put(got, None, PutOptions::default()).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        frontmatter_line(&after, "due"),
        frontmatter_line(&before, "due")
    );
}

#[test]
fn write_explicit_canonical_due_replaces_equivalent_raw_spelling() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("normalize.md");
    write_task_file_with_due(d.path(), "normalize.md", &uid, Some("\"2026-8-10\""));

    let mut got = b.get(uid).unwrap().unwrap();
    got.due = Some("2026-08-10".into());
    b.put(
        got,
        None,
        PutOptions {
            normalize_due_spelling: true,
            ..Default::default()
        },
    )
    .unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(frontmatter_line(&after, "due"), "due: 2026-08-10");
}

#[test]
fn write_changed_due_as_new_canonical_value() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("rescheduled.md");
    write_task_file_with_due(d.path(), "rescheduled.md", &uid, Some("\"2026-8-10\""));

    let mut got = b.get(uid).unwrap().unwrap();
    got.state = "done".into();
    got.due = Some("2026-08-11".into());
    b.put(
        got,
        None,
        PutOptions {
            normalize_due_spelling: true,
            ..Default::default()
        },
    )
    .unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(frontmatter_line(&after, "due"), "due: 2026-08-11");
}

/// The preserve branch's own fall-through: the caller did not set `due`, but
/// the value it carries no longer denotes the day the file spells, so the
/// file's text is not a spelling of it and cannot be kept.
#[test]
fn write_carried_forward_due_replaces_a_file_date_it_no_longer_matches() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("drifted.md");
    write_task_file_with_due(d.path(), "drifted.md", &uid, Some("\"2026-8-10\""));

    let mut got = b.get(uid).unwrap().unwrap();
    got.state = "done".into();
    got.due = Some("2026-08-11".into());
    b.put(got, None, PutOptions::default()).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(frontmatter_line(&after, "due"), "due: 2026-08-11");
}

#[test]
fn write_unquoted_unparseable_due_keeps_current_bytes_on_state_change() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("banana.md");
    write_task_file_with_due(d.path(), "banana.md", &uid, Some("banana"));

    let mut got = b.get(uid).unwrap().unwrap();
    got.state = "done".into();
    b.put(got, None, PutOptions::default()).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        frontmatter_line(&after, "due"),
        "due: banana",
        "read_task passes an unparseable due through, so put's fall-through writes the same text"
    );
}

#[test]
fn write_keeps_a_quoted_unparseable_due_on_state_change() {
    let (d, b) = setup();
    let uid = TaskUid::generate();
    let path = d.path().join("quoted-banana.md");
    write_task_file_with_due(d.path(), "quoted-banana.md", &uid, Some("\"banana\""));

    let mut got = b.get(uid).unwrap().unwrap();
    got.state = "done".into();
    b.put(got, None, PutOptions::default()).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(frontmatter_line(&after, "due"), "due: \"banana\"");
}

#[test]
fn write_fresh_canonical_due_unchanged() {
    let (d, b) = setup();
    let mut t = task("Fresh canonical");
    t.due = Some("2026-08-10".into());

    b.put(t.clone(), None, PutOptions::default()).unwrap();

    let path = d
        .path()
        .join(b.location_of(t.uid.clone()).unwrap().unwrap());
    let raw = std::fs::read_to_string(path).unwrap();
    assert_eq!(frontmatter_line(&raw, "due"), "due: 2026-08-10");
    assert_eq!(
        b.get(t.uid.clone()).unwrap().unwrap().due.as_deref(),
        Some("2026-08-10")
    );
}

#[test]
fn put_replaces_an_existing_body() {
    let (d, b) = setup();
    let mut t = task("Editable");
    t.body = "\nOld body.\n".into();
    let revision = b.put(t.clone(), None, PutOptions::default()).unwrap();

    t.body = "\nNew body.\n".into();
    b.put(t.clone(), Some(revision), PutOptions::default())
        .unwrap();

    let path = d
        .path()
        .join(b.location_of(t.uid.clone()).unwrap().unwrap());
    let raw = std::fs::read_to_string(path).unwrap();
    assert!(raw.ends_with("\nNew body.\n"), "{raw}");
    assert_eq!(b.get(t.uid.clone()).unwrap().unwrap().body, t.body);
}

#[test]
fn yaml_sensitive_strings_are_escaped_and_round_trip() {
    let (d, b) = setup();
    let mut t = task(r#"bug: press "global" at C:\hotkeys"#);
    t.fields.insert(
        "owner".into(),
        FieldValue::Str(r#"team: "core" at C:\desk"#.into()),
    );
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    let path = d
        .path()
        .join(b.location_of(t.uid.clone()).unwrap().unwrap());
    let raw = std::fs::read_to_string(path).unwrap();
    assert!(
        raw.contains(r#"title: "bug: press \"global\" at C:\\hotkeys""#),
        "{raw}"
    );
    assert!(
        raw.contains(r#"owner: "team: \"core\" at C:\\desk""#),
        "{raw}"
    );
    let got = b.get(t.uid.clone()).unwrap().unwrap();
    assert_eq!(got.title, t.title);
    assert_eq!(got.fields.get("owner"), t.fields.get("owner"));
}

#[test]
fn a_write_leaves_a_title_it_does_not_change_as_written() {
    let (d, b) = setup();
    let t = task("bug: broken frontmatter");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let path = d
        .path()
        .join(b.location_of(t.uid.clone()).unwrap().unwrap());
    let raw = std::fs::read_to_string(&path).unwrap().replace(
        "title: \"bug: broken frontmatter\"",
        "title: bug: broken frontmatter",
    );
    std::fs::write(&path, raw).unwrap();

    let loaded = b.get(t.uid.clone()).unwrap().unwrap();
    assert_eq!(loaded.title, t.title);
    let mut moved = loaded;
    moved.state = "done".into();
    b.put(moved.clone(), None, PutOptions::default()).unwrap();
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        frontmatter_line(&after, "title"),
        "title: bug: broken frontmatter"
    );

    moved.title = "bug: fixed".into();
    b.put(moved, None, PutOptions::default()).unwrap();
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(frontmatter_line(&after, "title"), "title: \"bug: fixed\"");
}

const HAND_WRITTEN: &str = "\
title: >-
  A long title
  over two lines
created: 2026-12-01
updated: yesterday
priority: high  # the client asked
due: |
  soon
tags:
- home
# areas
- \"work\"
renumbered_from: unknown
possible_duplicate_of: some other note
estimate: 007
notes: |
  one

  # not a comment
  two
links:
- url: https://example.org
  name: Example
";

fn hand_written(d: &std::path::Path, uid: &TaskUid) -> std::path::PathBuf {
    std::fs::write(
        d.join("project.toml"),
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\
         [[fields]]\nname = \"estimate\"\ntype = \"int\"\n\
         [[fields]]\nname = \"notes\"\ntype = \"text\"\n\
         [[fields]]\nname = \"links\"\ntype = \"list<string>\"\n",
    )
    .unwrap();
    let path = d.join("hand.md");
    std::fs::write(
        &path,
        format!(
            "---\nuid: {}\nkey: P-1\nstate: todo\n{HAND_WRITTEN}---\nbody\n",
            uid.as_str()
        ),
    )
    .unwrap();
    path
}

#[test]
fn a_write_changes_only_the_keys_it_is_about() {
    let d = tempfile::tempdir().unwrap();
    let uid = TaskUid::generate();
    let path = hand_written(d.path(), &uid);
    let b = MarkdownBackend::new(d.path().to_path_buf());

    let mut got = b.get(uid.clone()).unwrap().unwrap();
    let read = revision(&got);
    got.state = "done".into();
    got.key = TaskKey::new("P", 9);
    b.put(got, Some(read), PutOptions::default()).unwrap();

    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!(
            "---\nuid: {}\nkey: P-9\nstate: done\n{HAND_WRITTEN}---\nbody\n",
            uid.as_str()
        )
    );
}

#[test]
fn a_changed_key_loses_all_of_its_old_value() {
    for (change, old, new) in [
        (
            (|t: &mut Task| t.tags = vec!["one".into()]) as fn(&mut Task),
            "tags:\n- home\n# areas\n- \"work\"\n",
            "tags: [\"one\"]\n",
        ),
        (
            |t| t.tags.clear(),
            "tags:\n- home\n# areas\n- \"work\"\n",
            "",
        ),
        (
            |t| t.title = "Short".into(),
            "title: >-\n  A long title\n  over two lines\n",
            "title: \"Short\"\n",
        ),
        (
            |t| {
                t.fields
                    .insert("notes".into(), FieldValue::Str("three".into()));
            },
            "notes: |\n  one\n\n  # not a comment\n  two\n",
            "notes: \"three\"\n",
        ),
        (
            |t| {
                t.fields
                    .insert("links".into(), FieldValue::List(vec!["x".into()]));
            },
            "links:\n- url: https://example.org\n  name: Example\n",
            "links: [\"x\"]\n",
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let uid = TaskUid::generate();
        let path = hand_written(d.path(), &uid);
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(before.contains(old), "{old}");
        let b = MarkdownBackend::new(d.path().to_path_buf());

        let mut got = b.get(uid).unwrap().unwrap();
        change(&mut got);
        b.put(got, None, PutOptions::default()).unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before.replace(old, new)
        );
    }
}

#[test]
fn a_priority_set_to_the_value_an_unreadable_one_reads_as_is_written() {
    let d = tempfile::tempdir().unwrap();
    let uid = TaskUid::generate();
    let path = hand_written(d.path(), &uid);
    let b = MarkdownBackend::new(d.path().to_path_buf());

    let got = b.get(uid).unwrap().unwrap();
    assert_eq!(got.priority, Priority::Normal);
    b.put(
        got,
        None,
        PutOptions {
            set: ["priority".to_string()].into(),
            ..Default::default()
        },
    )
    .unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(frontmatter_line(&after, "priority"), "priority: normal");
}

#[test]
fn block_lists_are_read_with_unindented_quoted_and_commented_items() {
    let d = tempfile::tempdir().unwrap();
    let uid = TaskUid::generate();
    let path = hand_written(d.path(), &uid);
    let b = MarkdownBackend::new(d.path().to_path_buf());
    assert_eq!(b.get(uid.clone()).unwrap().unwrap().tags, ["home", "work"]);

    let raw = std::fs::read_to_string(&path).unwrap().replace(
        "tags:\n- home\n# areas\n- \"work\"\n",
        "tags: [home, \"work\"] # areas\n",
    );
    std::fs::write(&path, raw).unwrap();
    assert_eq!(b.get(uid).unwrap().unwrap().tags, ["home", "work"]);
}

#[test]
fn adoption_keeps_a_created_value_cadet_cannot_read() {
    let (d, b) = setup();
    for created in ["2026-12-01", "\"2026-12-01T10:00:00Z\"", "\n  - odd"] {
        let text = format!("---\ntitle: Note\nstate: todo\ncreated: {created}\n---\nbody\n");
        std::fs::write(d.path().join("note.md"), &text).unwrap();
        let uid = TaskUid::generate();
        b.adopt(
            "note.md".into(),
            uid.clone(),
            TaskKey::new("P", 1),
            "2026-12-25T00:00:00Z".parse().unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(d.path().join("note.md")).unwrap(),
            text.replace(
                "---\nbody",
                &format!(
                    "uid: {}\nkey: P-1\nupdated: 2026-12-25T00:00:00Z\n---\nbody",
                    uid.as_str()
                )
            )
        );
    }
}

#[test]
fn a_new_task_takes_the_next_free_file_name() {
    let (d, b) = setup();
    let taken = ["Buy-Milk.md", "buy-milk-p-1.md", "buy-milk-P-1-2.md"];
    for name in taken {
        std::fs::write(d.path().join(name), name).unwrap();
    }
    let ignores_case = d.path().join("BUY-MILK.md").exists();
    let mut t = task("Buy milk");
    t.key = TaskKey::new("P", 1);
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    for name in taken {
        assert_eq!(std::fs::read_to_string(d.path().join(name)).unwrap(), name);
    }
    let path = b.location_of(t.uid).unwrap().unwrap();
    let expected = if ignores_case {
        "buy-milk-P-1-3.md"
    } else {
        "buy-milk.md"
    };
    assert!(path.ends_with(expected), "{path}");
}

#[test]
fn tasks_created_at_the_same_moment_do_not_replace_each_other() {
    let (d, _) = setup();
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let b = MarkdownBackend::new(d.path().to_path_buf());
                for _ in 0..20 {
                    let mut t = task("Same title");
                    t.key = TaskKey::new("P", 1);
                    start.wait();
                    b.put(t, None, PutOptions::default()).unwrap();
                }
            });
        }
    });
    let b = MarkdownBackend::new(d.path().to_path_buf());
    let ChangeSet::Snapshot { tasks, .. } = b.scan(None).unwrap() else {
        panic!("expected a snapshot");
    };
    assert_eq!(tasks.len(), 160);
}

#[test]
fn put_writes_a_readable_slug_filename() {
    let (d, b) = setup();
    b.put(task("Buy Oat Milk"), None, PutOptions::default())
        .unwrap();
    assert!(d.path().join("buy-oat-milk.md").exists());
}

#[test]
fn stale_expected_revision_is_rejected() {
    let (_d, b) = setup();
    let t = task("x");
    let rev = b.put(t.clone(), None, PutOptions::default()).unwrap();
    let mut t2 = t.clone();
    t2.title = "y".into();
    b.put(t2, Some(rev.clone()), PutOptions::default()).unwrap();
    let mut t3 = t.clone();
    t3.title = "z".into();
    assert!(matches!(
        b.put(t3, Some(rev), PutOptions::default()),
        Err(BackendError::RevisionMismatch)
    ));
}

#[test]
fn scan_returns_a_complete_snapshot_with_parsed_tasks() {
    let (_d, b) = setup();
    b.put(task("one"), None, PutOptions::default()).unwrap();
    b.put(task("two"), None, PutOptions::default()).unwrap();
    match b.scan(None).unwrap() {
        ChangeSet::Snapshot {
            snapshot, tasks, ..
        } => {
            assert!(snapshot.complete);
            assert_eq!(snapshot.observed.len(), 2);
            // Parsed content rides along so callers never re-read the files.
            assert_eq!(tasks.len(), 2);
            let mut titles: Vec<_> = tasks.values().map(|t| t.title.clone()).collect();
            titles.sort();
            assert_eq!(titles, vec!["one".to_string(), "two".to_string()]);
        }
        _ => panic!("fs backend must return a Snapshot, never a Delta"),
    }
}

// Deletion guard 4 — "a cloud placeholder is never absence" — cannot be tested in
// `core`, which has no I/O. It is enforced here: a dataless file makes the snapshot
// incomplete, and guard 1 then forbids inferring deletion from it. Without this test
// the guard is asserted by no task at all.
#[cfg(target_os = "macos")]
#[test]
fn a_placeholder_file_makes_the_snapshot_incomplete() {
    let (d, b) = setup();
    b.put(task("real"), None, PutOptions::default()).unwrap();
    // An evicted iCloud file is represented by a `.name.icloud` sidecar.
    std::fs::write(d.path().join("evicted.md"), "---\nstate: todo\n---\n").unwrap();
    std::fs::write(d.path().join(".evicted.md.icloud"), "").unwrap();

    match b.scan(None).unwrap() {
        ChangeSet::Snapshot { snapshot, .. } => {
            assert!(
                !snapshot.complete,
                "a placeholder must make the snapshot incomplete, or guard 1 cannot fire"
            );
        }
        _ => panic!("fs backend must return a Snapshot"),
    }
}

#[test]
fn adopt_stamps_uid_and_key_into_an_existing_file() {
    let (d, b) = setup();
    let path = d.path().join("hand-written.md");
    std::fs::write(&path, "---\nstate: todo\ntitle: Hand made\n---\nbody\n").unwrap();

    let uid = TaskUid::generate();
    let key = TaskKey::new("P", 7);
    let t = b
        .adopt(
            "hand-written.md".into(),
            uid.clone(),
            key.clone(),
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
        .unwrap();

    assert_eq!(t.uid, uid);
    assert_eq!(t.key, key);
    assert_eq!(t.title, "Hand made");
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("uid: "));
    assert!(raw.contains("key: P-7"));
    assert!(
        raw.contains("title: Hand made"),
        "the original title must survive"
    );
    assert!(raw.contains("body"), "the body must survive");
}

// Covers all three shapes an undeclared key can take in one document, so
// this can no longer pass while two of the three are silently deleted: a
// plain scalar happened to survive by accident (it was swept into
// `task.fields` and written back unchanged), while a block list or nested
// map — which `Frontmatter::get` cannot even represent as a scalar — was
// deleted outright by the removal loop.
#[test]
fn unknown_keys_survive_a_write() {
    let (d, b) = setup();
    let t = task("x");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let path = d.path().join("x.md");
    let raw = std::fs::read_to_string(&path).unwrap();
    let with_extras = raw.replace(
        "state: todo",
        "state: todo\nmystery: keep-me\nextra_list:\n  - one\n  - two\nmeta:\n  owner: alice\n  weight: 3",
    );
    std::fs::write(&path, with_extras).unwrap();

    let mut t2 = b.get(t.uid.clone()).unwrap().unwrap();
    t2.state = "done".into();
    b.put(t2, None, PutOptions::default()).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("mystery: keep-me"),
        "an undeclared scalar must survive a write"
    );
    assert!(
        after.contains("extra_list:\n  - one\n  - two"),
        "an undeclared block list must survive a write"
    );
    assert!(
        after.contains("meta:\n  owner: alice\n  weight: 3"),
        "an undeclared nested map must survive a write"
    );
}

#[test]
fn an_unmanaged_block_list_survives_a_write() {
    let (d, b) = setup();
    let t = task("has block list");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let path = d.path().join("has-block-list.md");
    let raw = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        raw.replace("state: todo", "state: todo\nextra_list:\n  - one\n  - two"),
    )
    .unwrap();

    let mut t2 = b.get(t.uid.clone()).unwrap().unwrap();
    t2.state = "done".into();
    b.put(t2, None, PutOptions::default()).unwrap();

    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("extra_list:\n  - one\n  - two"),
        "an undeclared block list must survive a write byte-identical"
    );
}

#[test]
fn an_unmanaged_nested_map_survives_a_write() {
    let (d, b) = setup();
    let t = task("has nested map");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let path = d.path().join("has-nested-map.md");
    let raw = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        raw.replace(
            "state: todo",
            "state: todo\nmeta:\n  owner: alice\n  weight: 3",
        ),
    )
    .unwrap();

    let mut t2 = b.get(t.uid.clone()).unwrap().unwrap();
    t2.state = "done".into();
    b.put(t2, None, PutOptions::default()).unwrap();

    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("meta:\n  owner: alice\n  weight: 3"),
        "an undeclared nested map must survive a write byte-identical"
    );
}

#[test]
fn an_unmanaged_scalar_key_does_not_break_validation() {
    let (d, b) = setup();
    let t = task("has scalar");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let path = d.path().join("has-scalar.md");
    let raw = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        raw.replace("state: todo", "state: todo\nnote_to_self: remember this"),
    )
    .unwrap();

    let got = b.get(t.uid.clone()).unwrap().unwrap();
    let cfg = b.load_project().unwrap();
    assert!(validate_task(&got, &cfg).is_ok());
}

#[test]
fn a_declared_field_removed_from_the_task_is_removed_from_the_file() {
    let (d, b) = setup();
    let mut t = task("has an amount");
    t.fields.insert("estimate".into(), FieldValue::Int(8));
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let path = d.path().join("has-an-amount.md");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("estimate: 8")
    );

    let mut t2 = t.clone();
    t2.fields.clear();
    b.put(t2, None, PutOptions::default()).unwrap();

    assert!(
        !std::fs::read_to_string(&path).unwrap().contains("estimate"),
        "a declared field removed from the task must be removed from the file"
    );
}

/// A *declared* field whose on-disk value is not the shape its declared type
/// demands cannot be read into `task.fields` — and must therefore not be a
/// candidate for the removal loop either. Otherwise a plausible hand-edit
/// (writing a scalar field as a block list, or as a nested map) is silently
/// deleted by the next ordinary `cadet done`.
#[test]
fn a_declared_field_with_a_mismatched_shape_is_preserved_not_deleted() {
    let (d, b) = setup();
    let t = task("hand edited");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let path = d.path().join("hand-edited.md");
    let raw = std::fs::read_to_string(&path).unwrap();
    // `estimate` is declared `int` and `owner` declared `str`; neither can
    // be read as a scalar in these shapes.
    std::fs::write(
        &path,
        raw.replace(
            "state: todo",
            "state: todo\nestimate:\n  - 3\n  - 5\nowner:\n  name: alice\n  team: core",
        ),
    )
    .unwrap();

    let mut t2 = b.get(t.uid.clone()).unwrap().unwrap();
    t2.state = "done".into();
    b.put(t2, None, PutOptions::default()).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("estimate:\n  - 3\n  - 5"),
        "a declared field written as a block list must survive:\n{after}"
    );
    assert!(
        after.contains("owner:\n  name: alice\n  team: core"),
        "a declared field written as a nested map must survive:\n{after}"
    );
}

#[test]
fn list_items_containing_commas_round_trip_intact() {
    let (_d, b) = setup();
    let mut t = task("commas");
    t.fields.insert(
        "labels".into(),
        FieldValue::List(vec![
            "has,comma".into(),
            "plain".into(),
            r#"C:\tmp,"quoted""#.into(),
        ]),
    );
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    let got = b.get(t.uid.clone()).unwrap().unwrap();
    assert_eq!(
        got.fields.get("labels"),
        Some(&FieldValue::List(vec![
            "has,comma".into(),
            "plain".into(),
            r#"C:\tmp,"quoted""#.into(),
        ]))
    );
}

#[test]
fn tags_containing_commas_round_trip_intact() {
    let (_d, b) = setup();
    let mut t = task("tag commas");
    t.tags = vec!["has,comma".into(), "plain".into()];
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    let got = b.get(t.uid.clone()).unwrap().unwrap();
    assert_eq!(got.tags, vec!["has,comma".to_string(), "plain".to_string()]);
}

#[test]
fn yaml_sensitive_tags_are_quoted_and_round_trip() {
    let (d, b) = setup();
    let mut t = task("yaml tags");
    t.tags = vec![
        "plain".into(),
        "bug: urgent".into(),
        "[nested]".into(),
        "#hash".into(),
        "true".into(),
    ];
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    let path = d
        .path()
        .join(b.location_of(t.uid.clone()).unwrap().unwrap());
    let raw = std::fs::read_to_string(path).unwrap();
    assert!(
        raw.contains(r##"tags: ["plain", "bug: urgent", "[nested]", "#hash", "true"]"##),
        "{raw}"
    );
    assert_eq!(b.get(t.uid.clone()).unwrap().unwrap().tags, t.tags);
}

#[test]
fn delete_removes_the_file() {
    let (d, b) = setup();
    let t = task("gone");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    b.delete(t.uid, None).unwrap();
    assert!(!d.path().join("gone.md").exists());
}

#[test]
fn custom_fields_round_trip_through_put_and_get() {
    let (_d, b) = setup();
    let mut t = task("with fields");
    t.fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    t.fields.insert("estimate".into(), FieldValue::Int(5));
    t.fields.insert(
        "labels".into(),
        FieldValue::List(vec!["a".into(), "b".into()]),
    );
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    let got = b.get(t.uid.clone()).unwrap().unwrap();
    assert_eq!(
        got.fields.get("owner"),
        Some(&FieldValue::Str("alice".into()))
    );
    assert_eq!(got.fields.get("estimate"), Some(&FieldValue::Int(5)));
    assert_eq!(
        got.fields.get("labels"),
        Some(&FieldValue::List(vec!["a".into(), "b".into()]))
    );
}

#[test]
fn removing_a_custom_field_removes_it_from_the_file() {
    let (d, b) = setup();
    let mut t = task("has field");
    t.fields
        .insert("owner".into(), FieldValue::Str("alice".into()));
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let path = d.path().join("has-field.md");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("owner: \"alice\"")
    );

    let mut t2 = t.clone();
    t2.fields.clear();
    b.put(t2, None, PutOptions::default()).unwrap();

    assert!(
        !std::fs::read_to_string(&path).unwrap().contains("owner"),
        "a field removed from the task must be removed from the file"
    );
}

#[test]
fn a_typed_custom_field_passes_validation_after_a_round_trip() {
    let (_d, b) = setup();
    let mut t = task("typed");
    t.fields.insert("estimate".into(), FieldValue::Int(3));
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    let got = b.get(t.uid.clone()).unwrap().unwrap();
    let cfg = b.load_project().unwrap();
    assert!(validate_task(&got, &cfg).is_ok());
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_does_not_abort_the_scan() {
    use std::os::unix::fs::PermissionsExt;

    let (d, b) = setup();
    b.put(task("one"), None, PutOptions::default()).unwrap();
    b.put(task("two"), None, PutOptions::default()).unwrap();
    b.put(task("three"), None, PutOptions::default()).unwrap();

    let locked = d.path().join("locked.md");
    std::fs::write(&locked, "---\nstate: todo\ntitle: locked\n---\nbody\n").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

    let result = b.scan(None);

    // Restore permissions so the tempdir can clean itself up afterwards.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();

    match result.unwrap() {
        ChangeSet::Snapshot {
            snapshot, tasks, ..
        } => {
            assert!(
                !snapshot.complete,
                "an unreadable file must make the snapshot incomplete"
            );
            assert_eq!(tasks.len(), 3, "the readable tasks must still come back");
        }
        _ => panic!("fs backend must return a Snapshot"),
    }
}

#[test]
fn put_with_an_expected_revision_on_a_missing_task_is_rejected() {
    let (_d, b) = setup();
    let t = task("never written");
    let bogus_rev = revision(&t);
    assert!(matches!(
        b.put(t, Some(bogus_rev), PutOptions::default()),
        Err(BackendError::RevisionMismatch)
    ));
}

#[test]
fn changing_a_title_does_not_rename_the_file() {
    let (d, b) = setup();
    let t = task("Original Title");
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let path = d.path().join("original-title.md");
    assert!(path.exists());

    let mut t2 = t.clone();
    t2.title = "Renamed Title".into();
    b.put(t2, None, PutOptions::default()).unwrap();

    assert!(path.exists(), "the file must not be renamed");
    assert!(!d.path().join("renamed-title.md").exists());
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("title: \"Renamed Title\""),
        "the new title must be spliced in place"
    );
}

/// The other half of `LocalDbBackend`'s
/// `save_project_is_unsupported_rather_than_lossy`. Both backends decline for
/// the same reason — a from-scratch renderer would destroy the comments,
/// unmodelled keys and section ordering `render_project_toml` exists to
/// preserve — so both must decline the same WAY. The CLI already matches on
/// `Unsupported` to phrase capability errors for `undo` and `adopt`; an
/// `Io("… not implemented in milestone 1")` here reads to that matcher as a
/// real I/O failure and would be reported as one.
#[test]
fn save_project_is_unsupported_rather_than_a_bare_io_error() {
    let (d, b) = setup();
    let before = std::fs::read_to_string(d.path().join("project.toml")).unwrap();

    let cfg = b.load_project().unwrap();
    let err = b.save_project(cfg).unwrap_err();
    assert!(
        matches!(err, BackendError::Unsupported { .. }),
        "save_project must report Unsupported, as the other backend does: {err:?}"
    );

    let after = std::fs::read_to_string(d.path().join("project.toml")).unwrap();
    assert_eq!(
        before, after,
        "an Unsupported save_project must not touch the file at all"
    );
}

/// Proves the reusable contract in `cadet_core::conformance` is not just
/// self-consistent but actually satisfied by the only real implementation of
/// `Backend` — the whole point of extracting the suite.
#[test]
fn fs_backend_satisfies_the_conformance_suite() {
    let (_d, b) = setup();
    assert_scan_is_a_complete_snapshot(&b);
    assert_round_trip(&b, rich("Round trip"));
    assert_stale_revision_is_rejected(&b, task("Stale revision"));
    assert_delete_removes_the_task(&b, task("Deletable"));
    assert_scan_detects_a_change(&b, task("Changeable"));
    assert_default_put_carries_the_task_forward(&b, task("Carried forward"));
    assert_prefix_rename(&b, task("Prefix rename"), "REN");
}

#[cfg(unix)]
#[test]
fn scan_records_unreadable_paths_and_keys() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (d, b) = setup();
    let t = b.put(task("healthy"), None, PutOptions::default()).unwrap();
    let _ = t;

    let latin1 = d.path().join("latin1.md");
    std::fs::write(
        &latin1,
        b"---\nkey: T-42\nstate: todo\ntitle: caf\xe9\n---\nbody\n",
    )
    .unwrap();

    let locked = d.path().join("locked.md");
    std::fs::write(&locked, "---\nstate: todo\ntitle: locked\n---\nbody\n").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

    let broken = d.path().join("broken.md");
    symlink(d.path().join("missing-target.md"), &broken).unwrap();

    let res = b.scan(None);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();

    let ChangeSet::Snapshot { snapshot, .. } = res.unwrap() else {
        panic!("expected snapshot");
    };
    assert!(!snapshot.complete);
    assert_eq!(
        snapshot.unreadable,
        vec!["broken.md", "latin1.md", "locked.md"]
    );
    assert_eq!(snapshot.unreadable_keys, vec![TaskKey::new("T", 42)]);
}

#[cfg(target_os = "macos")]
#[test]
fn scan_records_unmaterialised_placeholders() {
    let (d, b) = setup();
    let placeholder = d.path().join("cloud.md");
    std::fs::write(&placeholder, "---\nstate: todo\ntitle: cloud\n---\n").unwrap();
    std::fs::write(d.path().join(".cloud.md.icloud"), b"").unwrap();

    let ChangeSet::Snapshot { snapshot, .. } = b.scan(None).unwrap() else {
        panic!("expected snapshot");
    };
    assert!(!snapshot.complete);
    assert_eq!(snapshot.unmaterialised, vec!["cloud.md"]);
}

#[cfg(unix)]
#[test]
fn ownership_checks_skip_unrelated_unreadable_files_and_name_target_if_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    let (d, b) = setup();
    std::fs::write(
        d.path().join("project.toml"),
        "[project]\nid = \"t\"\nname = \"Test\"\nprefix = \"T\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\n\
         [[fields]]\nname = \"owner\"\ntype = \"str\"\nrequired = false\n",
    )
    .unwrap();
    let healthy = task("healthy");
    b.put(healthy.clone(), None, PutOptions::default()).unwrap();

    let bad = task("bad");
    b.put(bad.clone(), None, PutOptions::default()).unwrap();
    let bad_path = d.path().join("bad.md");
    std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    let unowned = b.unowned_task_uids();
    let check_healthy = b.check_ownership(healthy.uid.clone());
    let check_bad = b.check_ownership(bad.uid.clone());

    std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert_eq!(unowned.unwrap(), vec![healthy.uid]);
    check_healthy.unwrap();
    let err = check_bad.unwrap_err().to_string();
    assert!(err.contains("bad.md"), "expected bad.md in error: {err}");
}

#[test]
fn merge_text_refuses_non_task_and_changed_uid_with_and_without_concurrent_change() {
    let (_d, b) = setup();
    let mut t = task("valid");
    t.key = TaskKey::new("T", 1);
    b.put(t.clone(), None, PutOptions::default()).unwrap();
    let original = b.read_text(t.uid.clone()).unwrap().unwrap();
    let disk_before = std::fs::read(&original.path).unwrap();

    for bad in [
        "just some words, no frontmatter\n".to_string(),
        original.text.replacen("\n---\n", "\n", 1),
    ] {
        let err = b.merge_text(original.clone(), bad.clone()).unwrap_err();
        assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
        assert_eq!(std::fs::read(&original.path).unwrap(), disk_before);
    }

    let other_uid = TaskUid::generate();
    let changed_uid = original.text.replace(t.uid.as_str(), other_uid.as_str());
    let err = b
        .merge_text(original.clone(), changed_uid.clone())
        .unwrap_err();
    assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
    assert_eq!(std::fs::read(&original.path).unwrap(), disk_before);

    let concurrent = original.text.replace("state: todo", "state: doing");
    std::fs::write(&original.path, &concurrent).unwrap();
    let concurrent_bytes = std::fs::read(&original.path).unwrap();

    let merge_res = b
        .merge_text(
            original.clone(),
            "just some words, no frontmatter\n".to_string(),
        )
        .unwrap();
    assert!(matches!(merge_res, TextMerge::Conflict(_)), "{merge_res:?}");
    assert_eq!(std::fs::read(&original.path).unwrap(), concurrent_bytes);

    let err = b.merge_text(original.clone(), changed_uid).unwrap_err();
    assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
    assert_eq!(std::fs::read(&original.path).unwrap(), concurrent_bytes);

    let crlf_path = std::path::PathBuf::from(&original.path);
    let crlf = concurrent.replace('\n', "\r\n");
    std::fs::write(&crlf_path, &crlf).unwrap();
    let crlf_orig = b.read_text(t.uid).unwrap().unwrap();
    let err = b
        .merge_text(crlf_orig.clone(), crlf.replacen("\r\n---\r\n", "\r\n", 1))
        .unwrap_err();
    assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
    assert_eq!(std::fs::read(&crlf_path).unwrap(), crlf.as_bytes());
}

#[test]
fn odd_yaml_field_values_read_cleanly_and_survive_unrelated_writes_byte_for_byte() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("project.toml"),
        r#"
[project]
id = "t"
name = "Test"
prefix = "T"

[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[[fields]]
name = "owner"
type = "str"

[[fields]]
name = "empty_int"
type = "int"

[[fields]]
name = "null_int"
type = "int"

[[fields]]
name = "tilde_float"
type = "float"

[[fields]]
name = "comment_only_str"
type = "str"

[[fields]]
name = "quoted_null_str"
type = "str"

[[fields]]
name = "quoted_empty_str"
type = "str"

[[fields]]
name = "quoted_tilde_str"
type = "str"

[[fields]]
name = "quoted_bool_str"
type = "str"

[[fields]]
name = "hash_str"
type = "str"

[[fields]]
name = "hash_text"
type = "text"

[[fields]]
name = "null_title_str"
type = "str"

[[fields]]
name = "null_upper_str"
type = "str"

[[fields]]
name = "commented_int"
type = "int"

[[fields]]
name = "commented_float"
type = "float"

[[fields]]
name = "nan_float"
type = "float"

[[fields]]
name = "inf_float"
type = "float"

[[fields]]
name = "bool_title"
type = "bool"

[[fields]]
name = "bool_upper"
type = "bool"

[[fields]]
name = "bool_false_title"
type = "bool"

[[fields]]
name = "bool_false_upper"
type = "bool"

[[fields]]
name = "commented_date"
type = "date"

[[fields]]
name = "commented_dt"
type = "datetime"

[[fields]]
name = "commented_enum"
type = "enum"
values = ["s", "m", "l"]

[[fields]]
name = "hash_enum"
type = "enum"
values = ["foo #bar", "m"]

[[fields]]
name = "null_list"
type = "list<string>"

[[fields]]
name = "hash_list"
type = "list<string>"

[[fields]]
name = "bad_int"
type = "int"

[[fields]]
name = "req_empty"
type = "int"
required = true

[[fields]]
name = "req_list_null"
type = "list<string>"
required = true

[[fields]]
name = "req_list_tilde"
type = "list<string>"
required = true
"#,
    )
    .unwrap();
    let b = MarkdownBackend::new(d.path().to_path_buf());
    let uid = TaskUid::generate();
    let path = d.path().join("odd.md");
    let before = format!(
        "---\n\
uid: {}\n\
key: T-1\n\
title: \"Odd values\"\n\
state: todo\n\
created: 2026-01-01T00:00:00Z\n\
updated: 2026-01-01T00:00:00Z\n\
empty_int:\n\
null_int: null # unset\n\
tilde_float: ~ # approx\n\
comment_only_str: # nothing yet\n\
quoted_null_str: \"null\"\n\
quoted_empty_str: \"\"\n\
quoted_tilde_str: \"~\"\n\
quoted_bool_str: \"True\"\n\
hash_str: Fix #12\n\
hash_text: Check #99\n\
null_title_str: Null\n\
null_upper_str: NULL\n\
commented_int: 5 # hours\n\
commented_float: 1.5 # weight\n\
nan_float: nan\n\
inf_float: inf\n\
bool_title: True # reviewed\n\
bool_upper: TRUE\n\
bool_false_title: False\n\
bool_false_upper: FALSE # no\n\
commented_date: 2026-08-10 # Q3\n\
commented_dt: 2026-08-10T12:00:00Z # utc\n\
commented_enum: \"m\" # medium\n\
hash_enum: foo #bar\n\
null_list: ~\n\
hash_list:\n\
  - fix #12\n\
  - beta\n\
bad_int: 3h\n\
req_empty:\n\
req_list_null: null\n\
req_list_tilde: ~\n\
---\n\
\n\
Body stays.\n",
        uid.as_str()
    );
    std::fs::write(&path, &before).unwrap();

    let got = b.get(uid.clone()).unwrap().unwrap();
    assert!(!got.fields.contains_key("empty_int"));
    assert!(!got.fields.contains_key("null_int"));
    assert!(!got.fields.contains_key("tilde_float"));
    assert_eq!(
        got.fields.get("comment_only_str"),
        Some(&FieldValue::Str("# nothing yet".into()))
    );
    assert!(!got.fields.contains_key("null_list"));
    assert!(!got.fields.contains_key("null_title_str"));
    assert!(!got.fields.contains_key("null_upper_str"));
    assert_eq!(
        got.fields.get("quoted_null_str"),
        Some(&FieldValue::Str("null".into()))
    );
    assert_eq!(
        got.fields.get("quoted_empty_str"),
        Some(&FieldValue::Str("".into()))
    );
    assert_eq!(
        got.fields.get("quoted_tilde_str"),
        Some(&FieldValue::Str("~".into()))
    );
    assert_eq!(
        got.fields.get("quoted_bool_str"),
        Some(&FieldValue::Str("True".into()))
    );
    assert_eq!(
        got.fields.get("hash_str"),
        Some(&FieldValue::Str("Fix #12".into()))
    );
    assert_eq!(
        got.fields.get("hash_text"),
        Some(&FieldValue::Str("Check #99".into()))
    );
    assert_eq!(got.fields.get("commented_int"), Some(&FieldValue::Int(5)));
    assert_eq!(
        got.fields.get("commented_float"),
        Some(&FieldValue::Float(1.5))
    );
    assert_eq!(
        got.fields.get("nan_float"),
        Some(&FieldValue::Str("nan".into()))
    );
    assert_eq!(
        got.fields.get("inf_float"),
        Some(&FieldValue::Str("inf".into()))
    );
    assert_eq!(got.fields.get("bool_title"), Some(&FieldValue::Bool(true)));
    assert_eq!(got.fields.get("bool_upper"), Some(&FieldValue::Bool(true)));
    assert_eq!(
        got.fields.get("bool_false_title"),
        Some(&FieldValue::Bool(false))
    );
    assert_eq!(
        got.fields.get("bool_false_upper"),
        Some(&FieldValue::Bool(false))
    );
    assert_eq!(
        got.fields.get("commented_date"),
        Some(&FieldValue::Date("2026-08-10".into()))
    );
    assert_eq!(
        got.fields.get("commented_dt"),
        Some(&FieldValue::Date("2026-08-10T12:00:00Z".into()))
    );
    assert_eq!(
        got.fields.get("commented_enum"),
        Some(&FieldValue::Str("m".into()))
    );
    assert_eq!(
        got.fields.get("hash_enum"),
        Some(&FieldValue::Str("foo #bar".into()))
    );
    assert_eq!(
        got.fields.get("hash_list"),
        Some(&FieldValue::List(vec!["fix #12".into(), "beta".into()]))
    );
    assert_eq!(
        got.fields.get("bad_int"),
        Some(&FieldValue::Str("3h".into()))
    );
    assert_eq!(
        got.fields.get("req_empty"),
        Some(&FieldValue::Str("".into()))
    );
    assert_eq!(
        got.fields.get("req_list_null"),
        Some(&FieldValue::List(vec!["null".into()]))
    );
    assert_eq!(
        got.fields.get("req_list_tilde"),
        Some(&FieldValue::List(vec!["~".into()]))
    );

    let extras = b.transfer_extras(uid.clone()).unwrap();
    assert!(
        !extras.iter().any(|e| e.name == "commented_enum"),
        "commented typed scalar should not be reported as non-scalar: {extras:?}"
    );

    let mut moved = got.clone();
    moved.state = "doing".into();
    moved.updated = "2026-02-02T00:00:00Z".parse().unwrap();
    b.put(moved.clone(), Some(revision(&got)), PutOptions::default())
        .unwrap();

    let after_move = std::fs::read_to_string(&path).unwrap();
    let expected_move = before.replace("state: todo\n", "state: doing\n").replace(
        "updated: 2026-01-01T00:00:00Z\n",
        "updated: 2026-02-02T00:00:00Z\n",
    );
    assert_eq!(after_move, expected_move);

    let mut set_one = moved.clone();
    set_one
        .fields
        .insert("empty_int".into(), FieldValue::Int(7));
    set_one.updated = "2026-03-03T00:00:00Z".parse().unwrap();
    b.put(
        set_one,
        Some(revision(&moved)),
        PutOptions {
            set: std::collections::BTreeSet::from(["empty_int".into()]),
            ..Default::default()
        },
    )
    .unwrap();

    let after_set = std::fs::read_to_string(&path).unwrap();
    let expected_set = expected_move
        .replace("empty_int:\n", "empty_int: 7\n")
        .replace(
            "updated: 2026-02-02T00:00:00Z\n",
            "updated: 2026-03-03T00:00:00Z\n",
        );
    assert_eq!(after_set, expected_set);
}

#[test]
fn owner_empty_and_null_stay_present_and_unsafe_for_ownership() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("project.toml"),
        "[project]\nid = \"t\"\nname = \"Test\"\nprefix = \"T\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\n\
         [[fields]]\nname = \"owner\"\ntype = \"str\"\nrequired = false\n",
    )
    .unwrap();
    let b = MarkdownBackend::new(d.path().to_path_buf());
    let unsafe_cases = [
        ("owner:", ""),
        ("owner: null", "null"),
        ("owner: NULL", "NULL"),
        ("owner: Null", "Null"),
        ("owner: ~", "~"),
        ("owner: \"\"", ""),
        ("owner: # note", "# note"),
        ("owner: null # note", "null # note"),
        ("owner: ~ # note", "~ # note"),
        ("owner: \"\" # note", "\"\" # note"),
    ];
    for (idx, (line, expected_str)) in unsafe_cases.into_iter().enumerate() {
        let uid = TaskUid::generate();
        let path = d.path().join(format!("task-{idx}.md"));
        std::fs::write(
            &path,
            format!(
                "---\nuid: {}\nkey: T-{}\ntitle: \"x\"\nstate: todo\n{line}\n---\n",
                uid.as_str(),
                idx + 1
            ),
        )
        .unwrap();
        let task = b.get(uid.clone()).unwrap().unwrap();
        assert_eq!(
            task.fields.get("owner"),
            Some(&FieldValue::Str(expected_str.into())),
            "`{line}` must not read as absent for owner"
        );
        assert!(
            matches!(
                b.check_ownership(uid.clone()),
                Err(BackendError::UnsafeOwnership(_))
            ),
            "`{line}` must stay unsafe for ownership"
        );
    }
    for (idx, line) in ["owner: alice # note", "owner: \"alice\" # note"]
        .into_iter()
        .enumerate()
    {
        let uid = TaskUid::generate();
        let path = d.path().join(format!("owned-{idx}.md"));
        std::fs::write(
            &path,
            format!(
                "---\nuid: {}\nkey: T-{}\ntitle: \"x\"\nstate: todo\n{line}\n---\n",
                uid.as_str(),
                100 + idx
            ),
        )
        .unwrap();
        assert!(b.check_ownership(uid).is_ok(), "`{line}` should be owned");
    }
    assert!(b.unowned_task_uids().unwrap().is_empty());
}

#[test]
fn date_and_due_values_with_newlines_are_quoted_instead_of_injecting_lines() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("project.toml"),
        "[project]\nid = \"t\"\nname = \"Test\"\nprefix = \"T\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\n\
         [[fields]]\nname = \"start\"\ntype = \"date\"\n",
    )
    .unwrap();
    let b = MarkdownBackend::new(d.path().to_path_buf());
    let mut t = task("Newline check");
    t.due = Some("2026-08-10\nstate: done".into());
    t.fields.insert(
        "start".into(),
        FieldValue::Date("2026-08-10\npriority: high".into()),
    );
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    let raw = std::fs::read_to_string(d.path().join("newline-check.md")).unwrap();
    assert_eq!(raw.matches("\nstate: ").count(), 1, "{raw}");
    assert_eq!(raw.matches("\npriority: ").count(), 1, "{raw}");
    assert!(raw.contains(r#"due: "2026-08-10\nstate: done""#), "{raw}");
    assert!(
        raw.contains(r#"start: "2026-08-10\npriority: high""#),
        "{raw}"
    );
}

#[test]
fn non_ulid_parent_lines_are_preserved_and_ignored_while_valid_ulid_round_trips() {
    let (d, b) = setup();
    let parent_uid = TaskUid::generate();

    for (idx, line) in [
        "parent: [[Project Note]]",
        "parent: \"My Epic\"",
        "parent: 42",
        "parent: [a, b]",
        "parent:\n  nested: value",
        &format!("\"parent\": {}", parent_uid.as_str()),
        &format!(
            "parent: {}\nparent: {}",
            parent_uid.as_str(),
            TaskUid::generate().as_str()
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let uid = TaskUid::generate();
        let path = d.path().join(format!("user-parent-{idx}.md"));
        let original = format!(
            "---\nuid: {}\nkey: T-{}\ntitle: \"Task {idx}\"\nstate: todo\n{line}\n---\nbody\n",
            uid.as_str(),
            idx + 10
        );
        std::fs::write(&path, &original).unwrap();

        let loaded = b.get(uid.clone()).unwrap().unwrap();
        assert_eq!(
            loaded.parent, None,
            "line `{line}` must not parse as parent"
        );
        assert!(
            b.has_unrecognized_parent(uid.clone()).unwrap(),
            "line `{line}` must report has_unrecognized_parent"
        );

        let mut edited = loaded.clone();
        edited.title = format!("Edited {idx}");
        b.put(edited, Some(revision(&loaded)), PutOptions::default())
            .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains(line),
            "unrelated edit must preserve `{line}` byte-for-byte:\n{after}"
        );
    }

    let mut child = task("Valid parent child");
    child.parent = Some(parent_uid.clone());
    b.put(child.clone(), None, PutOptions::default()).unwrap();
    let loaded_child = b.get(child.uid.clone()).unwrap().unwrap();
    assert_eq!(loaded_child.parent, Some(parent_uid.clone()));
    assert!(!b.has_unrecognized_parent(child.uid.clone()).unwrap());
    let file_with_parent = std::fs::read_to_string(d.path().join("valid-parent-child.md")).unwrap();
    assert!(
        file_with_parent.contains(&format!("parent: {}\n", parent_uid.as_str())),
        "{file_with_parent}"
    );

    let mut cleared = loaded_child.clone();
    cleared.parent = None;
    let mut set = std::collections::BTreeSet::new();
    set.insert("parent".to_string());
    b.put(
        cleared,
        Some(revision(&loaded_child)),
        PutOptions {
            set,
            ..PutOptions::default()
        },
    )
    .unwrap();
    let file_cleared = std::fs::read_to_string(d.path().join("valid-parent-child.md")).unwrap();
    assert!(!file_cleared.contains("parent:"), "{file_cleared}");
}

#[test]
fn scan_records_unidentified_parents_and_legacy_parent_field_config_is_refused() {
    let (d, b) = setup();
    let parent_uid = TaskUid::generate();
    std::fs::write(
        d.path().join("loose-child.md"),
        format!(
            "---\ntitle: \"Loose child\"\nstate: todo\nparent: {}\n---\n",
            parent_uid.as_str()
        ),
    )
    .unwrap();
    let ChangeSet::Snapshot { snapshot, .. } = b.scan(None).unwrap() else {
        panic!("expected snapshot");
    };
    assert_eq!(
        snapshot.unidentified_parents,
        vec![("loose-child.md".to_string(), parent_uid)]
    );

    std::fs::write(
        d.path().join("project.toml"),
        "[project]\nid = \"t\"\nname = \"Test\"\nprefix = \"T\"\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\n\
         [[fields]]\nname = \"parent\"\ntype = \"string\"\n",
    )
    .unwrap();
    let err = b.load_project().unwrap_err().to_string();
    assert!(
        err.contains("parent") && err.contains("reserved"),
        "expected reserved parent field message: {err}"
    );
}

#[test]
fn adopt_with_possible_duplicate_of_writes_identity_and_hint_together() {
    let (d, b) = setup();
    let source_uid = TaskUid::generate();
    let path = d.path().join("copy.md");
    std::fs::write(
        &path,
        format!(
            "---\nuid: {}\nkey: P-1\ntitle: \"Copied\"\nstate: todo\ncreated: 2026-01-01T00:00:00Z\ncustom_note: keep me\n---\nbody\n",
            source_uid.as_str()
        ),
    )
    .unwrap();

    let new_uid = TaskUid::generate();
    let new_key = TaskKey::new("P", 8);
    let adopted = b
        .adopt(
            "copy.md".into(),
            new_uid.clone(),
            new_key.clone(),
            "2026-02-01T00:00:00Z".parse().unwrap(),
            Some(source_uid.clone()),
        )
        .unwrap();

    assert_eq!(adopted.uid, new_uid);
    assert_eq!(adopted.key, new_key);
    assert_eq!(adopted.possible_duplicate_of, Some(source_uid.clone()));
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains(&format!("uid: {}", new_uid.as_str())));
    assert!(raw.contains("key: P-8"));
    assert!(raw.contains(&format!("possible_duplicate_of: {}", source_uid.as_str())));
    assert!(raw.contains("created: 2026-01-01T00:00:00Z"));
    assert!(raw.contains("custom_note: keep me"));
}

#[test]
fn adopt_refuses_duplicate_possible_duplicate_of_lines_without_mutating_disk() {
    let (d, b) = setup();
    let source_uid = TaskUid::generate();
    let other_uid = TaskUid::generate();
    let cases = [
        ("source-then-other.md", &source_uid, &other_uid),
        ("other-then-source.md", &other_uid, &source_uid),
        ("equal-values.md", &source_uid, &source_uid),
    ];

    for (name, first, second) in cases {
        let path = d.path().join(name);
        let raw = format!(
            "---\nuid: {}\nkey: P-1\ntitle: \"Copied\"\nstate: todo\npossible_duplicate_of: {}\npossible_duplicate_of: {}\n---\nbody\n",
            source_uid.as_str(),
            first.as_str(),
            second.as_str(),
        );
        std::fs::write(&path, &raw).unwrap();

        let err = b
            .adopt(
                name.into(),
                TaskUid::generate(),
                TaskKey::new("P", 9),
                "2026-02-01T00:00:00Z".parse().unwrap(),
                Some(source_uid.clone()),
            )
            .unwrap_err();
        assert!(
            matches!(err, BackendError::Malformed { .. }),
            "{name}: expected Malformed, got {err:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw, "{name}");
    }
}

#[test]
fn adopt_without_duplicate_hint_keeps_existing_possible_duplicate_of_line() {
    let (d, b) = setup();
    let existing = TaskUid::generate();
    let other = TaskUid::generate();
    let path = d.path().join("loose-with-hint.md");
    std::fs::write(
        &path,
        format!(
            "---\ntitle: \"Loose\"\nstate: todo\npossible_duplicate_of: {}\n---\nbody\n",
            existing.as_str()
        ),
    )
    .unwrap();

    let new_uid = TaskUid::generate();
    let adopted = b
        .adopt(
            "loose-with-hint.md".into(),
            new_uid.clone(),
            TaskKey::new("P", 10),
            "2026-02-01T00:00:00Z".parse().unwrap(),
            None,
        )
        .unwrap();

    assert_eq!(adopted.uid, new_uid);
    assert_eq!(adopted.possible_duplicate_of, Some(existing.clone()));

    let dup_loose = d.path().join("loose-with-two-hints.md");
    std::fs::write(
        &dup_loose,
        format!(
            "---\ntitle: \"Loose two\"\nstate: todo\npossible_duplicate_of: {}\npossible_duplicate_of: {}\n---\nbody\n",
            other.as_str(),
            existing.as_str(),
        ),
    )
    .unwrap();
    let loose_uid = TaskUid::generate();
    let adopted_dup = b
        .adopt(
            "loose-with-two-hints.md".into(),
            loose_uid.clone(),
            TaskKey::new("P", 11),
            "2026-02-01T00:00:00Z".parse().unwrap(),
            None,
        )
        .unwrap();
    assert_eq!(adopted_dup.uid, loose_uid);
    assert_eq!(adopted_dup.possible_duplicate_of, Some(existing));
}

#[test]
fn task_filters_apply_include_exclude_nested_and_direct_config_edits() {
    let d = setup_with_config(
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [tasks]\ninclude = [\"tasks/**/*.md\"]\nexclude = [\"tasks/archive/**\"]\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    );
    std::fs::create_dir_all(d.path().join("tasks/nested")).unwrap();
    std::fs::create_dir_all(d.path().join("tasks/archive")).unwrap();
    std::fs::create_dir_all(d.path().join("other")).unwrap();

    let u_top = TaskUid::generate();
    let u_nested = TaskUid::generate();
    let u_archived = TaskUid::generate();
    let u_other = TaskUid::generate();
    write_task_file(d.path(), "tasks/top.md", &u_top, "Top");
    write_task_file(d.path(), "tasks/nested/deep.md", &u_nested, "Deep");
    write_task_file(d.path(), "tasks/archive/old.md", &u_archived, "Archived");
    write_task_file(d.path(), "other/outside.md", &u_other, "Outside");

    let b = backend_at(d.path());
    let ChangeSet::Snapshot { tasks, .. } = b.scan(None).unwrap() else {
        panic!("expected snapshot");
    };
    let rels: Vec<&String> = tasks.keys().collect();
    assert_eq!(rels, vec!["tasks/nested/deep.md", "tasks/top.md"]);
    assert!(b.get(u_top.clone()).unwrap().is_some());
    assert!(b.get(u_nested.clone()).unwrap().is_some());
    assert!(b.get(u_archived.clone()).unwrap().is_none());
    assert!(b.get(u_other.clone()).unwrap().is_none());

    assert!(b.location_of(u_top.clone()).unwrap().is_some());
    let archived_bytes = std::fs::read(d.path().join("tasks/archive/old.md")).unwrap();
    std::fs::write(
        d.path().join("project.toml"),
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [tasks]\ninclude = [\"tasks/**/*.md\"]\nexclude = [\"tasks/top.md\", \"tasks/archive/**\"]\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();

    assert!(b.get(u_top.clone()).unwrap().is_none());
    assert_eq!(
        b.find_all(vec![u_top.clone(), u_nested.clone()])
            .unwrap()
            .len(),
        1
    );

    std::fs::write(
        d.path().join("project.toml"),
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [tasks]\nexclude = [\"tasks/[broken\"]\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    assert_malformed_project_config(b.scan(None).unwrap_err(), d.path());
    assert_eq!(
        std::fs::read(d.path().join("tasks/archive/old.md")).unwrap(),
        archived_bytes
    );
}

#[test]
fn filtered_paths_refuse_adopt_merge_text_and_incompatible_create_without_touching_files() {
    let d = setup_with_config(
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [tasks]\ninclude = [\"tasks/**/*.md\"]\nexclude = [\"tasks/archive/**\"]\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    );
    std::fs::create_dir_all(d.path().join("tasks/archive")).unwrap();
    let hidden_path = d.path().join("tasks/archive/draft.md");
    let hidden_raw = "---\nstate: todo\ntitle: Draft\n---\nbody\n";
    std::fs::write(&hidden_path, hidden_raw).unwrap();

    let u_open = TaskUid::generate();
    write_task_file(d.path(), "tasks/live.md", &u_open, "Live");
    let b = backend_at(d.path());

    let new_task = task("New top level");
    let create_err = b.put(new_task, None, PutOptions::default()).unwrap_err();
    assert!(
        matches!(create_err, BackendError::Refused(_)),
        "{create_err:?}"
    );
    assert!(!d.path().join("new-top-level.md").exists());

    let mut live = b.get(u_open.clone()).unwrap().unwrap();
    let rev = revision(&live);
    live.state = "done".into();
    b.put(live, Some(rev), PutOptions::default()).unwrap();
    assert_eq!(b.get(u_open.clone()).unwrap().unwrap().state, "done");

    let adopt_err = b
        .adopt(
            "tasks/archive/draft.md".into(),
            TaskUid::generate(),
            TaskKey::new("P", 9),
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
        .unwrap_err();
    assert!(
        matches!(adopt_err, BackendError::Refused(_)),
        "{adopt_err:?}"
    );
    assert_eq!(std::fs::read_to_string(&hidden_path).unwrap(), hidden_raw);

    let opened = b.read_text(u_open.clone()).unwrap().unwrap();
    let live_before = std::fs::read(d.path().join("tasks/live.md")).unwrap();
    std::fs::write(
        d.path().join("project.toml"),
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [tasks]\nexclude = [\"tasks/live.md\"]\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();
    let edited = opened.text.replace("Live", "Edited");
    let merge_err = b.merge_text(opened, edited).unwrap_err();
    assert!(matches!(merge_err, BackendError::NotFound), "{merge_err:?}");
    assert_eq!(
        std::fs::read(d.path().join("tasks/live.md")).unwrap(),
        live_before
    );
}

#[test]
fn create_uses_collision_fallback_when_excluded_slug_already_exists() {
    let d = setup_with_config(
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [tasks]\nexclude = [\"notes.md\"]\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    );
    let existing_note = "# ordinary note\n";
    std::fs::write(d.path().join("notes.md"), existing_note).unwrap();
    let b = backend_at(d.path());

    let t = task("Notes");
    b.put(t.clone(), None, PutOptions::default()).unwrap();

    assert_eq!(
        b.relative_location_of(t.uid.clone()).unwrap().as_deref(),
        Some("notes-P-1.md")
    );
    assert_eq!(
        std::fs::read_to_string(d.path().join("notes.md")).unwrap(),
        existing_note
    );
}

#[test]
fn ownership_checks_ignore_excluded_files_and_excluded_duplicate_uids() {
    let d = setup_with_config(
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [tasks]\nexclude = [\"archive/**\"]\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\
         [[fields]]\nname = \"owner\"\ntype = \"str\"\n",
    );
    std::fs::create_dir_all(d.path().join("archive")).unwrap();
    let u_visible = TaskUid::generate();
    let u_excluded = TaskUid::generate();
    write_task_file(d.path(), "visible.md", &u_visible, "Visible");
    write_task_file(d.path(), "archive/dup.md", &u_visible, "Excluded copy");
    write_task_file(d.path(), "archive/only.md", &u_excluded, "Excluded only");

    let b = backend_at(d.path());
    assert_eq!(b.unowned_task_uids().unwrap(), vec![u_visible.clone()]);
    b.check_ownership(u_visible).unwrap();
    assert!(matches!(
        b.check_ownership(u_excluded),
        Err(BackendError::UnsafeOwnership(_))
    ));
}

#[cfg(unix)]
#[test]
fn excluded_unreadable_entries_and_symlinks_respect_in_root_targets_and_keep_external_links() {
    use std::os::unix::fs::PermissionsExt;

    let d = setup_with_config(
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [tasks]\nexclude = [\"archive/**\", \"partial/secret.md\"]\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    );
    let ext = tempfile::tempdir().unwrap();
    let archive_locked = d.path().join("archive/locked");
    std::fs::create_dir_all(&archive_locked).unwrap();
    std::fs::write(archive_locked.join("secret.md"), "---\nstate: todo\n---\n").unwrap();
    std::os::unix::fs::symlink(
        d.path().join("does-not-exist.md"),
        d.path().join("archive/broken.md"),
    )
    .unwrap();

    let u_archived = TaskUid::generate();
    let u_archived_dir = TaskUid::generate();
    let u_partial_secret = TaskUid::generate();
    let u_partial_keep = TaskUid::generate();
    let u_visible = TaskUid::generate();
    let u_ext_file = TaskUid::generate();
    let u_ext_dir = TaskUid::generate();

    std::fs::create_dir_all(d.path().join("archive/shared")).unwrap();
    std::fs::create_dir_all(d.path().join("partial")).unwrap();
    std::fs::create_dir_all(d.path().join("visible")).unwrap();
    std::fs::create_dir_all(ext.path().join("ext-shared")).unwrap();

    write_task_file(d.path(), "archive/real.md", &u_archived, "Archived real");
    write_task_file(
        d.path(),
        "archive/shared/in-dir.md",
        &u_archived_dir,
        "Archived dir task",
    );
    write_task_file(
        d.path(),
        "partial/secret.md",
        &u_partial_secret,
        "Partial secret",
    );
    write_task_file(d.path(), "partial/keep.md", &u_partial_keep, "Partial keep");
    write_task_file(d.path(), "visible/real.md", &u_visible, "Visible real");
    write_task_file(ext.path(), "external.md", &u_ext_file, "External file");
    write_task_file(
        ext.path(),
        "ext-shared/nested.md",
        &u_ext_dir,
        "External dir task",
    );

    let archived_bytes = std::fs::read(d.path().join("archive/real.md")).unwrap();
    let partial_secret_bytes = std::fs::read(d.path().join("partial/secret.md")).unwrap();

    std::os::unix::fs::symlink(
        d.path().join("archive/real.md"),
        d.path().join("visible/alias.md"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        d.path().join("archive/shared"),
        d.path().join("visible/linked-dir"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        d.path().join("partial"),
        d.path().join("visible/partial-link"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        d.path().join("visible/real.md"),
        d.path().join("archive/backlink.md"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        ext.path().join("external.md"),
        d.path().join("visible/ext-alias.md"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        ext.path().join("ext-shared"),
        d.path().join("visible/ext-dir"),
    )
    .unwrap();

    std::fs::set_permissions(&archive_locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let b = backend_at(d.path());
    let scan_res = b.scan(None);
    let _ = std::fs::set_permissions(&archive_locked, std::fs::Permissions::from_mode(0o755));

    let ChangeSet::Snapshot {
        snapshot, tasks, ..
    } = scan_res.unwrap()
    else {
        panic!("expected snapshot");
    };
    assert!(snapshot.complete, "{snapshot:?}");
    assert!(snapshot.unreadable.is_empty(), "{snapshot:?}");
    assert_eq!(
        tasks.keys().cloned().collect::<Vec<_>>(),
        vec![
            "partial/keep.md",
            "visible/ext-alias.md",
            "visible/ext-dir/nested.md",
            "visible/real.md",
        ]
    );
    assert!(b.get(u_archived.clone()).unwrap().is_none());
    assert!(b.get(u_archived_dir).unwrap().is_none());
    assert!(b.get(u_partial_secret).unwrap().is_none());
    assert!(b.get(u_ext_file.clone()).unwrap().is_some());
    assert!(b.get(u_ext_dir).unwrap().is_some());

    let adopt_err = b
        .adopt(
            "visible/alias.md".into(),
            TaskUid::generate(),
            TaskKey::new("P", 99),
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
        .unwrap_err();
    assert!(
        matches!(adopt_err, BackendError::Refused(_)),
        "{adopt_err:?}"
    );
    assert_eq!(
        std::fs::read(d.path().join("archive/real.md")).unwrap(),
        archived_bytes
    );
    assert_eq!(
        std::fs::read(d.path().join("partial/secret.md")).unwrap(),
        partial_secret_bytes
    );

    let mut ext_task = b.get(u_ext_file.clone()).unwrap().unwrap();
    let ext_rev = revision(&ext_task);
    ext_task.state = "done".into();
    b.put(ext_task, Some(ext_rev), PutOptions::default())
        .unwrap();
    assert_eq!(b.get(u_ext_file).unwrap().unwrap().state, "done");
}

#[cfg(unix)]
#[test]
fn warm_path_cache_and_direct_ops_block_symlink_once_in_root_target_is_excluded() {
    let d = setup_with_config(
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    );
    let u = TaskUid::generate();
    write_task_file(d.path(), "theirs.md", &u, "Theirs");
    std::os::unix::fs::symlink(d.path().join("theirs.md"), d.path().join("alias.md")).unwrap();

    let b = backend_at(d.path());
    b.hint_path(u.clone(), "alias.md".into());
    let opened = b.read_text(u.clone()).unwrap().unwrap();
    assert!(opened.path.ends_with("alias.md"), "{}", opened.path);
    let before = std::fs::read(d.path().join("theirs.md")).unwrap();

    std::fs::write(
        d.path().join("project.toml"),
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [tasks]\nexclude = [\"theirs.md\"]\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    )
    .unwrap();

    assert!(b.get(u.clone()).unwrap().is_none());
    let edited = opened.text.replace("Theirs", "Mutated");
    assert!(matches!(
        b.merge_text(opened, edited).unwrap_err(),
        BackendError::NotFound
    ));
    assert_eq!(std::fs::read(d.path().join("theirs.md")).unwrap(), before);
}

#[test]
fn adopt_reserving_key_refuses_excluded_file_without_writing_high_water() {
    let d = setup_with_config(
        "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [tasks]\nexclude = [\"archive/**\"]\n\
         [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
    );
    std::fs::create_dir_all(d.path().join("archive")).unwrap();
    let hidden_path = d.path().join("archive/note.md");
    let hidden_raw = "---\ntitle: \"Excluded\"\nstate: todo\n---\nbody\n";
    std::fs::write(&hidden_path, hidden_raw).unwrap();
    let b = backend_at(d.path());

    let err = b
        .adopt_reserving_key(
            "archive/note.md".into(),
            TaskUid::generate(),
            "P".into(),
            0,
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
    assert_eq!(std::fs::read_to_string(&hidden_path).unwrap(), hidden_raw);
    assert!(
        !d.path()
            .join(cadet_backend_markdown::HIGH_WATER_FILE)
            .exists()
    );
}

#[test]
fn high_water_round_trips_monotonically_and_never_creates_for_zero() {
    let (d, b) = setup();
    let hw_path = d.path().join(cadet_backend_markdown::HIGH_WATER_FILE);

    assert_eq!(b.persisted_high_water().unwrap(), None);
    b.persist_high_water(0).unwrap();
    assert!(!hw_path.exists());

    b.persist_high_water(5).unwrap();
    assert_eq!(b.persisted_high_water().unwrap(), Some(5));
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 5\n"
    );

    #[cfg(unix)]
    let ino_before = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&hw_path).unwrap());

    b.persist_high_water(3).unwrap();
    b.persist_high_water(5).unwrap();
    assert_eq!(b.persisted_high_water().unwrap(), Some(5));
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&hw_path).unwrap()),
        ino_before
    );

    assert_eq!(b.reserve_next_key_number(0).unwrap(), Some(6));
    assert_eq!(b.persisted_high_water().unwrap(), Some(6));
    assert_eq!(b.reserve_next_key_number(20).unwrap(), Some(21));
    assert_eq!(b.persisted_high_water().unwrap(), Some(21));
    assert!(matches!(
        b.reserve_next_key_number(u32::MAX),
        Err(BackendError::KeySpaceExhausted)
    ));
    assert_eq!(b.persisted_high_water().unwrap(), Some(21));

    let stray: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp") || name.ends_with(".lock"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
}

#[test]
fn high_water_rejects_malformed_symlink_and_directory() {
    let (d, b) = setup();
    let hw_path = d.path().join(cadet_backend_markdown::HIGH_WATER_FILE);

    std::fs::write(
        &hw_path,
        "<<<<<<< HEAD\nhigh_water = 4\n=======\nhigh_water = 5\n>>>>>>> other\n",
    )
    .unwrap();
    let err = b.persisted_high_water().unwrap_err();
    assert!(
        matches!(err, BackendError::MalformedHighWater { .. }),
        "{err:?}"
    );
    assert!(
        err.to_string().contains("malformed high-water file")
            && err.to_string().contains("high-water.toml"),
        "{err}"
    );
    assert!(matches!(
        b.persist_high_water(0),
        Err(BackendError::MalformedHighWater { .. })
    ));
    assert!(b.reserve_next_key_number(10).is_err());

    std::fs::remove_file(&hw_path).unwrap();
    std::fs::create_dir(&hw_path).unwrap();
    let dir_err = b.persisted_high_water().unwrap_err();
    assert!(matches!(dir_err, BackendError::Io(_)), "{dir_err:?}");
    assert!(dir_err.to_string().contains("high-water.toml"), "{dir_err}");

    #[cfg(unix)]
    {
        std::fs::remove_dir(&hw_path).unwrap();
        let outside = d.path().join("outside.toml");
        std::fs::write(&outside, "high_water = 9\n").unwrap();
        std::os::unix::fs::symlink(&outside, &hw_path).unwrap();
        let link_err = b.persist_high_water(12).unwrap_err();
        assert!(matches!(link_err, BackendError::Io(_)), "{link_err:?}");
        assert!(
            link_err.to_string().contains("high-water.toml"),
            "{link_err}"
        );
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "high_water = 9\n"
        );
    }
}

#[test]
fn concurrent_reserve_next_key_number_is_strictly_distinct_and_monotonic() {
    let d = setup_with_config(CFG);
    let root = d.path().to_path_buf();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let root = root.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let b = MarkdownBackend::new(root);
            barrier.wait();
            let mut allocated = Vec::new();
            for _ in 0..10 {
                allocated.push(b.reserve_next_key_number(0).unwrap().unwrap());
            }
            allocated
        }));
    }
    let mut all: Vec<u32> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    all.sort_unstable();
    let expected: Vec<u32> = (1..=80).collect();
    assert_eq!(all, expected);
    assert_eq!(
        MarkdownBackend::new(root).persisted_high_water().unwrap(),
        Some(80)
    );
}

#[cfg(unix)]
#[test]
fn competing_directory_lock_fails_with_project_busy_within_timeout() {
    let d = setup_with_config(CFG);
    let note = d.path().join("unadopted.md");
    let raw = "---\ntitle: Unadopted\nstate: todo\n---\nbody\n";
    std::fs::write(&note, raw).unwrap();

    let held = std::fs::File::open(d.path()).unwrap();
    held.lock().unwrap();

    let timeout = std::time::Duration::from_millis(80);
    let b = MarkdownBackend::new(d.path().to_path_buf()).with_high_water_lock_timeout(timeout);

    let start = std::time::Instant::now();
    let reserve_err = b.reserve_next_key_number(0).unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        matches!(reserve_err, BackendError::ProjectBusy),
        "{reserve_err:?}"
    );
    assert_eq!(reserve_err.to_string(), "the project is busy — try again");
    assert!(
        elapsed >= std::time::Duration::from_millis(60)
            && elapsed < std::time::Duration::from_secs(2),
        "unexpected lock wait duration: {elapsed:?}"
    );

    let persist_err = b.persist_high_water(3).unwrap_err();
    assert!(
        matches!(persist_err, BackendError::ProjectBusy),
        "{persist_err:?}"
    );

    let adopt_err = b
        .adopt_reserving_key(
            "unadopted.md".into(),
            TaskUid::generate(),
            "P".into(),
            0,
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
        .unwrap_err();
    assert!(
        matches!(adopt_err, BackendError::ProjectBusy),
        "{adopt_err:?}"
    );

    assert!(
        !d.path()
            .join(cadet_backend_markdown::HIGH_WATER_FILE)
            .exists()
    );
    assert_eq!(std::fs::read_to_string(&note).unwrap(), raw);

    drop(held);
    assert_eq!(b.reserve_next_key_number(0).unwrap(), Some(1));
    assert_eq!(b.persisted_high_water().unwrap(), Some(1));
}

#[cfg(unix)]
#[test]
fn adopt_reserving_key_preserves_intervening_edit_while_waiting_on_dir_lock() {
    let d = setup_with_config(CFG);
    let note = d.path().join("note.md");
    std::fs::write(&note, "---\ntitle: Original\nstate: todo\n---\nold body\n").unwrap();

    let held = std::fs::File::open(d.path()).unwrap();
    held.lock().unwrap();

    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let root = d.path().to_path_buf();
    let uid = TaskUid::generate();
    let worker_uid = uid.clone();
    let handle = std::thread::spawn(move || {
        let b = MarkdownBackend::new(root).with_high_water_lock_wait_hook(move || {
            let _ = waiting_tx.send(());
        });
        b.adopt_reserving_key(
            "note.md".into(),
            worker_uid,
            "P".into(),
            0,
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
    });

    waiting_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    std::fs::write(
        &note,
        "---\ntitle: Edited while waiting\nstate: done\n---\nnew body\n",
    )
    .unwrap();
    drop(held);

    let adopted = handle.join().unwrap().unwrap().unwrap();
    assert_eq!(adopted.uid, uid);
    assert_eq!(adopted.key, TaskKey::new("P", 1));
    assert_eq!(adopted.title, "Edited while waiting");
    assert_eq!(adopted.state, "done");
    assert_eq!(adopted.body.trim(), "new body");

    let on_disk = std::fs::read_to_string(&note).unwrap();
    assert!(on_disk.contains("Edited while waiting"), "{on_disk}");
    assert!(on_disk.contains("state: done"), "{on_disk}");
    assert!(on_disk.contains("new body"), "{on_disk}");
    assert!(on_disk.contains(uid.as_str()), "{on_disk}");
    assert!(on_disk.contains("key: P-1"), "{on_disk}");
    assert_eq!(
        std::fs::read_to_string(d.path().join(cadet_backend_markdown::HIGH_WATER_FILE)).unwrap(),
        "high_water = 1\n"
    );
}

#[cfg(unix)]
#[test]
fn adopt_reserving_key_preserves_intervening_adoption_while_waiting_on_dir_lock() {
    let d = setup_with_config(CFG);
    let note = d.path().join("note.md");
    std::fs::write(&note, "---\ntitle: Shared\nstate: todo\n---\ninitial\n").unwrap();

    let held = std::fs::File::open(d.path()).unwrap();
    held.lock().unwrap();

    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let root = d.path().to_path_buf();
    let uid_b = TaskUid::generate();
    let handle = std::thread::spawn(move || {
        let b = MarkdownBackend::new(root).with_high_water_lock_wait_hook(move || {
            let _ = waiting_tx.send(());
        });
        b.adopt_reserving_key(
            "note.md".into(),
            uid_b,
            "P".into(),
            0,
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
    });

    waiting_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let uid_a = TaskUid::generate();
    let adopted_by_home_a = format!(
        "---\nuid: {}\nkey: P-1\ntitle: Shared edited by home A\nstate: done\ncreated: 2026-08-01T00:00:00Z\nupdated: 2026-08-01T00:00:00Z\n---\nbody from home A\n",
        uid_a.as_str()
    );
    std::fs::write(&note, &adopted_by_home_a).unwrap();
    std::fs::write(
        d.path().join(cadet_backend_markdown::HIGH_WATER_FILE),
        "high_water = 1\n",
    )
    .unwrap();
    drop(held);

    let observed = handle.join().unwrap().unwrap().unwrap();
    assert_eq!(observed.uid, uid_a);
    assert_eq!(observed.key, TaskKey::new("P", 1));
    assert_eq!(observed.title, "Shared edited by home A");
    assert_eq!(observed.state, "done");
    assert_eq!(observed.body.trim(), "body from home A");
    assert_eq!(std::fs::read_to_string(&note).unwrap(), adopted_by_home_a);
    assert_eq!(
        std::fs::read_to_string(d.path().join(cadet_backend_markdown::HIGH_WATER_FILE)).unwrap(),
        "high_water = 1\n"
    );
}

#[cfg(unix)]
#[test]
fn adopt_reserving_key_for_copy_preserves_intervening_adoption_while_waiting_on_dir_lock() {
    let d = setup_with_config(CFG);
    let source_uid = TaskUid::generate();
    let copy = d.path().join("copy.md");
    std::fs::write(
        &copy,
        format!(
            "---\nuid: {}\nkey: P-1\ntitle: Copied\nstate: todo\ncreated: 2026-08-01T00:00:00Z\nupdated: 2026-08-01T00:00:00Z\n---\nbody\n",
            source_uid.as_str()
        ),
    )
    .unwrap();

    let held = std::fs::File::open(d.path()).unwrap();
    held.lock().unwrap();

    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let root = d.path().to_path_buf();
    let worker_source = source_uid.clone();
    let handle = std::thread::spawn(move || {
        let b = MarkdownBackend::new(root).with_high_water_lock_wait_hook(move || {
            let _ = waiting_tx.send(());
        });
        b.adopt_reserving_key(
            "copy.md".into(),
            TaskUid::generate(),
            "P".into(),
            1,
            jiff::Timestamp::UNIX_EPOCH,
            Some(worker_source),
        )
    });

    waiting_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let winning_uid = TaskUid::generate();
    let adopted_by_home_a = format!(
        "---\nuid: {}\nkey: P-2\npossible_duplicate_of: {}\ntitle: Copied edited\nstate: todo\ncreated: 2026-08-01T00:00:00Z\nupdated: 2026-08-01T00:00:00Z\n---\nupdated body\n",
        winning_uid.as_str(),
        source_uid.as_str()
    );
    std::fs::write(&copy, &adopted_by_home_a).unwrap();
    std::fs::write(
        d.path().join(cadet_backend_markdown::HIGH_WATER_FILE),
        "high_water = 2\n",
    )
    .unwrap();
    drop(held);

    let observed = handle.join().unwrap().unwrap().unwrap();
    assert_eq!(observed.uid, winning_uid);
    assert_eq!(observed.key, TaskKey::new("P", 2));
    assert_eq!(observed.possible_duplicate_of, Some(source_uid));
    assert_eq!(observed.title, "Copied edited");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), adopted_by_home_a);
    assert_eq!(
        std::fs::read_to_string(d.path().join(cadet_backend_markdown::HIGH_WATER_FILE)).unwrap(),
        "high_water = 2\n"
    );
}

#[cfg(unix)]
#[test]
fn adopt_reserving_key_holds_if_note_loses_state_while_waiting_on_dir_lock() {
    let d = setup_with_config(CFG);
    let note = d.path().join("note.md");
    std::fs::write(&note, "---\ntitle: Was a task\nstate: todo\n---\nbody\n").unwrap();

    let held = std::fs::File::open(d.path()).unwrap();
    held.lock().unwrap();

    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let root = d.path().to_path_buf();
    let handle = std::thread::spawn(move || {
        let b = MarkdownBackend::new(root).with_high_water_lock_wait_hook(move || {
            let _ = waiting_tx.send(());
        });
        b.adopt_reserving_key(
            "note.md".into(),
            TaskUid::generate(),
            "P".into(),
            0,
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
    });

    waiting_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let plain_note = "---\ntitle: Plain note now\n---\nbody\n";
    std::fs::write(&note, plain_note).unwrap();
    drop(held);

    let err = handle.join().unwrap().unwrap_err();
    assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
    assert_eq!(std::fs::read_to_string(&note).unwrap(), plain_note);
    assert!(
        !d.path()
            .join(cadet_backend_markdown::HIGH_WATER_FILE)
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn adopt_reserving_key_refuses_when_prefix_changes_while_waiting_on_dir_lock() {
    let d = setup_with_config(CFG);
    let note = d.path().join("note.md");
    let raw = "---\ntitle: Waiting for prefix\nstate: todo\n---\nbody\n";
    std::fs::write(&note, raw).unwrap();
    let hw_path = d.path().join(cadet_backend_markdown::HIGH_WATER_FILE);
    std::fs::write(&hw_path, "high_water = 3\n").unwrap();

    let held = std::fs::File::open(d.path()).unwrap();
    held.lock().unwrap();

    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let root = d.path().to_path_buf();
    let handle = std::thread::spawn(move || {
        let b = MarkdownBackend::new(root).with_high_water_lock_wait_hook(move || {
            let _ = waiting_tx.send(());
        });
        b.adopt_reserving_key(
            "note.md".into(),
            TaskUid::generate(),
            "P".into(),
            3,
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
    });

    waiting_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    std::fs::write(
        d.path().join("project.toml"),
        CFG.replace("prefix = \"P\"", "prefix = \"Q\""),
    )
    .unwrap();
    drop(held);

    let err = handle.join().unwrap().unwrap_err();
    assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
    assert!(
        err.to_string()
            .contains("project prefix changed from `P` to `Q`"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&note).unwrap(), raw);
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 3\n"
    );

    let fresh = MarkdownBackend::new(d.path().to_path_buf())
        .adopt_reserving_key(
            "note.md".into(),
            TaskUid::generate(),
            "Q".into(),
            3,
            jiff::Timestamp::UNIX_EPOCH,
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(fresh.key, TaskKey::new("Q", 4));
    assert!(std::fs::read_to_string(&note).unwrap().contains("key: Q-4"));
    assert_eq!(
        std::fs::read_to_string(&hw_path).unwrap(),
        "high_water = 4\n"
    );
}

#[cfg(unix)]
#[test]
fn get_at_enforces_filters_and_symlink_protection() {
    let base_cfg = "[project]\nid = \"p\"\nname = \"P\"\nprefix = \"P\"\n\
         [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n";
    let d = setup_with_config(base_cfg);
    let ext = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("visible")).unwrap();
    std::fs::create_dir_all(d.path().join("hidden")).unwrap();

    let u_keep = TaskUid::generate();
    let u_theirs = TaskUid::generate();
    let u_ext = TaskUid::generate();
    write_task_file(d.path(), "visible/keep.md", &u_keep, "Keep");
    write_task_file(d.path(), "hidden/theirs.md", &u_theirs, "Theirs");
    write_task_file(ext.path(), "outside.md", &u_ext, "Outside");
    std::os::unix::fs::symlink(
        d.path().join("hidden/theirs.md"),
        d.path().join("visible/alias.md"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        ext.path().join("outside.md"),
        d.path().join("visible/ext-alias.md"),
    )
    .unwrap();

    let b = backend_at(d.path());
    assert_eq!(
        b.get_at("visible/alias.md".into(), u_theirs.clone())
            .unwrap()
            .unwrap()
            .title,
        "Theirs"
    );

    std::fs::write(
        d.path().join("project.toml"),
        format!("{base_cfg}\n[tasks]\nexclude = [\"hidden/**\"]\n"),
    )
    .unwrap();

    assert_eq!(
        b.get_at("visible/keep.md".into(), u_keep.clone())
            .unwrap()
            .unwrap()
            .title,
        "Keep"
    );
    assert!(
        b.get_at("hidden/theirs.md".into(), u_theirs.clone())
            .unwrap()
            .is_none()
    );
    assert!(
        b.get_at("visible/alias.md".into(), u_theirs.clone())
            .unwrap()
            .is_none()
    );
    assert_eq!(
        b.get_at("visible/ext-alias.md".into(), u_ext.clone())
            .unwrap()
            .unwrap()
            .title,
        "Outside"
    );
    assert!(b.get_at("../outside.md".into(), u_ext).unwrap().is_none());

    std::fs::write(d.path().join("project.toml"), base_cfg).unwrap();
    assert_eq!(
        b.get_at("visible/alias.md".into(), u_theirs)
            .unwrap()
            .unwrap()
            .title,
        "Theirs"
    );
}
