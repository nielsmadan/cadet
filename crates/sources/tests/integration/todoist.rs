use cadet_core::{BackendError, Capability, PutOptions, SourceCapabilities, Task};
use cadet_registry::{Registry, SourceConfig};
use cadet_sources::fixture_adapter::mock_server::MockResponse;
use cadet_sources::todoist::check;
use cadet_sources::todoist::fake::{FakeTodoist, item, project, with};
use cadet_sources::{
    AdapterRegistry, SourceError, check_source_with_adapters, open_project_with_adapters,
    open_remote_with_adapters, refresh_source_with_adapters, remove_source,
    require_project_capability_with_adapters,
};
use cadet_store_sqlite::{DiscoveryRecord, SavedListingCompleteness, SqliteIndex};
use serde_json::json;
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
