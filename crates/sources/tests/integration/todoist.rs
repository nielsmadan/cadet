use cadet_core::{
    BackendError, Capability, Priority, PutOptions, SourceCapabilities, Task, revision,
};
use cadet_registry::{Registry, SourceConfig};
use cadet_sources::fixture_adapter::mock_server::MockResponse;
use cadet_sources::todoist::check;
use cadet_sources::todoist::fake::{FakeTodoist, item, project, with};
use cadet_sources::todoist::writes::{WriteField, WriteState, pending_writes};
use cadet_sources::{
    AdapterRegistry, SourceError, check_source_with_adapters, open_project_with_adapters,
    open_remote_with_adapters, refresh_source_with_adapters, remove_source,
    require_project_capability_with_adapters,
};
use cadet_store_sqlite::{DiscoveryRecord, SavedListingCompleteness, SqliteIndex};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOKEN: &str = "synthetic-todoist-token";
const CHECK_TOKEN: &str = "CADET_TEST_INJECTED_TOKEN";
const NOW_MS: i64 = 1_774_692_000_000;

struct Home {
    dir: tempfile::TempDir,
    fake: FakeTodoist,
}

fn save(home: &Path, fake: &FakeTodoist, name: &str, account: &str) {
    save_with_token(home, fake, name, account, TOKEN);
}

fn save_with_token(home: &Path, fake: &FakeTodoist, name: &str, account: &str, token: &str) {
    let mut reg = Registry::load_from(home.to_path_buf()).unwrap();
    let config = SourceConfig {
        kind: "todoist".into(),
        url: Some(fake.url().into()),
        account: Some(account.into()),
        projects: None,
        exclude: Vec::new(),
        token_env: None,
        renames: Default::default(),
    };
    reg.update(|reg| reg.put_source(name, &config, true))
        .unwrap();
    cadet_sources::credentials::save_source_token_for_binding(
        home,
        name,
        "todoist",
        fake.url(),
        Some(account),
        token,
    )
    .unwrap();
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeTodoist::start(TOKEN, "u-alpha");
        fake.first_snapshot();
        save(dir.path(), &fake, "todo", "u-alpha");
        Self { dir, fake }
    }

    fn started() -> Self {
        let home = Self::new();
        home.refresh().unwrap();
        home.fake.take_asked();
        home
    }

    fn reg(&self) -> Registry {
        Registry::load_from(self.dir.path().to_path_buf()).unwrap()
    }

    fn index(&self) -> SqliteIndex {
        SqliteIndex::open(&self.reg().index_path()).unwrap()
    }

    fn refresh(&self) -> Result<(), SourceError> {
        self.refresh_with(&self.fake.adapters())
    }

    fn refresh_with(&self, adapters: &AdapterRegistry) -> Result<(), SourceError> {
        refresh_source_with_adapters(&self.reg(), "todo", NOW_MS, adapters, &|_| {})
    }

    fn tasks(&self, project: &str) -> Vec<Task> {
        self.index()
            .list_cached_tasks(&format!("todo/{project}"))
            .unwrap()
    }

    fn titles(&self, project: &str) -> Vec<String> {
        let mut titles: Vec<_> = self.tasks(project).into_iter().map(|t| t.title).collect();
        titles.sort();
        titles
    }

    fn state(&self, project: &str, title: &str) -> Option<String> {
        self.tasks(project)
            .into_iter()
            .find(|task| task.title == title)
            .map(|task| task.state)
    }

    fn checkpoint(&self) -> String {
        let stream = self.index().source_stream("todo").unwrap().unwrap();
        String::from_utf8(stream.checkpoint.unwrap()).unwrap()
    }

    fn status(&self, project: &str) -> String {
        let listing = self
            .index()
            .listing_for_binding("todo", "todoist", self.fake.url(), Some("u-alpha"))
            .unwrap()
            .unwrap();
        let project = listing.projects.iter().find(|p| p.id == project).unwrap();
        project.status.as_str().to_string()
    }
}

#[test]
fn one_refresh_reads_every_project_and_later_scans_reuse_it() {
    let home = Home::new();
    let adapters = home.fake.adapters_with(10_000, None);
    home.refresh_with(&adapters).unwrap();
    let reg = home.reg();
    for id in ["p-A", "p-B"] {
        let project = reg.source_project("todo", id).unwrap();
        let lock = cadet_registry::lock_project(&reg.root, &project.id, |_| {}).unwrap();
        let opened = open_project_with_adapters(&reg, &project, &lock, None, &adapters).unwrap();
        opened.app.reconcile(NOW_MS).unwrap();
    }

    assert_eq!(
        home.fake.take_asked(),
        ["GET /api/v1/user", "sync *", "sync c1"]
    );
    assert_eq!(home.titles("p-B"), ["Water plants"]);
    assert_eq!(home.tasks("p-A").len(), 5);
}

#[test]
fn a_rate_limit_is_waited_out_without_a_request_and_then_retried_from_the_same_checkpoint() {
    let home = Home::started();
    let adapters = home.fake.adapters();
    home.refresh_with(&adapters).unwrap();
    home.fake.rename_and_move();
    let limited = r#"{"error":"Too many requests","error_extra":{"retry_after":30}}"#;
    home.fake.fail_next(MockResponse::status(429, limited));

    let limited = home.refresh_with(&adapters).unwrap_err();
    assert!(
        matches!(limited, SourceError::RateLimited { .. }),
        "{limited:?}"
    );
    home.fake.take_asked();
    home.fake.advance_clock(29_000);
    let waiting = home.refresh().unwrap_err();
    assert!(
        waiting.to_string().contains("another 1 seconds"),
        "{waiting}"
    );
    assert_eq!(home.fake.take_asked(), Vec::<String>::new());
    assert_eq!(home.checkpoint(), "c1");

    home.fake.advance_clock(1_000);
    home.refresh().unwrap();

    assert_eq!(home.fake.take_asked(), ["GET /api/v1/user", "sync c1"]);
    assert_eq!(home.checkpoint(), "c2");
}

#[test]
fn a_stale_checkpoint_starts_over_and_judges_missing_tasks_by_evidence() {
    let home = Home::started();
    let uid = home.tasks("p-B")[0].uid.clone();
    home.fake.expire_checkpoints();
    home.fake.set_full(
        "c9",
        json!({
            "projects": [project("p-A", "House"), project("p-B", "Garden")],
            "items": [item("t-03", "p-B", "Water plants"), item("t-06", "p-A", "Read book")],
        }),
    );
    home.fake.set_completed(vec![
        with(
            item("t-04", "p-A", "Pay rent"),
            json!({"completed_at": "2026-03-28T09:59:00Z"}),
        ),
        with(
            item("t-90", "p-A", "Never seen"),
            json!({"completed_at": "2026-03-28T09:59:00Z"}),
        ),
    ]);
    home.fake.advance_clock(60_000);

    home.refresh().unwrap();

    assert_eq!(
        home.fake.take_asked(),
        [
            "GET /api/v1/user",
            "sync c1",
            "sync *",
            "sync c9",
            "GET /api/v1/tasks/completed/by_completion_date",
        ]
    );
    assert_eq!(home.checkpoint(), "c9");
    assert_eq!(home.tasks("p-B")[0].uid, uid);
    assert_eq!(home.state("p-A", "Read book").as_deref(), Some("open"));
    assert_eq!(home.state("p-A", "Pay rent").as_deref(), Some("done"));
    assert_eq!(home.state("p-A", "Old errand").as_deref(), Some("unlisted"));
    assert_eq!(home.state("p-A", "Never seen"), None);
}

#[test]
fn changes_made_since_a_delayed_full_answer_arrive_with_the_same_refresh() {
    let home = Home::new();
    home.fake.set_changes(
        "c1",
        "c2",
        json!({"items": [item("t-07", "p-B", "Added meanwhile")]}),
    );

    home.refresh().unwrap();

    assert_eq!(home.titles("p-B"), ["Added meanwhile", "Water plants"]);
    assert_eq!(home.checkpoint(), "c2");
}

#[test]
fn a_refresh_that_fails_after_the_stale_checkpoint_keeps_the_last_good_state() {
    let home = Home::started();
    let before = home.tasks("p-A");
    let adapters = home.fake.adapters();
    home.refresh_with(&adapters).unwrap();
    home.fake.expire_checkpoints();
    let stale = r#"{"error":"Invalid sync token"}"#;
    home.fake.fail_next(MockResponse::status(400, stale));
    home.fake.fail_next(MockResponse::status(503, "down"));

    let error = home.refresh_with(&adapters).unwrap_err();

    assert!(matches!(error, SourceError::Unreachable(_)), "{error:?}");
    assert_eq!(home.checkpoint(), "c1");
    assert_eq!(home.tasks("p-A"), before);
}

#[test]
fn a_bad_request_for_another_reason_never_asks_for_everything_again() {
    let home = Home::started();
    let adapters = home.fake.adapters();
    home.refresh_with(&adapters).unwrap();
    home.fake.take_asked();
    let other = r#"{"error":"Invalid argument value","error_tag":"INVALID_ARGUMENT_VALUE"}"#;
    home.fake.fail_next(MockResponse::status(400, other));

    let error = home.refresh_with(&adapters).unwrap_err();

    assert!(
        error.to_string().contains("Invalid argument value"),
        "{error}"
    );
    assert_eq!(home.fake.take_asked(), ["sync c1"]);
    assert_eq!(home.checkpoint(), "c1");
    assert_eq!(home.tasks("p-A").len(), 5);
}

#[test]
fn a_full_answer_for_another_account_replaces_nothing() {
    let home = Home::started();
    let adapters = home.fake.adapters();
    home.refresh_with(&adapters).unwrap();
    home.fake.expire_checkpoints();
    home.fake.answer_as("u-beta");
    home.fake.first_snapshot();
    home.fake.expire_checkpoints();

    let error = home.refresh_with(&adapters).unwrap_err();

    assert!(
        matches!(error, SourceError::AccountMismatch(_)),
        "{error:?}"
    );
    assert_eq!(home.checkpoint(), "c1");
    assert_eq!(home.tasks("p-A").len(), 5);
}

#[test]
fn a_process_that_was_overtaken_takes_the_newer_state_instead_of_writing_its_own() {
    let home = Home::started();
    home.fake.rename_and_move();
    let overtaken = AtomicBool::new(false);
    let other = Arc::new(Mutex::new(None::<Registry>));
    *other.lock().unwrap() = Some(home.reg());
    let plain = home.fake.adapters();
    let adapters = home.fake.adapters_with(
        0,
        Some(Arc::new(move || {
            if !overtaken.swap(true, Ordering::SeqCst) {
                let reg = other.lock().unwrap().take().unwrap();
                refresh_source_with_adapters(&reg, "todo", NOW_MS, &plain, &|_| {}).unwrap();
            }
        })),
    );

    home.refresh_with(&adapters).unwrap();

    let asked = home.fake.take_asked();
    let syncs: Vec<_> = asked.iter().filter(|a| a.starts_with("sync")).collect();
    assert_eq!(syncs, ["sync c1", "sync c1", "sync c2"]);
    assert_eq!(home.checkpoint(), "c2");
    assert_eq!(
        home.titles("p-B"),
        ["Plan the week", "Water plants", "Write the list"]
    );
}

#[test]
fn a_deleted_project_is_told_apart_from_an_archived_one_and_both_keep_their_tasks() {
    let home = Home::started();
    home.fake.set_changes(
        "c1",
        "c2",
        json!({"projects": [
            {"id": "p-B", "is_deleted": true},
            {"id": "p-A", "name": "Home", "is_archived": true},
        ]}),
    );

    home.refresh().unwrap();

    assert_eq!(home.status("p-B"), "deleted");
    assert_eq!(home.status("p-A"), "unlisted");
    assert_eq!(home.titles("p-B"), ["Water plants"]);
    assert_eq!(home.tasks("p-A").len(), 5);
}

fn once(act: impl Fn() + Send + Sync + 'static) -> Option<Arc<dyn Fn() + Send + Sync>> {
    let done = AtomicBool::new(false);
    Some(Arc::new(move || {
        if !done.swap(true, Ordering::SeqCst) {
            act();
        }
    }))
}

#[test]
fn an_older_request_does_not_bring_the_previous_account_back() {
    let home = Home::started();
    let root = home.dir.path().to_path_buf();
    let url = home.fake.url().to_string();
    let index_path = home.reg().index_path();
    let adapters = home.fake.adapters_with(
        0,
        once(move || {
            let mut reg = Registry::load_from(root.clone()).unwrap();
            let mut config = reg.source("todo").unwrap().clone();
            config.account = Some("u-beta".into());
            reg.update(|reg| reg.put_source("todo", &config, true))
                .unwrap();
            SqliteIndex::open(&index_path)
                .unwrap()
                .record_discovery(DiscoveryRecord {
                    source: "todo",
                    provider: "todoist",
                    url: &url,
                    account_id: Some("u-beta"),
                    server_version: None,
                    capabilities: SourceCapabilities::read_only(),
                    completeness: SavedListingCompleteness::Complete,
                    checkpoint: None,
                    projects: &[],
                    now_ms: NOW_MS,
                })
                .unwrap();
        }),
    );

    let error = home.refresh_with(&adapters).unwrap_err();

    assert!(
        error.to_string().contains("changed or removed meanwhile"),
        "{error}"
    );
    let index = home.index();
    assert_eq!(index.source_stream("todo").unwrap(), None);
    let beta = index.listing_for_binding("todo", "todoist", home.fake.url(), Some("u-beta"));
    assert!(beta.unwrap().is_some());
}

#[test]
fn an_older_request_does_not_write_a_removed_source_back() {
    let home = Home::started();
    let root = home.dir.path().to_path_buf();
    let adapters = home.fake.adapters_with(
        0,
        once(move || {
            let mut reg = Registry::load_from(root.clone()).unwrap();
            remove_source(&mut reg, "todo", |_, _| {}).unwrap();
        }),
    );

    let error = home.refresh_with(&adapters).unwrap_err();

    assert!(
        error.to_string().contains("changed or removed meanwhile"),
        "{error}"
    );
    assert_eq!(home.index().source_stream("todo").unwrap(), None);
    assert_eq!(home.tasks("p-A"), Vec::new());
}

#[test]
fn an_older_request_does_not_undo_a_removal_that_is_half_done() {
    let home = Home::started();
    let index_path = home.reg().index_path();
    let adapters = home.fake.adapters_with(
        0,
        once(move || {
            let index = SqliteIndex::open(&index_path).unwrap();
            index.forget_listing("todo").unwrap();
        }),
    );

    let error = home.refresh_with(&adapters).unwrap_err();

    assert!(
        error.to_string().contains("changed or removed meanwhile"),
        "{error}"
    );
    assert_eq!(home.index().source_stream("todo").unwrap(), None);
}

#[test]
fn a_project_stored_while_its_source_is_being_removed_goes_too() {
    let home = Home::started();
    let root = home.dir.path().to_path_buf();
    let lock = cadet_registry::lock_project(&root, "todo/p-A", |_| {}).unwrap();
    let lock = Mutex::new(Some(lock));
    home.fake.set_changes(
        "c1",
        "c2",
        json!({"projects": [project("p-C", "New")], "items": [item("t-20", "p-C", "Late")]}),
    );

    remove_source(&mut home.reg(), "todo", |_, _| {
        home.refresh().unwrap();
        assert_eq!(home.titles("p-C"), ["Late"]);
        lock.lock().unwrap().take();
    })
    .unwrap();

    assert_eq!(home.titles("p-C"), Vec::<String>::new());
    assert_eq!(home.index().source_stream("todo").unwrap(), None);
}

#[test]
fn a_removal_stopped_by_an_unreadable_queue_keeps_the_tasks_and_their_keys() {
    let home = Home::started();
    // With tasks 1 and 2 gone, numbering the rest anew would give them other keys.
    home.fake.rename_and_move();
    home.refresh().unwrap();
    let before = home.tasks("p-A");
    assert_eq!(before.iter().map(|t| t.key.number).min(), Some(3));
    let queue = home.dir.path().join("outbox");
    std::fs::create_dir(&queue).unwrap();
    std::fs::write(queue.join("changes.sqlite3"), "not a database").unwrap();

    remove_source(&mut home.reg(), "todo", |_, _| {}).unwrap_err();

    assert!(home.reg().has_source("todo"));
    assert_eq!(home.tasks("p-A"), before);
    std::fs::remove_dir_all(&queue).unwrap();
    home.refresh().unwrap();
    assert_eq!(home.tasks("p-A"), before);
}

#[test]
fn a_first_refresh_does_not_write_a_removed_source_back() {
    let home = Home::new();
    let root = home.dir.path().to_path_buf();
    let adapters = home.fake.adapters_with(
        0,
        once(move || {
            let mut reg = Registry::load_from(root.clone()).unwrap();
            remove_source(&mut reg, "todo", |_, _| {}).unwrap();
        }),
    );

    home.refresh_with(&adapters).unwrap_err();

    assert_eq!(home.index().source_stream("todo").unwrap(), None);
    assert_eq!(home.tasks("p-A"), Vec::new());
}

#[test]
fn a_listing_that_is_saved_late_does_not_replace_a_newer_one() {
    let home = Home::started();
    let reg = home.reg();
    let older = check_source_with_adapters(
        &reg,
        "todo",
        reg.source("todo").unwrap().clone(),
        None,
        true,
        &home.fake.adapters(),
        &|_| {},
    )
    .unwrap();
    home.fake.set_changes(
        "c1",
        "c2",
        json!({"projects": [{"id": "p-B", "is_deleted": true}, project("p-C", "New")]}),
    );
    home.refresh().unwrap();

    cadet_sources::save_source(&mut home.reg(), &older, NOW_MS).unwrap();

    assert_eq!(home.status("p-B"), "deleted");
    assert_eq!(home.status("p-C"), "listed");
}

#[test]
fn what_happened_to_tasks_of_a_project_that_goes_away_still_arrives() {
    for (name, gone) in [
        (
            "archived",
            json!({"id": "p-A", "name": "Home", "is_archived": true}),
        ),
        ("deleted", json!({"id": "p-A", "is_deleted": true})),
    ] {
        let home = Home::started();
        let read_ms = home.index().last_sync("todo/p-A").unwrap();
        home.fake.set_changes(
            "c1",
            "c2",
            json!({
                "projects": [gone],
                "items": [
                    with(item("t-04", "p-A", "Pay rent"), json!({"checked": true})),
                    item("t-03", "p-A", "Water plants"),
                ],
            }),
        );
        home.fake.advance_clock(60_000);

        home.refresh().unwrap();

        assert_eq!(
            home.state("p-A", "Pay rent").as_deref(),
            Some("done"),
            "{name}"
        );
        assert_eq!(
            home.state("p-A", "Water plants").as_deref(),
            Some("open"),
            "{name}"
        );
        assert_eq!(home.titles("p-B"), Vec::<String>::new(), "{name}");
        assert_eq!(
            home.index().last_sync("todo/p-A").unwrap(),
            read_ms,
            "{name}"
        );
    }
}

#[test]
fn an_archived_project_is_only_stored_once_a_known_task_moves_there() {
    let home = Home::new();
    let archive = json!({"id": "p-Z", "name": "Archive", "is_archived": true});
    home.fake.set_full(
        "c1",
        json!({
            "projects": [project("p-A", "Home"), archive],
            "items": [item("t-04", "p-A", "Pay rent"), item("t-90", "p-Z", "Long ago")],
        }),
    );
    home.refresh().unwrap();
    assert_eq!(home.titles("p-Z"), Vec::<String>::new());
    let keys: i64 = rusqlite::Connection::open(home.reg().index_path())
        .unwrap()
        .query_row(
            "SELECT count(*) FROM source_task_keys WHERE project = 'p-Z'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(keys, 0);

    home.fake.set_changes(
        "c1",
        "c2",
        json!({"items": [item("t-04", "p-Z", "Pay rent")]}),
    );
    home.refresh().unwrap();

    assert_eq!(home.titles("p-A"), Vec::<String>::new());
    assert_eq!(home.titles("p-Z"), ["Long ago", "Pay rent"]);
}

#[test]
fn a_deleted_project_is_reported_as_deleted_every_time_it_is_opened() {
    let home = Home::started();
    home.fake.set_changes(
        "c1",
        "c2",
        json!({"projects": [{"id": "p-B", "is_deleted": true}]}),
    );
    home.refresh().unwrap();
    let reg = home.reg();
    let project = reg.source_project("todo", "p-B").unwrap();

    for _ in 0..2 {
        let adapters = home.fake.adapters();
        let opened = open_remote_with_adapters(&reg, &project, &adapters).unwrap();
        let error = opened.backend.scan(None).unwrap_err();
        assert!(
            matches!(error, BackendError::ProjectDeleted(_)),
            "{error:?}"
        );
    }
    assert_eq!(home.titles("p-B"), ["Water plants"]);
}

#[test]
fn a_forgotten_project_that_is_still_there_comes_back_with_all_its_tasks() {
    let home = Home::started();
    let uid = home.tasks("p-A")[0].uid.clone();
    home.index().purge_project("todo/p-A").unwrap();
    home.index().forget_listed("todo", "p-A").unwrap();

    home.refresh().unwrap();

    assert_eq!(home.tasks("p-A").len(), 5);
    assert_eq!(home.tasks("p-A")[0].uid, uid);
    assert_eq!(
        home.fake.take_asked(),
        ["GET /api/v1/user", "sync *", "sync c1"]
    );
}

#[test]
fn a_record_this_version_cannot_read_is_replaced_once_and_keys_stay() {
    let home = Home::started();
    home.fake.rename_and_move();
    home.refresh().unwrap();
    home.fake.set_full(
        "c5",
        json!({
            "projects": [project("p-A", "House"), project("p-B", "Garden")],
            "items": [item("t-04", "p-A", "Pay rent"), item("t-06", "p-A", "Read book")],
        }),
    );
    let key = |home: &Home| home.tasks("p-A")[0].key.to_string();
    let before = key(&home);
    rusqlite::Connection::open(home.reg().index_path())
        .unwrap()
        .execute(
            "INSERT INTO source_stream_records VALUES ('todo', 'task', 't-old', 'p-A', '{}')",
            [],
        )
        .unwrap();
    home.fake.take_asked();

    home.refresh().unwrap();
    home.refresh().unwrap();

    let asked = home.fake.take_asked();
    let syncs: Vec<_> = asked.iter().filter(|a| a.starts_with("sync")).collect();
    assert_eq!(syncs, ["sync *", "sync c5", "sync c5"]);
    assert_eq!(key(&home), before);
}

#[test]
fn a_refused_completion_lookup_leaves_the_recovery_standing() {
    let home = Home::started();
    let adapters = home.fake.adapters();
    home.refresh_with(&adapters).unwrap();
    home.fake.expire_checkpoints();
    home.fake.set_full(
        "c9",
        json!({"projects": [project("p-A", "Home"), project("p-B", "Garden")], "items": []}),
    );
    home.fake.refuse_lookups();
    home.fake.advance_clock(60_000);

    home.refresh_with(&adapters).unwrap();

    assert_eq!(home.checkpoint(), "c9");
    assert_eq!(home.state("p-A", "Pay rent").as_deref(), Some("unlisted"));
}

#[test]
fn a_wait_holds_for_every_source_of_the_same_account() {
    let home = Home::started();
    save(home.dir.path(), &home.fake, "again", "u-alpha");
    let limited = r#"{"error":"Too many requests","error_extra":{"retry_after":30}}"#;
    home.fake.fail_next(MockResponse::status(429, limited));
    home.refresh().unwrap_err();
    home.fake.take_asked();

    let adapters = home.fake.adapters();
    let error =
        refresh_source_with_adapters(&home.reg(), "again", NOW_MS, &adapters, &|_| {}).unwrap_err();

    assert!(
        matches!(error, SourceError::RateLimited { .. }),
        "{error:?}"
    );
    assert_eq!(home.fake.take_asked(), Vec::<String>::new());
}

#[test]
fn a_wait_from_adding_a_source_holds_after_a_restart_and_under_another_name() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.first_snapshot();
    let add = |name: &str, adapters: &AdapterRegistry| {
        let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        let config = SourceConfig {
            kind: "todoist".into(),
            url: Some(fake.url().into()),
            account: None,
            projects: None,
            exclude: Vec::new(),
            token_env: None,
            renames: Default::default(),
        };
        let token = Some(TOKEN.to_string());
        check_source_with_adapters(&reg, name, config, token, false, adapters, &|_| {})
    };
    let adapters = fake.adapters();
    add("todo", &adapters).unwrap();
    let limited = r#"{"error":"Too many requests","error_extra":{"retry_after":30}}"#;
    fake.fail_next(MockResponse::status(429, limited));
    add("todo", &adapters).err().unwrap();
    fake.take_asked();

    let error = add("again", &fake.adapters()).err().unwrap();

    assert!(
        matches!(error, SourceError::RateLimited { .. }),
        "{error:?}"
    );
    assert_eq!(fake.take_asked(), ["GET /api/v1/user"]);
}

#[test]
fn a_wait_during_a_switch_belongs_to_the_account_of_the_new_token() {
    let home = Home::started();
    let token = "synthetic-beta-token";
    home.fake.also_answer_for(token, "u-beta");
    let adapters = home.fake.adapters();
    let switch = || {
        let reg = home.reg();
        let mut config = reg.source("todo").unwrap().clone();
        config.account = Some("u-beta".into());
        let token = Some(token.to_string());
        check_source_with_adapters(&reg, "todo", config, token, true, &adapters, &|_| {})
    };
    switch().unwrap();
    let limited = r#"{"error":"Too many requests","error_extra":{"retry_after":30}}"#;
    home.fake.fail_next(MockResponse::status(429, limited));
    let error = switch().err().unwrap();
    assert!(
        matches!(error, SourceError::RateLimited { .. }),
        "{error:?}"
    );

    home.refresh_with(&adapters).unwrap();
}

#[test]
fn a_slow_account_does_not_hold_up_another_one() {
    let home = Home::started();
    let beta = tempfile::tempdir().unwrap();
    let (entered, waiting) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Mutex::new(released);
    let adapters = home.fake.adapters_with(
        0,
        once(move || {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20))
                .unwrap();
        }),
    );
    home.fake.also_answer_for("synthetic-beta-token", "u-beta");
    save_with_token(
        beta.path(),
        &home.fake,
        "todo",
        "u-beta",
        "synthetic-beta-token",
    );
    let beta_reg = Registry::load_from(beta.path().to_path_buf()).unwrap();

    std::thread::scope(|scope| {
        let slow = scope.spawn(|| home.refresh_with(&adapters));
        waiting.recv().unwrap();
        let quick = refresh_source_with_adapters(&beta_reg, "todo", NOW_MS, &adapters, &|_| {});
        release.send(()).unwrap();
        slow.join().unwrap().unwrap();
        quick.unwrap();
    });
}

#[test]
fn a_task_moved_out_of_a_project_that_then_goes_away_is_shown_once() {
    let left =
        json!({"project_id": "p-A", "user_id": "u-alpha", "state": "deleted", "is_deleted": true});
    for (name, change) in [
        (
            "deleted",
            json!({"projects": [{"id": "p-A", "is_deleted": true}]}),
        ),
        (
            "archived",
            json!({"projects": [{"id": "p-A", "name": "Home", "is_archived": true}]}),
        ),
        ("lost", json!({"collaborator_states": [left]})),
    ] {
        let home = Home::started();
        let uid = home
            .tasks("p-A")
            .into_iter()
            .find(|task| task.title == "Pay rent")
            .unwrap()
            .uid;
        let moved = json!({"items": [item("t-04", "p-B", "Pay rent")]});
        home.fake.set_changes("c1", "c2", with(change, moved));

        home.refresh().unwrap();

        assert_eq!(home.titles("p-B"), ["Pay rent", "Water plants"], "{name}");
        assert!(
            home.tasks("p-B").iter().any(|task| task.uid == uid),
            "{name}"
        );
        assert_eq!(
            home.titles("p-A"),
            ["Old errand", "Plan the week", "Read book", "Write the list"],
            "{name}"
        );
    }
}

#[test]
fn a_hidden_project_leaves_no_tasks_in_the_index() {
    let home = Home::new();
    let mut reg = home.reg();
    let mut config = reg.source("todo").unwrap().clone();
    config.exclude = vec!["p-A".into()];
    reg.update(|reg| reg.put_source("todo", &config, true))
        .unwrap();

    home.refresh().unwrap();

    assert_eq!(home.tasks("p-A"), Vec::new());
    assert_eq!(home.titles("p-B"), ["Water plants"]);
}

#[test]
fn removing_the_source_removes_its_stream() {
    let home = Home::started();
    let mut reg = home.reg();

    remove_source(&mut reg, "todo", |_, _| {}).unwrap();

    assert_eq!(home.index().source_stream("todo").unwrap(), None);
    assert_eq!(home.tasks("p-A"), Vec::new());
}

#[test]
fn an_unsupported_write_is_refused_before_any_request() {
    let home = Home::started();
    let adapters = home.fake.adapters();
    let reg = home.reg();
    let project = reg.source_project("todo", "p-A").unwrap();
    let opened = open_remote_with_adapters(&reg, &project, &adapters).unwrap();
    let task = home.tasks("p-A").remove(0);
    home.fake.take_asked();

    for capability in [Capability::Edit, Capability::Create, Capability::Delete] {
        let error = require_project_capability_with_adapters(&reg, &project, capability, &adapters)
            .unwrap_err();
        assert!(matches!(error, SourceError::Unsupported(_)), "{error:?}");
    }
    let put = opened
        .backend
        .put(task.clone(), None, PutOptions::default());
    assert!(
        matches!(put, Err(BackendError::Unsupported { .. })),
        "{put:?}"
    );
    let delete = opened.backend.delete(task.uid, None);
    assert!(
        matches!(delete, Err(BackendError::Unsupported { .. })),
        "{delete:?}"
    );
    assert_eq!(home.fake.take_asked(), Vec::<String>::new());
}

#[test]
fn only_the_official_address_is_accepted_outside_tests() {
    let home = Home::new();
    let reg = home.reg();
    let config = reg.source("todo").unwrap();

    let error = AdapterRegistry::default()
        .resolve_configured("todo", config)
        .err()
        .unwrap();

    assert!(
        error
            .to_string()
            .contains("must be `https://api.todoist.com`"),
        "{error}"
    );
}

#[test]
fn the_live_check_reads_an_injected_account_without_storing_its_token() {
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "todoist::live_check_with_an_injected_account",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(CHECK_TOKEN, TOKEN)
        .env("CADET_TODOIST_TEST_TOKEN", "must-not-be-used")
        .output()
        .unwrap();
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "{child:?}"
    );
}

#[test]
#[ignore = "run by the_live_check_reads_an_injected_account_without_storing_its_token"]
fn live_check_with_an_injected_account() {
    if std::env::var(CHECK_TOKEN).is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.first_snapshot();

    let report = check::run(dir.path(), CHECK_TOKEN, &fake.adapters(), NOW_MS).unwrap();

    assert!(!dir.path().join("credentials.toml").exists());
    assert_eq!((report.projects, report.active), (2, 6));
    assert_eq!((report.sub_tasks, report.recurring), (1, 1));
    assert!(
        report.unknown_checkpoint.starts_with("recognised as stale"),
        "{report:?}"
    );
    let writes: Vec<_> = fake
        .take_asked()
        .into_iter()
        .filter(|asked| !asked.starts_with("sync ") && !asked.starts_with("GET "))
        .collect();
    assert_eq!(writes, Vec::<String>::new());
}

fn rich_todoist_snapshot() -> serde_json::Value {
    let rich = with(
        item("t-rich", "p-A", "Rich scheduled task"),
        json!({
            "description": "Keep this body verbatim",
            "priority": 4,
            "labels": ["urgent", "home"],
            "due": {
                "date": "2026-03-28T07:00:00Z",
                "timezone": "Europe/Berlin",
                "string": "every day at 08:00",
                "lang": "en",
                "is_recurring": true,
            },
            "deadline": {"date": "2026-04-15"},
            "duration": {"amount": 45, "unit": "minute"},
            "parent_id": "t-01",
            "section_id": "s-1",
            "responsible_uid": "u-collab",
            "comments": [{"id": "c-1", "content": "Preserve comment"}],
            "x_unknown_provider_meta": {"nested": [1, 2, 3], "opaque": "keep"},
        }),
    );
    json!({
        "projects": [project("p-A", "Home")],
        "sections": [{"id": "s-1", "name": "Today", "project_id": "p-A", "is_deleted": false}],
        "items": [
            item("t-01", "p-A", "Parent task"),
            item("t-ord", "p-A", "Ordinary task"),
            rich,
        ],
    })
}

fn open_todoist_backend(
    reg: &Registry,
    project_id: &str,
    adapters: &AdapterRegistry,
) -> Box<dyn cadet_sources::SourceBackend> {
    let project = reg.source_project("todo", project_id).unwrap();
    open_remote_with_adapters(reg, &project, adapters)
        .unwrap()
        .backend
}

fn assert_no_outbox_changes(home: &Path) {
    if let Ok(ob) = cadet_app::outbox::Outbox::open(home) {
        assert!(ob.waiting_changes().unwrap().is_empty());
    }
}

#[test]
fn title_edit_sends_only_id_and_content_and_preserves_rich_task_fields_comment_and_unknown_json() {
    use cadet_core::{FieldValue, revision};
    use cadet_sources::todoist::writes::pending_writes;

    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.set_full("c1", rich_todoist_snapshot());
    save(dir.path(), &fake, "todo", "u-alpha");

    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    let adapters = fake.adapters_writable();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &adapters, &|_| {}).unwrap();
    fake.take_asked();
    fake.take_write_commands();

    let backend = open_todoist_backend(&reg, "p-A", &adapters);
    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    let cached = index.list_cached_tasks("todo/p-A").unwrap();
    let ordinary = cached
        .iter()
        .find(|t| t.title == "Ordinary task")
        .unwrap()
        .clone();
    let rev_ord = revision(&ordinary);

    let mut edited_ord = ordinary.clone();
    edited_ord.title = "Ordinary task renamed".into();
    backend
        .put(edited_ord, Some(rev_ord), PutOptions::default())
        .unwrap();

    let cmds = fake.take_write_commands();
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].command_type, "item_update");
    let args = cmds[0].args.as_object().unwrap();
    let mut keys: Vec<&str> = args.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["content", "id"]);
    assert_eq!(args["id"], "t-ord");
    assert_eq!(args["content"], "Ordinary task renamed");
    assert!(pending_writes(dir.path()).unwrap().is_empty());
    assert_no_outbox_changes(dir.path());

    let rich_before = fake.raw_item("u-alpha", "t-rich").unwrap();
    let rich_task = index
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Rich scheduled task")
        .unwrap();
    let rev_rich = revision(&rich_task);
    let mut edited_rich = rich_task.clone();
    edited_rich.title = "Rich scheduled task renamed".into();
    backend
        .put(edited_rich, Some(rev_rich), PutOptions::default())
        .unwrap();

    let cmds = fake.take_write_commands();
    assert_eq!(cmds.len(), 1);
    let args = cmds[0].args.as_object().unwrap();
    let mut keys: Vec<&str> = args.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["content", "id"]);
    assert_eq!(args["id"], "t-rich");
    assert_eq!(args["content"], "Rich scheduled task renamed");

    let rich_after = fake.raw_item("u-alpha", "t-rich").unwrap();
    assert_eq!(rich_after["content"], "Rich scheduled task renamed");
    for untouched in [
        "description",
        "priority",
        "labels",
        "due",
        "deadline",
        "duration",
        "parent_id",
        "section_id",
        "responsible_uid",
        "comments",
        "x_unknown_provider_meta",
    ] {
        assert_eq!(rich_after[untouched], rich_before[untouched], "{untouched}");
    }

    let reread = backend.get(rich_task.uid.clone()).unwrap().unwrap();
    assert_eq!(reread.title, "Rich scheduled task renamed");
    assert_eq!(reread.body, "Keep this body verbatim");
    assert_eq!(reread.priority.as_str(), "p1");
    assert_eq!(reread.tags, vec!["urgent", "home"]);
    assert_eq!(reread.parent, rich_task.parent);
    assert_eq!(
        reread.fields.get("deadline"),
        Some(&FieldValue::Date("2026-04-15".into()))
    );
    assert_eq!(
        reread.fields.get("duration"),
        Some(&FieldValue::Str("45 minute".into()))
    );
    assert_eq!(
        reread.fields.get("section"),
        Some(&FieldValue::Str("Today".into()))
    );
    assert_eq!(
        reread.fields.get("assignee"),
        Some(&FieldValue::Str("u-collab".into()))
    );
    assert_eq!(
        reread.fields.get("repeats"),
        Some(&FieldValue::Str("every day at 08:00".into()))
    );
    assert!(pending_writes(dir.path()).unwrap().is_empty());
    assert_no_outbox_changes(dir.path());
}

#[test]
fn preflight_rejects_stale_title_with_zero_writes_and_post_preflight_race_is_lww() {
    use cadet_core::revision;

    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.first_snapshot();
    save(dir.path(), &fake, "todo", "u-alpha");

    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    let adapters = fake.adapters_writable_with(60_000, None);
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &adapters, &|_| {}).unwrap();

    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    let rent = index
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let stale_rev = revision(&rent);

    fake.advance_clock(1_000);
    fake.set_item_content("u-alpha", "t-04", "Remote client changed title");
    fake.take_write_commands();

    let backend = open_todoist_backend(&reg, "p-A", &adapters);
    let mut stale_edit = rent.clone();
    stale_edit.title = "My stale edit".into();
    let err = backend
        .put(stale_edit, Some(stale_rev), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
    assert!(fake.take_write_commands().is_empty());

    let fresh_rent = backend.get(rent.uid.clone()).unwrap().unwrap();
    assert_eq!(fresh_rent.title, "Remote client changed title");
    let fresh_rev = revision(&fresh_rent);

    let fake_ptr = Arc::new(Mutex::new(false));
    let injected = Arc::clone(&fake_ptr);
    let race_fake = FakeTodoist::start(TOKEN, "u-alpha");
    race_fake.first_snapshot();
    let dir2 = tempfile::tempdir().unwrap();
    save(dir2.path(), &race_fake, "todo", "u-alpha");
    let reg2 = Registry::load_from(dir2.path().to_path_buf()).unwrap();
    let initial_adapters = race_fake.adapters_writable();
    refresh_source_with_adapters(&reg2, "todo", NOW_MS, &initial_adapters, &|_| {}).unwrap();
    let idx2 = SqliteIndex::open(&reg2.index_path()).unwrap();
    let task2 = idx2
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let rev2 = revision(&task2);

    let race_fake_arc = Arc::new(race_fake);
    let hook_fake = Arc::clone(&race_fake_arc);
    let race_adapters = race_fake_arc.adapters_writable_with(
        0,
        Some(Arc::new(move || {
            let mut done = injected.lock().unwrap();
            if !*done {
                *done = true;
                hook_fake.advance_clock(1_000);
                hook_fake.set_item_content("u-alpha", "t-04", "Interleaved client title");
                hook_fake.advance_clock(1_000);
            }
        })),
    );
    let race_backend = open_todoist_backend(&reg2, "p-A", &race_adapters);
    let mut mine = task2.clone();
    mine.title = "Last write wins title".into();
    race_backend
        .put(mine, Some(rev2), PutOptions::default())
        .unwrap();
    assert_eq!(
        race_fake_arc.raw_item("u-alpha", "t-04").unwrap()["content"],
        "Last write wins title"
    );
    assert!(!fresh_rev.as_str().is_empty());
}

#[test]
fn missing_write_capability_and_non_title_edits_refuse_with_zero_requests() {
    use cadet_core::revision;

    let home = Home::started();
    let reg = home.reg();
    let task = home
        .tasks("p-A")
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let rev = revision(&task);

    home.fake.take_asked();
    let project = reg.source_project("todo", "p-A").unwrap();
    let err = require_project_capability_with_adapters(
        &reg,
        &project,
        Capability::EditTitle,
        &home.fake.adapters(),
    )
    .unwrap_err();
    assert!(matches!(err, SourceError::Unsupported(_)), "{err:?}");
    assert!(home.fake.take_asked().is_empty());

    let ro_backend = open_todoist_backend(&reg, "p-A", &home.fake.adapters());
    home.fake.take_asked();
    let mut title_edit = task.clone();
    title_edit.title = "Blocked on read-only".into();
    let err = ro_backend
        .put(title_edit, Some(rev.clone()), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::Unsupported { .. }), "{err:?}");
    assert!(matches!(
        ro_backend.persist_high_water(1),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(home.fake.take_asked().is_empty());
    assert!(home.fake.take_write_commands().is_empty());

    let rw_adapters = home.fake.adapters_writable();
    home.refresh_with(&rw_adapters).unwrap();
    let rw_backend = open_todoist_backend(&reg, "p-A", &rw_adapters);
    assert!(rw_backend.capabilities().supports(Capability::EditTitle));
    assert!(!rw_backend.capabilities().supports(Capability::Edit));
    assert!(!rw_backend.capabilities().supports(Capability::Outbox));
    home.fake.take_asked();
    rw_backend.persist_high_water(1).unwrap();
    assert!(home.fake.take_asked().is_empty());

    home.fake.take_write_commands();
    let mut body_edit = task.clone();
    body_edit.body = "Disallowed body edit".into();
    let err = rw_backend
        .put(body_edit, Some(rev.clone()), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::Unsupported { .. }), "{err:?}");
    assert!(home.fake.take_write_commands().is_empty());

    let mut prio_edit = task.clone();
    prio_edit.priority = cadet_core::Priority::new("p1");
    let err = rw_backend
        .put(prio_edit, Some(rev.clone()), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::Unsupported { .. }), "{err:?}");
    assert!(home.fake.take_write_commands().is_empty());

    let err = rw_backend.delete(task.uid.clone(), Some(rev)).unwrap_err();
    assert!(matches!(err, BackendError::Unsupported { .. }), "{err:?}");
    assert!(home.fake.take_write_commands().is_empty());
    assert_no_outbox_changes(home.dir.path());
}

#[test]
fn lost_reply_restart_retries_identical_bytes_and_uuid_inside_window_without_double_apply() {
    use cadet_core::revision;
    use cadet_sources::todoist::writes::{WriteState, pending_writes};

    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.first_snapshot();
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &fake.adapters_writable(), &|_| {}).unwrap();

    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    let rent = index
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let rev = revision(&rent);

    fake.lose_next_write_reply(false, false);
    let backend1 = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    let mut edited = rent.clone();
    edited.title = "Pay rent retried".into();
    let err = backend1
        .put(edited.clone(), Some(rev.clone()), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");

    let first_cmds = fake.take_write_commands();
    assert_eq!(first_cmds.len(), 1);
    let journal_rows = pending_writes(dir.path()).unwrap();
    assert_eq!(journal_rows.len(), 1);
    assert_eq!(journal_rows[0].state, WriteState::Uncertain);
    assert_eq!(journal_rows[0].uuid, first_cmds[0].uuid);

    fake.advance_clock(60_000);
    let backend2 = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    backend2
        .put(edited.clone(), Some(rev), PutOptions::default())
        .unwrap();

    let retry_cmds = fake.take_write_commands();
    assert_eq!(retry_cmds.len(), 1);
    assert_eq!(retry_cmds[0].uuid, first_cmds[0].uuid);
    assert_eq!(retry_cmds[0].raw_body, first_cmds[0].raw_body);
    assert_eq!(fake.apply_count("u-alpha", "t-04"), 1);
    assert_eq!(
        fake.raw_item("u-alpha", "t-04").unwrap()["content"],
        "Pay rent retried"
    );
    assert!(pending_writes(dir.path()).unwrap().is_empty());

    let book = index
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Read book")
        .unwrap();
    let book_rev = revision(&book);
    fake.lose_next_write_reply(true, true);
    let mut book_edit = book.clone();
    book_edit.title = "Read book deduped".into();
    let err = backend2
        .put(
            book_edit.clone(),
            Some(book_rev.clone()),
            PutOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    let dedup_first = fake.take_write_commands();
    assert_eq!(fake.apply_count("u-alpha", "t-06"), 1);

    let backend3 = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    backend3
        .put(book_edit, Some(book_rev), PutOptions::default())
        .unwrap();
    let dedup_retry = fake.take_write_commands();
    assert_eq!(dedup_retry.len(), 1);
    assert_eq!(dedup_retry[0].uuid, dedup_first[0].uuid);
    assert_eq!(dedup_retry[0].raw_body, dedup_first[0].raw_body);
    assert_eq!(fake.apply_count("u-alpha", "t-06"), 1);
    assert_eq!(
        backend3.get(book.uid).unwrap().unwrap().title,
        "Read book deduped"
    );
    assert!(pending_writes(dir.path()).unwrap().is_empty());
}

#[test]
fn lost_success_when_remote_matches_desired_and_lost_request_with_competing_edit_never_replay() {
    use cadet_core::revision;
    use cadet_sources::todoist::writes::{WriteState, pending_writes, reconcile_pending_write};

    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.first_snapshot();
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &fake.adapters_writable(), &|_| {}).unwrap();
    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    let rent = index
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let rev = revision(&rent);

    fake.lose_next_write_reply(true, false);
    let backend = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    let mut edited = rent.clone();
    edited.title = "Pay rent already applied".into();
    let err = backend
        .put(edited.clone(), Some(rev.clone()), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    fake.take_write_commands();

    let restarted = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    let err = restarted
        .put(edited, Some(rev), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    assert!(fake.take_write_commands().is_empty());
    let rows = pending_writes(dir.path()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, WriteState::NeedsReconciliation);
    assert_eq!(
        rows[0].observed_value.as_deref(),
        Some("Pay rent already applied")
    );
    assert!(
        reconcile_pending_write(dir.path(), &rows[0].binding_key, &rent.uid, &rows[0].uuid)
            .unwrap()
    );
    assert!(pending_writes(dir.path()).unwrap().is_empty());

    let book = index
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Read book")
        .unwrap();
    let book_rev = revision(&book);
    fake.lose_next_write_reply(false, false);
    let mut book_edit = book.clone();
    book_edit.title = "Read book mine".into();
    let err = restarted
        .put(
            book_edit.clone(),
            Some(book_rev.clone()),
            PutOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    let first_uuid = fake.take_write_commands()[0].uuid.clone();

    fake.advance_clock(5_000);
    fake.set_item_content("u-alpha", "t-06", "Competing remote title");

    let err = restarted
        .put(book_edit, Some(book_rev), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    assert!(fake.take_write_commands().is_empty());
    let rows = pending_writes(dir.path()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, WriteState::NeedsReconciliation);
    assert_eq!(
        rows[0].observed_value.as_deref(),
        Some("Competing remote title")
    );
    assert!(
        reconcile_pending_write(dir.path(), &rows[0].binding_key, &book.uid, &rows[0].uuid)
            .unwrap()
    );
    assert!(pending_writes(dir.path()).unwrap().is_empty());

    let latest_book = restarted.get(book.uid.clone()).unwrap().unwrap();
    assert_eq!(latest_book.title, "Competing remote title");
    let latest_rev = revision(&latest_book);
    let mut fresh_decision = latest_book.clone();
    fresh_decision.title = "Fresh user decision".into();
    restarted
        .put(fresh_decision, Some(latest_rev), PutOptions::default())
        .unwrap();
    let fresh_cmds = fake.take_write_commands();
    assert_eq!(fresh_cmds.len(), 1);
    assert_ne!(fresh_cmds[0].uuid, first_uuid);
    assert!(pending_writes(dir.path()).unwrap().is_empty());

    let errand = index
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Old errand")
        .unwrap();
    let errand_rev = revision(&errand);
    fake.lose_next_write_reply(false, false);
    let mut errand_edit = errand.clone();
    errand_edit.title = "Errand renamed".into();
    assert!(matches!(
        restarted.put(
            errand_edit.clone(),
            Some(errand_rev.clone()),
            PutOptions::default()
        ),
        Err(BackendError::WriteUncertain(_))
    ));
    fake.take_write_commands();
    assert!(matches!(
        restarted.put(
            errand_edit.clone(),
            Some(cadet_core::Revision::from_raw("stale-rev")),
            PutOptions::default()
        ),
        Err(BackendError::RevisionMismatch)
    ));
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(
        pending_writes(dir.path()).unwrap()[0].state,
        WriteState::Uncertain
    );

    fake.advance_clock(3_000);
    fake.set_item_description("u-alpha", "t-05", "Remote body changed");
    let err = restarted
        .put(errand_edit, Some(errand_rev), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    assert!(fake.take_write_commands().is_empty());
    let rows = pending_writes(dir.path()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, WriteState::NeedsReconciliation);
    assert!(
        reconcile_pending_write(dir.path(), &rows[0].binding_key, &errand.uid, &rows[0].uuid)
            .unwrap()
    );
    assert!(pending_writes(dir.path()).unwrap().is_empty());
}

#[test]
fn changed_intent_expired_window_backward_clock_and_per_command_error() {
    use cadet_core::revision;
    use cadet_sources::todoist::writes::{
        DEDUP_WINDOW_MS, WriteState, pending_writes, reconcile_pending_write,
    };

    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.first_snapshot();
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &fake.adapters_writable(), &|_| {}).unwrap();
    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    let rent = index
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let rev = revision(&rent);
    let backend = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());

    fake.lose_next_write_reply(false, false);
    let mut intent_a = rent.clone();
    intent_a.title = "Intent A".into();
    assert!(matches!(
        backend.put(intent_a.clone(), Some(rev.clone()), PutOptions::default()),
        Err(BackendError::WriteUncertain(_))
    ));
    fake.take_write_commands();

    let mut intent_b = rent.clone();
    intent_b.title = "Intent B".into();
    assert!(matches!(
        backend.put(intent_b, Some(rev.clone()), PutOptions::default()),
        Err(BackendError::WriteUncertain(_))
    ));
    assert!(fake.take_write_commands().is_empty());
    let rows = pending_writes(dir.path()).unwrap();
    assert_eq!(rows[0].state, WriteState::NeedsReconciliation);
    assert!(
        reconcile_pending_write(dir.path(), &rows[0].binding_key, &rent.uid, &rows[0].uuid)
            .unwrap()
    );

    fake.lose_next_write_reply(false, false);
    assert!(matches!(
        backend.put(intent_a.clone(), Some(rev.clone()), PutOptions::default()),
        Err(BackendError::WriteUncertain(_))
    ));
    fake.take_write_commands();
    fake.advance_clock(DEDUP_WINDOW_MS);
    assert!(matches!(
        backend.put(intent_a.clone(), Some(rev.clone()), PutOptions::default()),
        Err(BackendError::WriteUncertain(_))
    ));
    assert!(fake.take_write_commands().is_empty());
    let rows = pending_writes(dir.path()).unwrap();
    assert_eq!(rows[0].state, WriteState::NeedsReconciliation);
    assert!(
        reconcile_pending_write(dir.path(), &rows[0].binding_key, &rent.uid, &rows[0].uuid)
            .unwrap()
    );

    fake.lose_next_write_reply(false, false);
    assert!(matches!(
        backend.put(intent_a.clone(), Some(rev.clone()), PutOptions::default()),
        Err(BackendError::WriteUncertain(_))
    ));
    fake.take_write_commands();
    let rows = pending_writes(dir.path()).unwrap();
    fake.set_clock(rows[0].earliest_send_ms - 10_000);
    assert!(matches!(
        backend.put(intent_a.clone(), Some(rev.clone()), PutOptions::default()),
        Err(BackendError::WriteUncertain(_))
    ));
    assert!(fake.take_write_commands().is_empty());
    let rows = pending_writes(dir.path()).unwrap();
    assert_eq!(rows[0].state, WriteState::NeedsReconciliation);
    fake.set_clock(rows[0].earliest_send_ms + 10_000);
    assert!(
        reconcile_pending_write(dir.path(), &rows[0].binding_key, &rent.uid, &rows[0].uuid)
            .unwrap()
    );

    fake.fail_next_write_status(json!({
        "error_tag": "ITEM_NOT_FOUND",
        "error_code": 22,
        "error": "Item not found",
        "http_code": 400
    }));
    let err = backend
        .put(intent_a.clone(), Some(rev.clone()), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
    assert_eq!(
        fake.raw_item("u-alpha", "t-04").unwrap()["content"],
        "Pay rent"
    );
    assert!(pending_writes(dir.path()).unwrap().is_empty());

    fake.omit_next_sync_status();
    let err = backend
        .put(intent_a, Some(rev), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    assert_eq!(pending_writes(dir.path()).unwrap().len(), 1);
}

#[test]
fn account_rebind_with_reused_task_ids_and_changed_title_after_ack_stay_isolated() {
    use cadet_core::revision;
    use cadet_sources::todoist::writes::pending_writes;

    const BETA_TOKEN: &str = "synthetic-beta-token";

    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.also_answer_for(BETA_TOKEN, "u-beta");
    fake.set_user_full(
        "u-alpha",
        "a1",
        json!({
            "projects": [project("p-A", "Shared")],
            "items": [item("t-01", "p-A", "Shared title")],
        }),
    );
    fake.set_user_full(
        "u-beta",
        "b1",
        json!({
            "projects": [project("p-A", "Shared")],
            "items": [item("t-01", "p-A", "Shared title")],
        }),
    );
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg_a = Registry::load_from(dir.path().to_path_buf()).unwrap();
    refresh_source_with_adapters(&reg_a, "todo", NOW_MS, &fake.adapters_writable(), &|_| {})
        .unwrap();
    let task_a = SqliteIndex::open(&reg_a.index_path())
        .unwrap()
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .remove(0);
    let rev_a = revision(&task_a);

    fake.lose_next_write_reply(false, false);
    let backend_a = open_todoist_backend(&reg_a, "p-A", &fake.adapters_writable());
    let mut edit_a = task_a.clone();
    edit_a.title = "Alpha uncertain edit".into();
    assert!(matches!(
        backend_a.put(edit_a.clone(), Some(rev_a.clone()), PutOptions::default()),
        Err(BackendError::WriteUncertain(_))
    ));
    fake.take_write_commands();

    fake.answer_as("u-beta");
    let err = backend_a
        .put(edit_a, Some(rev_a), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(
        fake.raw_item("u-beta", "t-01").unwrap()["content"],
        "Shared title"
    );

    fake.answer_as("u-alpha");
    save_with_token(dir.path(), &fake, "todo", "u-beta", BETA_TOKEN);
    let reg_b = Registry::load_from(dir.path().to_path_buf()).unwrap();
    refresh_source_with_adapters(&reg_b, "todo", NOW_MS, &fake.adapters_writable(), &|_| {})
        .unwrap();
    let task_b = SqliteIndex::open(&reg_b.index_path())
        .unwrap()
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .remove(0);
    assert_ne!(task_b.uid, task_a.uid);
    let rev_b = revision(&task_b);
    let backend_b = open_todoist_backend(&reg_b, "p-A", &fake.adapters_writable());
    let mut edit_b = task_b.clone();
    edit_b.title = "Beta acknowledged edit".into();
    backend_b
        .put(edit_b, Some(rev_b), PutOptions::default())
        .unwrap();
    let cmds_b1 = fake.take_write_commands();
    assert_eq!(cmds_b1.len(), 1);
    assert_eq!(cmds_b1[0].user, "u-beta");
    assert_eq!(
        fake.raw_item("u-alpha", "t-01").unwrap()["content"],
        "Shared title"
    );
    assert_eq!(
        fake.raw_item("u-beta", "t-01").unwrap()["content"],
        "Beta acknowledged edit"
    );

    fake.advance_clock(5_000);
    fake.set_item_content("u-beta", "t-01", "Beta changed after ack");
    let latest_b = backend_b.get(task_b.uid.clone()).unwrap().unwrap();
    let rev_b2 = revision(&latest_b);
    let mut edit_b2 = latest_b.clone();
    edit_b2.title = "Beta second edit".into();
    backend_b
        .put(edit_b2, Some(rev_b2), PutOptions::default())
        .unwrap();
    let cmds_b2 = fake.take_write_commands();
    assert_eq!(cmds_b2.len(), 1);
    assert_ne!(cmds_b2[0].uuid, cmds_b1[0].uuid);
    let remaining = pending_writes(dir.path()).unwrap();
    assert!(remaining.iter().all(|row| row.account_id == "u-alpha"));
}

const COMPETING_HOME: &str = "CADET_TEST_COMPETING_HOME";
const COMPETING_URL: &str = "CADET_TEST_COMPETING_URL";

#[test]
#[ignore = "run by two_competing_processes_claiming_same_intent_never_send_duplicate_writes"]
fn competing_process_helper() {
    use cadet_core::revision;

    let (Ok(home), Ok(url)) = (std::env::var(COMPETING_HOME), std::env::var(COMPETING_URL)) else {
        return;
    };
    let mut adapters = AdapterRegistry::default();
    adapters.register(Arc::new(cadet_sources::todoist::TodoistAdapter::for_test(
        cadet_sources::todoist::TestOptions {
            url,
            fresh_ms: 0,
            now: Arc::new(|| NOW_MS),
            before_commit: None,
            allow_title_write: true,
            before_write_send: None,
        },
    )));
    let reg = Registry::load_from(Path::new(&home).to_path_buf()).unwrap();
    let task = SqliteIndex::open(&reg.index_path())
        .unwrap()
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let rev = revision(&task);
    let backend = open_todoist_backend(&reg, "p-A", &adapters);
    let edited = Task {
        title: "Competing title".into(),
        ..task
    };
    let res = backend.put(edited, Some(rev), PutOptions::default());
    assert!(
        matches!(res, Err(BackendError::ProjectBusy)),
        "expected ProjectBusy in competing process, got {res:?}"
    );
}

#[test]
fn two_competing_processes_claiming_same_intent_never_send_duplicate_writes() {
    use cadet_core::revision;
    use cadet_sources::todoist::writes::pending_writes;

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTodoist::start(TOKEN, "u-alpha"));
    fake.first_snapshot();
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &fake.adapters_writable(), &|_| {}).unwrap();
    let task = SqliteIndex::open(&reg.index_path())
        .unwrap()
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let rev = revision(&task);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let adapters1 = fake.adapters_writable_with(
        0,
        Some(Arc::new(move || {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
        })),
    );

    let home_path = dir.path().to_path_buf();
    let task1 = Task {
        title: "Competing title".into(),
        ..task
    };
    let t1 = std::thread::spawn(move || {
        let reg1 = Registry::load_from(home_path).unwrap();
        let backend1 = open_todoist_backend(&reg1, "p-A", &adapters1);
        backend1.put(task1, Some(rev), PutOptions::default())
    });

    entered_rx.recv().unwrap();

    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "todoist::competing_process_helper",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(COMPETING_HOME, dir.path())
        .env(COMPETING_URL, fake.url())
        .output()
        .unwrap();
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "{child:?}"
    );

    release_tx.send(()).unwrap();
    t1.join().unwrap().unwrap();

    let cmds = fake.take_write_commands();
    assert_eq!(cmds.len(), 1);
    assert_eq!(fake.apply_count("u-alpha", "t-04"), 1);
    assert!(pending_writes(dir.path()).unwrap().is_empty());
}

#[test]
fn send_boundary_expiry_blocks_replay_without_double_apply() {
    use cadet_core::revision;
    use cadet_sources::todoist::writes::{
        DEDUP_WINDOW_MS, WriteState, pending_writes, reconcile_pending_write,
    };

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTodoist::start(TOKEN, "u-alpha"));
    fake.first_snapshot();
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &fake.adapters_writable(), &|_| {}).unwrap();

    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    let rent = index
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let rev = revision(&rent);

    fake.lose_next_write_reply(true, true);
    let backend1 = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    let mut edited = rent.clone();
    edited.title = "Pay rent once".into();
    let err = backend1
        .put(edited.clone(), Some(rev.clone()), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    let first_cmds = fake.take_write_commands();
    assert_eq!(first_cmds.len(), 1);
    assert_eq!(fake.apply_count("u-alpha", "t-04"), 1);

    let before_rows = pending_writes(dir.path()).unwrap();
    assert_eq!(before_rows.len(), 1);
    let earliest = before_rows[0].earliest_send_ms;

    fake.advance_clock(60_000);
    let fake_for_hook = Arc::clone(&fake);
    let adapters2 = fake.adapters_writable_with(
        0,
        Some(Arc::new(move || {
            fake_for_hook.advance_clock(DEDUP_WINDOW_MS);
        })),
    );
    let backend2 = open_todoist_backend(&reg, "p-A", &adapters2);
    let err = backend2
        .put(edited, Some(rev), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(fake.apply_count("u-alpha", "t-04"), 1);

    let after_rows = pending_writes(dir.path()).unwrap();
    assert_eq!(after_rows.len(), 1);
    assert_eq!(after_rows[0].state, WriteState::NeedsReconciliation);
    assert_eq!(after_rows[0].earliest_send_ms, earliest);
    assert_eq!(after_rows[0].uuid, first_cmds[0].uuid);

    assert!(
        reconcile_pending_write(
            dir.path(),
            &after_rows[0].binding_key,
            &rent.uid,
            &after_rows[0].uuid,
        )
        .unwrap()
    );
    assert!(pending_writes(dir.path()).unwrap().is_empty());
}

#[test]
fn repeated_uncertainty_across_restart_catches_clock_rollback_above_earliest_send() {
    use cadet_core::revision;
    use cadet_sources::todoist::writes::{WriteState, pending_writes};

    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.first_snapshot();
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &fake.adapters_writable(), &|_| {}).unwrap();

    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    let rent = index
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let rev = revision(&rent);

    fake.lose_next_write_reply(true, true);
    let backend1 = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    let mut edited = rent.clone();
    edited.title = "Pay rent repeated".into();
    let err = backend1
        .put(edited.clone(), Some(rev.clone()), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    let first_cmds = fake.take_write_commands();
    assert_eq!(first_cmds.len(), 1);
    assert_eq!(fake.apply_count("u-alpha", "t-04"), 1);

    let after_first = pending_writes(dir.path()).unwrap();
    assert_eq!(after_first.len(), 1);
    let earliest = after_first[0].earliest_send_ms;

    let attempt2_time = earliest + 120_000;
    fake.set_clock(attempt2_time);
    fake.lose_next_write_reply(true, true);
    let backend2 = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    let err = backend2
        .put(edited.clone(), Some(rev.clone()), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    let second_cmds = fake.take_write_commands();
    assert_eq!(second_cmds.len(), 1);
    assert_eq!(second_cmds[0].uuid, first_cmds[0].uuid);
    assert_eq!(fake.apply_count("u-alpha", "t-04"), 1);

    let after_second = pending_writes(dir.path()).unwrap();
    assert_eq!(after_second.len(), 1);
    assert_eq!(after_second[0].earliest_send_ms, earliest);
    assert!(
        after_second[0].last_synced_ms >= attempt2_time,
        "expected durable last_synced_ms >= {attempt2_time}, got {}",
        after_second[0].last_synced_ms
    );

    fake.set_clock(earliest + 60_000);
    let backend3 = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    let err = backend3
        .put(edited, Some(rev), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(fake.apply_count("u-alpha", "t-04"), 1);

    let after_third = pending_writes(dir.path()).unwrap();
    assert_eq!(after_third.len(), 1);
    assert_eq!(after_third[0].state, WriteState::NeedsReconciliation);
    assert_eq!(after_third[0].earliest_send_ms, earliest);
    assert!(after_third[0].last_synced_ms >= attempt2_time);
}

#[test]
fn send_boundary_margin_and_backward_clock_refuse_replay_without_requests() {
    use cadet_core::revision;
    use cadet_sources::todoist::writes::{MAX_SAFE_RETRY_AGE_MS, WriteState, pending_writes};

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTodoist::start(TOKEN, "u-alpha"));
    fake.first_snapshot();
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &fake.adapters_writable(), &|_| {}).unwrap();

    let index = SqliteIndex::open(&reg.index_path()).unwrap();
    let tasks = index.list_cached_tasks("todo/p-A").unwrap();
    let rent = tasks
        .iter()
        .find(|t| t.title == "Pay rent")
        .unwrap()
        .clone();
    let book = tasks
        .iter()
        .find(|t| t.title == "Read book")
        .unwrap()
        .clone();
    let rent_rev = revision(&rent);
    let book_rev = revision(&book);

    fake.lose_next_write_reply(true, true);
    let backend1 = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    let mut rent_edit = rent.clone();
    rent_edit.title = "Pay rent near edge".into();
    let err = backend1
        .put(
            rent_edit.clone(),
            Some(rent_rev.clone()),
            PutOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    fake.take_write_commands();
    assert_eq!(fake.apply_count("u-alpha", "t-04"), 1);

    let rent_earliest = pending_writes(dir.path())
        .unwrap()
        .into_iter()
        .find(|row| row.task_uid == rent.uid.as_str())
        .unwrap()
        .earliest_send_ms;

    fake.set_clock(rent_earliest + 60_000);
    let fake_for_margin = Arc::clone(&fake);
    let margin_adapters = fake.adapters_writable_with(
        0,
        Some(Arc::new(move || {
            fake_for_margin.set_clock(rent_earliest + MAX_SAFE_RETRY_AGE_MS);
        })),
    );
    let backend_edge = open_todoist_backend(&reg, "p-A", &margin_adapters);
    let err = backend_edge
        .put(rent_edit, Some(rent_rev), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(fake.apply_count("u-alpha", "t-04"), 1);
    let rent_row = pending_writes(dir.path())
        .unwrap()
        .into_iter()
        .find(|row| row.task_uid == rent.uid.as_str())
        .unwrap();
    assert_eq!(rent_row.state, WriteState::NeedsReconciliation);
    assert_eq!(rent_row.earliest_send_ms, rent_earliest);
    assert!(rent_row.last_synced_ms >= rent_earliest + MAX_SAFE_RETRY_AGE_MS);

    let book_start = rent_earliest + MAX_SAFE_RETRY_AGE_MS + 10_000;
    fake.set_clock(book_start);
    fake.lose_next_write_reply(true, true);
    let backend_book1 = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    let mut book_edit = book.clone();
    book_edit.title = "Read book rollback at send".into();
    let err = backend_book1
        .put(
            book_edit.clone(),
            Some(book_rev.clone()),
            PutOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    fake.take_write_commands();
    assert_eq!(fake.apply_count("u-alpha", "t-06"), 1);

    let book_earliest = pending_writes(dir.path())
        .unwrap()
        .into_iter()
        .find(|row| row.task_uid == book.uid.as_str())
        .unwrap()
        .earliest_send_ms;

    fake.set_clock(book_earliest + 60_000);
    let fake_for_rollback = Arc::clone(&fake);
    let rollback_adapters = fake.adapters_writable_with(
        0,
        Some(Arc::new(move || {
            fake_for_rollback.set_clock(book_earliest + 30_000);
        })),
    );
    let backend_book2 = open_todoist_backend(&reg, "p-A", &rollback_adapters);
    let err = backend_book2
        .put(book_edit, Some(book_rev), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::WriteUncertain(_)), "{err:?}");
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(fake.apply_count("u-alpha", "t-06"), 1);
    let book_row = pending_writes(dir.path())
        .unwrap()
        .into_iter()
        .find(|row| row.task_uid == book.uid.as_str())
        .unwrap();
    assert_eq!(book_row.state, WriteState::NeedsReconciliation);
    assert_eq!(book_row.earliest_send_ms, book_earliest);
    assert!(book_row.last_synced_ms >= book_earliest + 60_000);
}

#[test]
fn description_edit_sends_only_id_and_description_preserves_line_breaks_clears_and_concurrent_edit()
{
    use cadet_core::revision;
    use cadet_sources::todoist::writes::pending_writes;

    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTodoist::start(TOKEN, "u-alpha"));
    fake.set_full("c1", rich_todoist_snapshot());
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    let desc_adapters = fake.adapters_description_writable();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &desc_adapters, &|_| {}).unwrap();

    let rich_before = fake.raw_item("u-alpha", "t-rich").unwrap();
    let task = SqliteIndex::open(&reg.index_path())
        .unwrap()
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.title == "Rich scheduled task")
        .unwrap();
    let rev = revision(&task);
    let backend = open_todoist_backend(&reg, "p-A", &desc_adapters);

    let multiline = "\r\nLine 1  \r\n\n  indented café\nlast line\n";
    let mut edited = task.clone();
    edited.body = multiline.into();
    let mut set_body = std::collections::BTreeSet::new();
    set_body.insert("body".to_string());
    let rev_after = backend
        .put(
            edited,
            Some(rev),
            PutOptions {
                set: set_body.clone(),
                expected_body: Some(task.body.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let cmds = fake.take_write_commands();
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].command_type, "item_update");
    let mut keys: Vec<&str> = cmds[0]
        .args
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["description", "id"]);
    assert_eq!(cmds[0].args["description"], multiline);

    let rich_after = fake.raw_item("u-alpha", "t-rich").unwrap();
    assert_eq!(rich_after["description"], multiline);
    for untouched in [
        "content",
        "priority",
        "labels",
        "due",
        "deadline",
        "duration",
        "parent_id",
        "section_id",
        "responsible_uid",
        "comments",
        "x_unknown_provider_meta",
    ] {
        assert_eq!(rich_after[untouched], rich_before[untouched], "{untouched}");
    }
    assert!(pending_writes(dir.path()).unwrap().is_empty());
    assert_no_outbox_changes(dir.path());

    fake.advance_clock(1_000);
    let fake_for_hook = Arc::clone(&fake);
    let race_adapters = fake.adapters_description_writable_with(
        0,
        Some(Arc::new(move || {
            fake_for_hook.advance_clock(500);
            fake_for_hook.set_item_content("u-alpha", "t-rich", "Concurrent title");
        })),
    );
    let race_backend = open_todoist_backend(&reg, "p-A", &race_adapters);
    let latest = race_backend.get(task.uid.clone()).unwrap().unwrap();
    let mut clearing = latest.clone();
    clearing.body = String::new();
    let rev_cleared = race_backend
        .put(
            clearing,
            Some(rev_after),
            PutOptions {
                set: set_body,
                expected_body: Some(latest.body.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let clear_cmds = fake.take_write_commands();
    assert_eq!(clear_cmds.len(), 1);
    assert_eq!(clear_cmds[0].args["description"], "");
    let rich_cleared = fake.raw_item("u-alpha", "t-rich").unwrap();
    assert_eq!(rich_cleared["description"], "");
    assert_eq!(rich_cleared["content"], "Concurrent title");
    assert_eq!(rich_cleared["comments"], rich_before["comments"]);
    assert_eq!(rich_cleared["due"], rich_before["due"]);
    assert!(!rev_cleared.as_str().is_empty());

    let mut ws1 = race_backend.get(task.uid.clone()).unwrap().unwrap();
    ws1.body = "Line 1\n".into();
    let ws_rev = race_backend
        .put(
            ws1,
            Some(rev_cleared),
            PutOptions {
                set: std::collections::BTreeSet::from(["body".to_string()]),
                expected_body: Some(String::new()),
                ..Default::default()
            },
        )
        .unwrap();
    let mut ws2 = race_backend.get(task.uid.clone()).unwrap().unwrap();
    ws2.body = "Line 1\r\n".into();
    race_backend
        .put(
            ws2,
            Some(ws_rev.clone()),
            PutOptions {
                set: std::collections::BTreeSet::from(["body".to_string()]),
                expected_body: Some("Line 1\n".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let cached_ws = SqliteIndex::open(&reg.index_path())
        .unwrap()
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|t| t.uid == task.uid)
        .unwrap();
    assert_eq!(cached_ws.body, "Line 1\r\n");

    fake.set_item_content("u-alpha", "t-rich", "Concurrent title  ");
    let mut ws3 = cached_ws;
    ws3.body = "Line 2".into();
    race_backend
        .put(
            ws3,
            Some(ws_rev),
            PutOptions {
                set: std::collections::BTreeSet::from(["body".to_string()]),
                expected_body: Some("Line 1\r\n".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        fake.raw_item("u-alpha", "t-rich").unwrap()["description"],
        "Line 2"
    );
}

#[test]
fn description_capabilities_stale_rejection_and_mixed_edit_refusal() {
    use cadet_core::revision;

    let home = Home::started();
    let reg = home.reg();
    let task = home
        .tasks("p-A")
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let rev = revision(&task);
    let body_set = std::collections::BTreeSet::from(["body".to_string()]);
    let title_set = std::collections::BTreeSet::from(["title".to_string()]);
    let mixed_set = std::collections::BTreeSet::from(["title".to_string(), "body".to_string()]);

    let project = reg.source_project("todo", "p-A").unwrap();
    home.fake.take_asked();
    for adapters in [home.fake.adapters(), home.fake.adapters_writable()] {
        let err = require_project_capability_with_adapters(
            &reg,
            &project,
            Capability::EditDescription,
            &adapters,
        )
        .unwrap_err();
        assert!(matches!(err, SourceError::Unsupported(_)), "{err:?}");
        assert!(home.fake.take_asked().is_empty());
        let backend = open_todoist_backend(&reg, "p-A", &adapters);
        home.fake.take_asked();
        let mut edit = task.clone();
        edit.body = "Blocked".into();
        let err = backend
            .put(
                edit,
                Some(rev.clone()),
                PutOptions {
                    set: body_set.clone(),
                    expected_body: Some(task.body.clone()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, BackendError::Unsupported { .. }), "{err:?}");
    }
    assert!(home.fake.take_asked().is_empty());
    assert!(home.fake.take_write_commands().is_empty());

    let desc_adapters = home.fake.adapters_description_writable();
    home.refresh_with(&desc_adapters).unwrap();
    let desc_backend = open_todoist_backend(&reg, "p-A", &desc_adapters);
    assert!(
        desc_backend
            .capabilities()
            .supports(Capability::EditDescription)
    );
    assert!(!desc_backend.capabilities().supports(Capability::EditTitle));
    assert!(!desc_backend.capabilities().supports(Capability::Edit));
    assert!(desc_backend.exact_body());
    home.fake.take_asked();
    let mut title_edit = task.clone();
    title_edit.title = "Blocked title".into();
    let err = desc_backend
        .put(
            title_edit,
            Some(rev.clone()),
            PutOptions {
                set: title_set,
                expected_title: Some(task.title.clone()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::Unsupported { .. }), "{err:?}");
    let mut inferred_title = task.clone();
    inferred_title.title = "Blocked inferred title".into();
    let err = desc_backend
        .put(inferred_title, Some(rev.clone()), PutOptions::default())
        .unwrap_err();
    assert!(matches!(err, BackendError::Unsupported { .. }), "{err:?}");
    assert!(home.fake.take_write_commands().is_empty());

    let both_adapters = home.fake.adapters_title_and_description_writable();
    home.refresh_with(&both_adapters).unwrap();
    let both_backend = open_todoist_backend(&reg, "p-A", &both_adapters);
    let mut mixed = task.clone();
    mixed.title = "Mixed title".into();
    mixed.body = "Mixed body".into();
    for opts in [
        PutOptions {
            set: mixed_set,
            expected_title: Some(task.title.clone()),
            expected_body: Some(task.body.clone()),
            ..Default::default()
        },
        PutOptions::default(),
    ] {
        let err = both_backend
            .put(mixed.clone(), Some(rev.clone()), opts)
            .unwrap_err();
        assert!(matches!(err, BackendError::Unsupported { .. }), "{err:?}");
    }
    assert!(home.fake.take_write_commands().is_empty());
    let raw = home.fake.raw_item("u-alpha", "t-04").unwrap();
    assert_eq!(raw["content"], "Pay rent");
    assert_eq!(raw["description"], "");

    home.fake.advance_clock(1_000);
    home.fake
        .set_item_description("u-alpha", "t-04", "Remote description");
    let mut stale = task.clone();
    stale.body = "Stale description".into();
    let err = both_backend
        .put(
            stale,
            Some(rev),
            PutOptions {
                set: body_set,
                expected_body: Some(task.body.clone()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::RevisionMismatch), "{err:?}");
    assert!(home.fake.take_write_commands().is_empty());
    assert_eq!(
        home.fake.raw_item("u-alpha", "t-04").unwrap()["description"],
        "Remote description"
    );
}

#[test]
fn description_lost_reply_rebind_and_legacy_title_journal_stay_recoverable() {
    use cadet_core::revision;
    use cadet_sources::todoist::writes::{WriteField, WriteState, pending_writes};

    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.also_answer_for("synthetic-beta-token", "u-beta");
    fake.set_user_full(
        "u-alpha",
        "a1",
        json!({
            "projects": [project("p-A", "Home")],
            "items": [item("t-01", "p-A", "Shared task"), item("t-02", "p-A", "Title journal task")],
        }),
    );
    fake.set_user_full(
        "u-beta",
        "b1",
        json!({
            "projects": [project("p-A", "Home")],
            "items": [item("t-01", "p-A", "Shared task")],
        }),
    );
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    let desc_adapters = fake.adapters_description_writable();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &desc_adapters, &|_| {}).unwrap();

    let tasks = SqliteIndex::open(&reg.index_path())
        .unwrap()
        .list_cached_tasks("todo/p-A")
        .unwrap();
    let shared = tasks
        .iter()
        .find(|t| t.title == "Shared task")
        .unwrap()
        .clone();
    let title_task = tasks
        .iter()
        .find(|t| t.title == "Title journal task")
        .unwrap()
        .clone();
    let shared_rev = revision(&shared);
    let backend = open_todoist_backend(&reg, "p-A", &desc_adapters);
    let body_set = std::collections::BTreeSet::from(["body".to_string()]);
    let title_set = std::collections::BTreeSet::from(["title".to_string()]);

    fake.lose_next_write_reply(false, false);
    let mut desc_edit = shared.clone();
    desc_edit.body = "Retry\r\ndescription".into();
    assert!(matches!(
        backend.put(
            desc_edit.clone(),
            Some(shared_rev.clone()),
            PutOptions {
                set: body_set.clone(),
                expected_body: Some(shared.body.clone()),
                ..Default::default()
            }
        ),
        Err(BackendError::WriteUncertain(_))
    ));
    let first = fake.take_write_commands();
    assert_eq!(first.len(), 1);
    assert_eq!(pending_writes(dir.path()).unwrap().len(), 1);
    assert_eq!(
        pending_writes(dir.path()).unwrap()[0].field,
        WriteField::Description
    );

    fake.answer_as("u-beta");
    let err = backend
        .put(
            desc_edit.clone(),
            Some(shared_rev.clone()),
            PutOptions {
                set: body_set.clone(),
                expected_body: Some(shared.body.clone()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::Refused(_)), "{err:?}");
    assert!(fake.take_write_commands().is_empty());
    assert_eq!(fake.raw_item("u-beta", "t-01").unwrap()["description"], "");

    fake.answer_as("u-alpha");
    let restarted = open_todoist_backend(&reg, "p-A", &fake.adapters_description_writable());
    restarted
        .put(
            desc_edit,
            Some(shared_rev),
            PutOptions {
                set: body_set.clone(),
                expected_body: Some(shared.body.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let retry = fake.take_write_commands();
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].uuid, first[0].uuid);
    assert_eq!(retry[0].raw_body, first[0].raw_body);
    assert_eq!(fake.apply_count("u-alpha", "t-01"), 1);
    assert!(pending_writes(dir.path()).unwrap().is_empty());

    let binding_key = backend.store_id().unwrap().unwrap();
    let legacy_uuid = "33333333-4444-4555-8666-777777777777";
    let legacy_cmd = serde_json::to_string(&json!([{
        "type": "item_update",
        "uuid": legacy_uuid,
        "args": {"id": "t-02", "content": "Recovered title"}
    }]))
    .unwrap();
    let db_path = dir.path().join("todoist").join("writes.sqlite3");
    let title_rev = revision(&title_task);
    let legacy_conn = rusqlite::Connection::open(&db_path).unwrap();
    legacy_conn.execute_batch("DROP TABLE pending_writes; CREATE TABLE pending_writes (binding_key TEXT NOT NULL, task_uid TEXT NOT NULL, account_id TEXT NOT NULL, source TEXT NOT NULL, project_id TEXT NOT NULL, provider_task_id TEXT NOT NULL, uuid TEXT NOT NULL UNIQUE, base_title TEXT NOT NULL, base_revision TEXT NOT NULL, target_title TEXT NOT NULL, command_json TEXT NOT NULL, earliest_send_ms INTEGER NOT NULL, last_synced_ms INTEGER NOT NULL, state TEXT NOT NULL, reason TEXT, observed_title TEXT, observed_revision TEXT, PRIMARY KEY (binding_key, task_uid)) STRICT;").unwrap();
    legacy_conn
        .execute(
            "INSERT INTO pending_writes VALUES (?1,?2,'u-alpha','todo','p-A','t-02',?3,'Title journal task',?4,'Recovered title',?5,?6,?6,'uncertain','lost',NULL,NULL)",
            rusqlite::params![binding_key, title_task.uid.as_str(), legacy_uuid, title_rev.as_str(), legacy_cmd, NOW_MS],
        )
        .unwrap();
    drop(legacy_conn);

    let both_backend =
        open_todoist_backend(&reg, "p-A", &fake.adapters_title_and_description_writable());
    let mut blocked_desc = title_task.clone();
    blocked_desc.body = "Blocked by pending title".into();
    assert!(matches!(
        both_backend.put(
            blocked_desc,
            Some(title_rev.clone()),
            PutOptions {
                set: body_set,
                expected_body: Some(title_task.body.clone()),
                ..Default::default()
            }
        ),
        Err(BackendError::WriteUncertain(_))
    ));
    assert!(fake.take_write_commands().is_empty());
    let rows = pending_writes(dir.path()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].field, WriteField::Title);
    assert_eq!(rows[0].state, WriteState::Uncertain);

    let title_only_backend = open_todoist_backend(&reg, "p-A", &fake.adapters_writable());
    let mut desc_on_title_only = title_task.clone();
    desc_on_title_only.body = "Blocked on title-only".into();
    assert!(matches!(
        title_only_backend.put(
            desc_on_title_only,
            Some(title_rev.clone()),
            PutOptions::default(),
        ),
        Err(BackendError::Unsupported { .. })
    ));
    let mut mixed_default = title_task.clone();
    mixed_default.title = "Mixed pending title".into();
    mixed_default.body = "Mixed pending body".into();
    assert!(matches!(
        both_backend.put(
            mixed_default,
            Some(title_rev.clone()),
            PutOptions::default()
        ),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(fake.take_write_commands().is_empty());
    let rows = pending_writes(dir.path()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].field, WriteField::Title);
    assert_eq!(rows[0].state, WriteState::Uncertain);

    let mut recover_title = title_task.clone();
    recover_title.title = "Recovered title".into();
    both_backend
        .put(
            recover_title,
            Some(title_rev),
            PutOptions {
                set: title_set,
                expected_title: Some(title_task.title.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let recovered_cmds = fake.take_write_commands();
    assert_eq!(recovered_cmds.len(), 1);
    assert_eq!(recovered_cmds[0].uuid, legacy_uuid);
    assert_eq!(recovered_cmds[0].command_type, "item_update");
    assert_eq!(
        recovered_cmds[0].args,
        json!({"id": "t-02", "content": "Recovered title"})
    );
    assert_eq!(
        fake.raw_item("u-alpha", "t-02").unwrap()["content"],
        "Recovered title"
    );
    assert!(pending_writes(dir.path()).unwrap().is_empty());
}

#[test]
fn same_field_normalized_stale_edit_and_journal_error_fail_closed() {
    use cadet_core::revision;

    let home = Home::started();
    let reg = home.reg();
    let both_adapters = home.fake.adapters_title_and_description_writable();
    home.refresh_with(&both_adapters).unwrap();
    let backend = open_todoist_backend(&reg, "p-A", &both_adapters);
    let task = home
        .tasks("p-A")
        .into_iter()
        .find(|t| t.title == "Pay rent")
        .unwrap();
    let body_set = std::collections::BTreeSet::from(["body".to_string()]);
    let title_set = std::collections::BTreeSet::from(["title".to_string()]);

    let mut missing_expected = task.clone();
    missing_expected.body = "Blocked".into();
    let missing_err = backend
        .put(
            missing_expected,
            Some(revision(&task)),
            PutOptions {
                set: body_set.clone(),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(
        matches!(missing_err, BackendError::Unsupported { .. }),
        "{missing_err:?}"
    );
    assert!(home.fake.take_write_commands().is_empty());

    let mut initial = task.clone();
    initial.body = "a".into();
    let rev_a = backend
        .put(
            initial,
            Some(revision(&task)),
            PutOptions {
                set: body_set.clone(),
                expected_body: Some(task.body.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    home.fake.take_write_commands();

    home.fake.set_item_description("u-alpha", "t-04", "a  ");
    let mut stale_ws = task.clone();
    stale_ws.body = "b".into();
    let inferred_err = backend.put(stale_ws.clone(), Some(rev_a.clone()), PutOptions::default());
    assert!(
        matches!(inferred_err, Err(BackendError::Unsupported { .. })),
        "expected Unsupported for inferred description without expected_body, got {inferred_err:?}"
    );
    assert!(home.fake.take_write_commands().is_empty());
    assert_eq!(
        home.fake.raw_item("u-alpha", "t-04").unwrap()["description"],
        "a  "
    );
    let ws_err = backend.put(
        stale_ws,
        Some(rev_a),
        PutOptions {
            set: body_set.clone(),
            expected_body: Some("a".into()),
            ..Default::default()
        },
    );
    assert!(
        matches!(ws_err, Err(BackendError::RevisionMismatch)),
        "expected RevisionMismatch for trailing-space stale description, got {ws_err:?}"
    );
    assert!(home.fake.take_write_commands().is_empty());
    assert_eq!(
        home.fake.raw_item("u-alpha", "t-04").unwrap()["description"],
        "a  "
    );

    let latest_lf_src = backend.get(task.uid.clone()).unwrap().unwrap();
    let mut set_lf = latest_lf_src.clone();
    set_lf.body = "Line 1\n".into();
    let rev_lf = backend
        .put(
            set_lf,
            Some(revision(&latest_lf_src)),
            PutOptions {
                set: body_set.clone(),
                expected_body: Some(latest_lf_src.body.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    home.fake.take_write_commands();

    home.fake
        .set_item_description("u-alpha", "t-04", "Line 1\r\n");
    let mut stale_crlf = latest_lf_src.clone();
    stale_crlf.body = "Line 2".into();
    let crlf_err = backend.put(
        stale_crlf,
        Some(rev_lf),
        PutOptions {
            set: body_set.clone(),
            expected_body: Some("Line 1\n".into()),
            ..Default::default()
        },
    );
    assert!(
        matches!(crlf_err, Err(BackendError::RevisionMismatch)),
        "expected RevisionMismatch for LF->CRLF stale description, got {crlf_err:?}"
    );
    assert!(home.fake.take_write_commands().is_empty());
    assert_eq!(
        home.fake.raw_item("u-alpha", "t-04").unwrap()["description"],
        "Line 1\r\n"
    );

    let latest_title_src = backend.get(task.uid.clone()).unwrap().unwrap();
    let title_rev = revision(&latest_title_src);
    home.fake.set_item_content("u-alpha", "t-04", "Pay rent  ");
    let mut stale_title = latest_title_src.clone();
    stale_title.title = "Renamed".into();
    let title_err = backend.put(
        stale_title,
        Some(title_rev),
        PutOptions {
            set: title_set,
            expected_title: Some("Pay rent".into()),
            ..Default::default()
        },
    );
    assert!(
        matches!(title_err, Err(BackendError::RevisionMismatch)),
        "expected RevisionMismatch for trailing-space stale title, got {title_err:?}"
    );
    assert!(home.fake.take_write_commands().is_empty());
    assert_eq!(
        home.fake.raw_item("u-alpha", "t-04").unwrap()["content"],
        "Pay rent  "
    );

    let replay_src = backend.get(task.uid.clone()).unwrap().unwrap();
    let replay_rev = revision(&replay_src);
    home.fake.lose_next_write_reply(false, false);
    let mut replay_edit = replay_src.clone();
    replay_edit.body = "Replay guarded".into();
    assert!(matches!(
        backend.put(
            replay_edit.clone(),
            Some(replay_rev.clone()),
            PutOptions {
                set: body_set.clone(),
                expected_body: Some(replay_src.body.clone()),
                ..Default::default()
            }
        ),
        Err(BackendError::WriteUncertain(_))
    ));
    let first_replay = home.fake.take_write_commands();
    assert_eq!(first_replay.len(), 1);
    let replay_no_expected = backend.put(
        replay_edit.clone(),
        Some(replay_rev.clone()),
        PutOptions::default(),
    );
    assert!(
        matches!(replay_no_expected, Err(BackendError::Unsupported { .. })),
        "{replay_no_expected:?}"
    );
    assert!(home.fake.take_write_commands().is_empty());
    assert_eq!(
        cadet_sources::todoist::writes::pending_writes(&reg.root).unwrap()[0].state,
        cadet_sources::todoist::writes::WriteState::Uncertain
    );
    backend
        .put(
            replay_edit,
            Some(replay_rev),
            PutOptions {
                set: body_set,
                expected_body: Some(replay_src.body),
                ..Default::default()
            },
        )
        .unwrap();
    let retried_replay = home.fake.take_write_commands();
    assert_eq!(retried_replay.len(), 1);
    assert_eq!(retried_replay[0].uuid, first_replay[0].uuid);

    let err_dir = tempfile::tempdir().unwrap();
    save(err_dir.path(), &home.fake, "todo", "u-alpha");
    let err_reg = Registry::load_from(err_dir.path().to_path_buf()).unwrap();
    std::fs::write(err_dir.path().join("todoist"), b"not a directory").unwrap();
    let err_backend = open_todoist_backend(&err_reg, "p-A", &both_adapters);
    let journal_err = err_backend.has_pending_write(task.uid.clone());
    assert!(
        matches!(journal_err, Err(BackendError::Io(ref msg)) if msg.contains("writes.sqlite3")),
        "expected Io error naming writes.sqlite3, got {journal_err:?}"
    );
    let list_err = cadet_sources::todoist::writes::pending_writes(err_dir.path());
    assert!(
        matches!(list_err, Err(BackendError::Io(ref msg)) if msg.contains("writes.sqlite3")),
        "expected Io error naming writes.sqlite3, got {list_err:?}"
    );
}

const PROVIDER_PRIORITIES: [(&str, u8); 4] = [("p4", 1), ("p3", 2), ("p2", 3), ("p1", 4)];

fn priority_edit(task: &Task, priority: &str) -> (Task, PutOptions) {
    let mut edited = task.clone();
    edited.priority = Priority::from(priority.to_string());
    let options = PutOptions {
        set: BTreeSet::from(["priority".to_string()]),
        expected_priority: Some(task.priority.clone()),
        ..Default::default()
    };
    (edited, options)
}

fn put_priority(
    backend: &dyn cadet_sources::SourceBackend,
    task: &Task,
    priority: &str,
) -> Result<cadet_core::Revision, BackendError> {
    let (edited, options) = priority_edit(task, priority);
    backend.put(edited, Some(revision(task)), options)
}

fn cached_task(reg: &Registry, title: &str) -> Task {
    SqliteIndex::open(&reg.index_path())
        .unwrap()
        .list_cached_tasks("todo/p-A")
        .unwrap()
        .into_iter()
        .find(|task| task.title == title)
        .unwrap()
}

#[test]
fn every_priority_is_sent_as_its_provider_number_alone_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.set_full("c1", rich_todoist_snapshot());
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    let adapters = fake.adapters_with_fields(0, &[WriteField::Priority], None);
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &adapters, &|_| {}).unwrap();
    let backend = open_todoist_backend(&reg, "p-A", &adapters);
    let before = fake.raw_item("u-alpha", "t-rich").unwrap();

    for (name, number) in PROVIDER_PRIORITIES {
        fake.advance_clock(1_000);
        let task = cached_task(&reg, "Rich scheduled task");
        let written = put_priority(&*backend, &task, name).unwrap();

        let sent = fake.take_write_commands();
        assert_eq!(sent.len(), 1, "{name}");
        assert_eq!(sent[0].command_type, "item_update");
        assert_eq!(sent[0].args, json!({"id": "t-rich", "priority": number}));
        let after = fake.raw_item("u-alpha", "t-rich").unwrap();
        let expected = with(
            before.clone(),
            json!({"priority": number, "updated_at": after["updated_at"]}),
        );
        assert_eq!(after, expected, "{name}");
        let shown = cached_task(&reg, "Rich scheduled task");
        assert_eq!(shown.priority.as_str(), name);
        assert_eq!(revision(&shown), written);
        assert!(pending_writes(dir.path()).unwrap().is_empty());
    }
    assert_no_outbox_changes(dir.path());
}

#[test]
fn a_priority_write_keeps_what_others_changed_after_the_preflight() {
    let home = Home::started();
    let fake = Arc::new(home.fake);
    let remote = Arc::clone(&fake);
    let adapters = fake.adapters_with_fields(
        0,
        &[WriteField::Priority],
        once(move || {
            remote.set_item_content("u-alpha", "t-04", "Pay rent  ");
            remote.set_item_description("u-alpha", "t-04", "Line 1\r\n");
        }),
    );
    let reg = Registry::load_from(home.dir.path().to_path_buf()).unwrap();
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &adapters, &|_| {}).unwrap();
    let task = cached_task(&reg, "Pay rent");
    put_priority(&*open_todoist_backend(&reg, "p-A", &adapters), &task, "p1").unwrap();

    let after = fake.raw_item("u-alpha", "t-04").unwrap();
    assert_eq!(after["priority"], 4);
    assert_eq!(after["content"], "Pay rent  ");
    assert_eq!(after["description"], "Line 1\r\n");
}

#[test]
fn a_priority_write_without_the_capability_asks_todoist_nothing() {
    let home = Home::started();
    let reg = home.reg();
    let task = cached_task(&reg, "Pay rent");
    let project = reg.source_project("todo", "p-A").unwrap();
    for adapters in [
        home.fake.adapters(),
        home.fake.adapters_writable(),
        home.fake.adapters_description_writable(),
        home.fake.adapters_title_and_description_writable(),
    ] {
        home.refresh_with(&adapters).unwrap();
        let backend = open_todoist_backend(&reg, "p-A", &adapters);
        home.fake.take_asked();
        let refused = require_project_capability_with_adapters(
            &reg,
            &project,
            Capability::EditPriority,
            &adapters,
        );
        assert!(matches!(refused, Err(SourceError::Unsupported(_))));
        let refused = put_priority(&*backend, &task, "p1");
        assert!(
            matches!(refused, Err(BackendError::Unsupported { .. })),
            "{refused:?}"
        );
        assert!(home.fake.take_asked().is_empty());
    }
    assert!(home.fake.take_write_commands().is_empty());
}

#[test]
fn a_mixed_invalid_or_stale_priority_edit_changes_nothing() {
    let home = Home::started();
    let reg = home.reg();
    let all = home.fake.adapters_with_fields(0, &WriteField::ALL, None);
    home.refresh_with(&all).unwrap();
    let backend = open_todoist_backend(&reg, "p-A", &all);
    let task = cached_task(&reg, "Pay rent");
    let before = home.fake.raw_item("u-alpha", "t-04").unwrap();
    let rev = Some(revision(&task));

    let (edited, options) = priority_edit(&task, "p1");
    let with_title = Task {
        title: "Mixed".into(),
        ..edited.clone()
    };
    let with_tags = Task {
        tags: vec!["mixed".into()],
        ..edited.clone()
    };
    let named = |more: &str| PutOptions {
        set: BTreeSet::from(["priority".to_string(), more.to_string()]),
        expected_title: Some(task.title.clone()),
        ..options.clone()
    };
    for (edit, options) in [
        (with_title.clone(), named("title")),
        (with_title.clone(), options.clone()),
        (with_title, PutOptions::default()),
        (with_tags.clone(), named("tags")),
        (with_tags, PutOptions::default()),
        (
            edited.clone(),
            PutOptions {
                expected_priority: None,
                ..options.clone()
            },
        ),
    ] {
        let refused = backend.put(edit, rev.clone(), options);
        assert!(
            matches!(refused, Err(BackendError::Unsupported { .. })),
            "{refused:?}"
        );
    }

    for invalid in ["P1", "p0", "p5", "4", "high", ""] {
        let refused = put_priority(&*backend, &task, invalid);
        assert!(
            matches!(refused, Err(BackendError::Refused(_))),
            "{invalid}: {refused:?}"
        );
    }

    home.fake.advance_clock(1_000);
    home.fake.set_item_priority("u-alpha", "t-04", 3);
    assert!(matches!(
        backend.put(edited, rev, options),
        Err(BackendError::RevisionMismatch)
    ));
    assert!(home.fake.take_write_commands().is_empty());
    assert!(pending_writes(home.dir.path()).unwrap().is_empty());
    let after = home.fake.raw_item("u-alpha", "t-04").unwrap();
    assert_eq!(
        after,
        with(
            before,
            json!({"priority": 3, "updated_at": after["updated_at"]})
        )
    );
}

#[test]
fn a_priority_todoist_reports_outside_its_range_is_not_written_over() {
    let home = Home::started();
    let adapters = home
        .fake
        .adapters_with_fields(0, &[WriteField::Priority], None);
    home.fake.set_item_priority("u-alpha", "t-04", 7);
    home.refresh_with(&adapters).unwrap();
    let reg = home.reg();
    let task = cached_task(&reg, "Pay rent");
    let backend = open_todoist_backend(&reg, "p-A", &adapters);
    for name in ["p1", "p4"] {
        let refused = put_priority(&*backend, &task, name);
        assert!(
            matches!(&refused, Err(BackendError::Refused(reason)) if reason.contains("priority 7")),
            "{refused:?}"
        );
    }
    assert!(home.fake.take_write_commands().is_empty());
}

#[test]
fn a_priority_command_todoist_rejects_is_forgotten() {
    let home = Home::started();
    let adapters = home
        .fake
        .adapters_with_fields(0, &[WriteField::Priority], None);
    home.refresh_with(&adapters).unwrap();
    let reg = home.reg();
    let task = cached_task(&reg, "Pay rent");
    home.fake
        .fail_next_write_status(json!({"error": "Forbidden", "error_code": 32, "http_code": 403}));
    let refused = put_priority(&*open_todoist_backend(&reg, "p-A", &adapters), &task, "p1");
    assert!(
        matches!(&refused, Err(BackendError::Refused(reason)) if reason.contains("priority edit")),
        "{refused:?}"
    );
    assert!(pending_writes(home.dir.path()).unwrap().is_empty());
}

#[test]
fn a_lost_priority_reply_is_repeated_with_the_same_bytes_only_for_the_same_account() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    for (user, token) in [("u-alpha", "a1"), ("u-beta", "b1")] {
        fake.set_user_full(
            user,
            token,
            json!({
                "projects": [project("p-A", "Home")],
                "items": [item("t-01", "p-A", "Shared task")],
            }),
        );
    }
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    let adapters = || fake.adapters_with_fields(0, &[WriteField::Priority], None);
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &adapters(), &|_| {}).unwrap();
    let task = cached_task(&reg, "Shared task");

    fake.lose_next_write_reply(false, false);
    let lost = put_priority(
        &*open_todoist_backend(&reg, "p-A", &adapters()),
        &task,
        "p1",
    );
    assert!(
        matches!(lost, Err(BackendError::WriteUncertain(_))),
        "{lost:?}"
    );
    let first = fake.take_write_commands();
    let kept = pending_writes(dir.path()).unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].field, WriteField::Priority);
    assert_eq!(
        (kept[0].base_value.as_str(), kept[0].target_value.as_str()),
        ("p4", "p1")
    );

    let restarted = open_todoist_backend(&reg, "p-A", &adapters());
    fake.answer_as("u-beta");
    let rebound = put_priority(&*restarted, &task, "p1");
    assert!(
        matches!(rebound, Err(BackendError::Refused(_))),
        "{rebound:?}"
    );
    assert!(fake.take_write_commands().is_empty());

    fake.answer_as("u-alpha");
    put_priority(&*restarted, &task, "p1").unwrap();
    let second = fake.take_write_commands();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].raw_body, first[0].raw_body);
    assert_eq!(fake.apply_count("u-alpha", "t-01"), 1);
    assert_eq!(fake.raw_item("u-beta", "t-01").unwrap()["priority"], 1);
    assert!(pending_writes(dir.path()).unwrap().is_empty());
}

#[test]
fn a_priority_that_changed_after_a_lost_reply_is_never_written_over() {
    for (applied, remote) in [(true, None), (false, Some(2))] {
        let home = Home::started();
        let adapters = home
            .fake
            .adapters_with_fields(0, &[WriteField::Priority], None);
        home.refresh_with(&adapters).unwrap();
        let reg = home.reg();
        let task = cached_task(&reg, "Pay rent");
        let backend = open_todoist_backend(&reg, "p-A", &adapters);
        home.fake.lose_next_write_reply(applied, false);
        put_priority(&*backend, &task, "p1").unwrap_err();
        home.fake.take_write_commands();
        home.fake.advance_clock(1_000);
        if let Some(number) = remote {
            home.fake.set_item_priority("u-alpha", "t-04", number);
        }

        let blocked = put_priority(&*backend, &task, "p1");
        assert!(
            matches!(blocked, Err(BackendError::WriteUncertain(_))),
            "{blocked:?}"
        );
        assert!(home.fake.take_write_commands().is_empty());
        let kept = pending_writes(home.dir.path()).unwrap();
        assert_eq!(kept[0].state, WriteState::NeedsReconciliation);
        let shown = if applied { "p1" } else { "p3" };
        assert_eq!(kept[0].observed_value.as_deref(), Some(shown));
    }
}

#[test]
fn a_pending_edit_survives_an_edit_of_another_field_and_can_still_be_repeated() {
    let edit = |task: &Task, field: WriteField| {
        let mut edited = task.clone();
        let mut options = PutOptions::default();
        match field {
            WriteField::Title => {
                edited.title = "Pending title".into();
                options.expected_title = Some(task.title.clone());
                options.set.insert("title".into());
            }
            WriteField::Description => {
                edited.body = "Pending\r\nbody".into();
                options.expected_body = Some(task.body.clone());
                options.set.insert("body".into());
            }
            WriteField::Priority => return priority_edit(task, "p2"),
            WriteField::Labels => return tags_edit(task, &["pending"]),
        }
        (edited, options)
    };
    for (pending, other) in [
        (WriteField::Title, WriteField::Priority),
        (WriteField::Description, WriteField::Priority),
        (WriteField::Priority, WriteField::Title),
        (WriteField::Priority, WriteField::Description),
        (WriteField::Title, WriteField::Labels),
        (WriteField::Description, WriteField::Labels),
        (WriteField::Priority, WriteField::Labels),
        (WriteField::Labels, WriteField::Title),
        (WriteField::Labels, WriteField::Priority),
    ] {
        let home = Home::started();
        let adapters = || home.fake.adapters_with_fields(0, &WriteField::ALL, None);
        home.refresh_with(&adapters()).unwrap();
        let reg = home.reg();
        let task = cached_task(&reg, "Pay rent");
        let rev = Some(revision(&task));
        let put = |field| {
            let (edited, options) = edit(&task, field);
            open_todoist_backend(&reg, "p-A", &adapters()).put(edited, rev.clone(), options)
        };
        home.fake.lose_next_write_reply(false, false);
        put(pending).unwrap_err();
        let first = home.fake.take_write_commands();
        let kept = pending_writes(home.dir.path()).unwrap();

        let blocked = put(other);
        assert!(
            matches!(blocked, Err(BackendError::WriteUncertain(_))),
            "{pending:?}: {blocked:?}"
        );
        assert!(home.fake.take_write_commands().is_empty());
        assert_eq!(pending_writes(home.dir.path()).unwrap(), kept);

        put(pending).unwrap();
        let second = home.fake.take_write_commands();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].raw_body, first[0].raw_body, "{pending:?}");
        assert!(pending_writes(home.dir.path()).unwrap().is_empty());
    }
}

#[test]
fn a_pending_edit_that_needs_a_decision_keeps_its_own_field_when_another_is_edited() {
    let home = Home::started();
    let adapters = || home.fake.adapters_with_fields(0, &WriteField::ALL, None);
    home.refresh_with(&adapters()).unwrap();
    let reg = home.reg();
    let task = cached_task(&reg, "Pay rent");
    home.fake.lose_next_write_reply(false, false);
    put_priority(
        &*open_todoist_backend(&reg, "p-A", &adapters()),
        &task,
        "p1",
    )
    .unwrap_err();
    home.fake.advance_clock(1_000);
    home.fake.set_item_priority("u-alpha", "t-04", 3);
    put_priority(
        &*open_todoist_backend(&reg, "p-A", &adapters()),
        &task,
        "p1",
    )
    .unwrap_err();
    let decided = pending_writes(home.dir.path()).unwrap();
    assert_eq!(decided[0].state, WriteState::NeedsReconciliation);
    home.fake.take_write_commands();

    let live = cached_task(&reg, "Pay rent");
    let retitled = Task {
        title: "Another field".into(),
        ..live.clone()
    };
    let blocked = open_todoist_backend(&reg, "p-A", &adapters()).put(
        retitled,
        Some(revision(&live)),
        PutOptions {
            set: BTreeSet::from(["title".to_string()]),
            expected_title: Some(live.title.clone()),
            ..Default::default()
        },
    );
    assert!(
        matches!(blocked, Err(BackendError::WriteUncertain(_))),
        "{blocked:?}"
    );
    assert!(home.fake.take_write_commands().is_empty());

    let kept = pending_writes(home.dir.path()).unwrap();
    assert_eq!(kept[0].field, WriteField::Priority);
    assert_eq!(kept[0].command_json, decided[0].command_json);
    assert_eq!(kept[0].target_value, "p1");
    assert_eq!(kept[0].observed_value.as_deref(), Some("p2"));
}

fn tags_edit(task: &Task, tags: &[&str]) -> (Task, PutOptions) {
    let mut edited = task.clone();
    edited.tags = tags.iter().map(|tag| tag.to_string()).collect();
    let options = PutOptions {
        set: BTreeSet::from(["tags".to_string()]),
        expected_tags: Some(task.tags.clone()),
        ..Default::default()
    };
    (edited, options)
}

struct LabelHome {
    home: Home,
    reg: Registry,
}

impl LabelHome {
    fn with_labels(labels: &[&str]) -> Self {
        let home = Home::started();
        home.fake.set_item_labels("u-alpha", "t-04", labels);
        let label_home = Self {
            reg: home.reg(),
            home,
        };
        label_home
            .home
            .refresh_with(&label_home.adapters())
            .unwrap();
        label_home
    }

    fn adapters(&self) -> AdapterRegistry {
        self.home
            .fake
            .adapters_with_fields(0, &[WriteField::Labels], None)
    }

    fn task(&self) -> Task {
        cached_task(&self.reg, "Pay rent")
    }

    // Each call opens the source again, as after a restart.
    fn put(&self, task: &Task, tags: &[&str]) -> Result<cadet_core::Revision, BackendError> {
        let (edited, options) = tags_edit(task, tags);
        open_todoist_backend(&self.reg, "p-A", &self.adapters()).put(
            edited,
            Some(revision(task)),
            options,
        )
    }

    fn sent(&self) -> Vec<serde_json::Value> {
        let sent = self.home.fake.take_write_commands();
        sent.into_iter().map(|write| write.args).collect()
    }

    fn live(&self) -> serde_json::Value {
        self.home.fake.raw_item("u-alpha", "t-04").unwrap()
    }
}

#[test]
fn labels_are_added_replaced_and_cleared_with_exact_names_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeTodoist::start(TOKEN, "u-alpha");
    fake.set_full("c1", rich_todoist_snapshot());
    save(dir.path(), &fake, "todo", "u-alpha");
    let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
    let adapters = fake.adapters_with_fields(0, &[WriteField::Labels], None);
    refresh_source_with_adapters(&reg, "todo", NOW_MS, &adapters, &|_| {}).unwrap();
    let backend = open_todoist_backend(&reg, "p-A", &adapters);
    let before = fake.raw_item("u-alpha", "t-rich").unwrap();
    assert_eq!(before["labels"], json!(["urgent", "home"]));

    for labels in [
        &["urgent", "home", "a, b"][..],
        &["Urgent", " padded ", "say \"hi\"", "café ☕"],
        &[],
        &["home"],
    ] {
        fake.advance_clock(1_000);
        let task = cached_task(&reg, "Rich scheduled task");
        let (edited, options) = tags_edit(&task, labels);
        let written = backend.put(edited, Some(revision(&task)), options).unwrap();

        let sent = fake.take_write_commands();
        assert_eq!(sent.len(), 1, "{labels:?}");
        assert_eq!(sent[0].command_type, "item_update");
        assert_eq!(sent[0].args, json!({"id": "t-rich", "labels": labels}));
        let after = fake.raw_item("u-alpha", "t-rich").unwrap();
        let expected = with(
            before.clone(),
            json!({"labels": labels, "updated_at": after["updated_at"]}),
        );
        assert_eq!(after, expected, "{labels:?}");
        let shown = cached_task(&reg, "Rich scheduled task");
        assert_eq!(shown.tags, labels);
        assert_eq!(revision(&shown), written);
        assert!(pending_writes(dir.path()).unwrap().is_empty());
    }
    assert_no_outbox_changes(dir.path());
}

#[test]
fn labels_in_another_order_or_named_twice_are_no_change() {
    let home = LabelHome::with_labels(&["b", "a"]);
    let before = home.live();
    for same in [&["a", "b"][..], &["b", "a", "b"]] {
        home.put(&home.task(), same).unwrap();
        assert!(home.sent().is_empty(), "{same:?}");
    }
    assert_eq!(home.live(), before);

    home.put(&home.task(), &["c", "a", "b", "c"]).unwrap();
    assert_eq!(
        home.sent(),
        [json!({"id": "t-04", "labels": ["b", "a", "c"]})]
    );
}

#[test]
fn a_labels_write_without_the_capability_asks_todoist_nothing() {
    let home = Home::started();
    let reg = home.reg();
    let task = cached_task(&reg, "Pay rent");
    let others = [
        WriteField::Title,
        WriteField::Description,
        WriteField::Priority,
    ];
    for fields in [&[][..], &others] {
        let adapters = home.fake.adapters_with_fields(0, fields, None);
        home.refresh_with(&adapters).unwrap();
        let backend = open_todoist_backend(&reg, "p-A", &adapters);
        home.fake.take_asked();
        let (edited, options) = tags_edit(&task, &["errand"]);
        let refused = backend.put(edited, Some(revision(&task)), options);
        assert!(
            matches!(refused, Err(BackendError::Unsupported { .. })),
            "{refused:?}"
        );
        assert!(home.fake.take_asked().is_empty());
    }
}

#[test]
fn a_mixed_or_unguarded_labels_edit_changes_nothing() {
    let home = Home::started();
    let reg = home.reg();
    let all = home.fake.adapters_with_fields(0, &WriteField::ALL, None);
    home.refresh_with(&all).unwrap();
    let backend = open_todoist_backend(&reg, "p-A", &all);
    let task = cached_task(&reg, "Pay rent");
    let (edited, options) = tags_edit(&task, &["errand"]);
    let with_title = Task {
        title: "Mixed".into(),
        ..edited.clone()
    };
    let named_both = PutOptions {
        set: BTreeSet::from(["tags".to_string(), "title".to_string()]),
        expected_title: Some(task.title.clone()),
        ..options.clone()
    };
    let unguarded = PutOptions {
        expected_tags: None,
        ..options.clone()
    };
    for (edit, options) in [
        (with_title.clone(), named_both),
        (with_title.clone(), options),
        (with_title, PutOptions::default()),
        (edited.clone(), unguarded),
        (edited, PutOptions::default()),
    ] {
        let refused = backend.put(edit, Some(revision(&task)), options);
        assert!(
            matches!(refused, Err(BackendError::Unsupported { .. })),
            "{refused:?}"
        );
    }
    assert!(home.fake.take_write_commands().is_empty());
    assert!(pending_writes(home.dir.path()).unwrap().is_empty());
}

#[test]
fn labels_somebody_else_changed_first_are_not_written_over() {
    for remote in [&["home", "theirs"][..], &["home "], &[]] {
        let home = LabelHome::with_labels(&["home"]);
        let task = home.task();
        home.home.fake.advance_clock(1_000);
        home.home.fake.set_item_labels("u-alpha", "t-04", remote);
        let stale = home.put(&task, &["home", "mine"]);
        assert!(
            matches!(stale, Err(BackendError::RevisionMismatch)),
            "{remote:?}: {stale:?}"
        );
        assert!(home.sent().is_empty());
        assert_eq!(home.live()["labels"], json!(remote));
        assert!(pending_writes(home.home.dir.path()).unwrap().is_empty());
    }
}

#[test]
fn a_labels_command_todoist_rejects_is_forgotten() {
    let home = LabelHome::with_labels(&["home"]);
    home.home
        .fake
        .fail_next_write_status(json!({"error": "Forbidden", "error_code": 32, "http_code": 403}));
    let refused = home.put(&home.task(), &["home", "errand"]);
    assert!(
        matches!(&refused, Err(BackendError::Refused(reason)) if reason.contains("labels edit")),
        "{refused:?}"
    );
    assert_eq!(home.live()["labels"], json!(["home"]));
    assert!(pending_writes(home.home.dir.path()).unwrap().is_empty());
}

#[test]
fn a_lost_labels_reply_is_repeated_with_the_same_bytes_whatever_order_is_asked_for() {
    let home = LabelHome::with_labels(&["a, b"]);
    let task = home.task();
    home.home.fake.lose_next_write_reply(false, false);
    let lost = home.put(&task, &["a, b", "x", "y"]);
    assert!(
        matches!(lost, Err(BackendError::WriteUncertain(_))),
        "{lost:?}"
    );
    let first = home.home.fake.take_write_commands();
    let kept = pending_writes(home.home.dir.path()).unwrap();
    assert_eq!(kept[0].field, WriteField::Labels);
    assert_eq!(kept[0].base_value, r#"["a, b"]"#);
    assert_eq!(kept[0].target_value, r#"["a, b","x","y"]"#);

    home.put(&task, &["y", "x", "a, b"]).unwrap();
    let second = home.home.fake.take_write_commands();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].raw_body, first[0].raw_body);
    assert_eq!(home.home.fake.apply_count("u-alpha", "t-04"), 1);
    assert_eq!(home.live()["labels"], json!(["a, b", "x", "y"]));
    assert!(pending_writes(home.home.dir.path()).unwrap().is_empty());
}

#[test]
fn an_uncertain_labels_edit_stops_once_todoist_or_the_request_differs() {
    let (none, theirs) = (None, Some(&["home", "theirs"][..]));
    for (applied, remote, again) in [
        (true, none, &["home", "mine"][..]),
        (false, theirs, &["home", "mine"]),
        (false, none, &["home", "other"]),
    ] {
        let home = LabelHome::with_labels(&["home"]);
        let task = home.task();
        home.home.fake.lose_next_write_reply(applied, false);
        home.put(&task, &["home", "mine"]).unwrap_err();
        home.sent();
        home.home.fake.advance_clock(1_000);
        if let Some(labels) = remote {
            home.home.fake.set_item_labels("u-alpha", "t-04", labels);
        }
        let live = home.live()["labels"].clone();

        let blocked = home.put(&task, again);
        assert!(
            matches!(blocked, Err(BackendError::WriteUncertain(_))),
            "{blocked:?}"
        );
        assert!(home.sent().is_empty());
        assert_eq!(home.live()["labels"], live);
        let kept = pending_writes(home.home.dir.path()).unwrap();
        assert_eq!(kept[0].state, WriteState::NeedsReconciliation);
        assert_eq!(kept[0].observed_value, Some(live.to_string()));
    }
}

#[test]
fn a_label_that_changed_only_in_spaces_since_the_client_read_it_is_not_written_over() {
    let home = LabelHome::with_labels(&["home"]);
    let adapters = home.adapters();
    let app = cadet_app::App::new(
        open_todoist_backend(&home.reg, "p-A", &adapters).into_backend(),
        SqliteIndex::open(&home.reg.index_path()).unwrap(),
        None,
        "todo/p-A".into(),
    );
    let task = home.task();
    home.home.fake.advance_clock(1_000);
    home.home
        .fake
        .set_item_labels("u-alpha", "t-04", &["home "]);
    home.home.refresh_with(&adapters).unwrap();

    let stale = app.update_with_expected_revision_and_values(
        &task.uid,
        &revision(&task),
        None,
        None,
        Some(&task.tags),
        cadet_app::TaskChanges {
            tags: Some(vec!["home".into(), "mine".into()]),
            ..Default::default()
        },
    );
    assert!(
        matches!(
            stale,
            Err(cadet_app::AppError::Backend(BackendError::RevisionMismatch))
        ),
        "{stale:?}"
    );
    assert!(home.sent().is_empty());
    assert_eq!(home.live()["labels"], json!(["home "]));
}
