//! Proves the reusable contract in `cadet_core::conformance` actually rejects
//! a non-conforming backend — a suite that cannot fail is not a suite.

use cadet_core::conformance::*;
use cadet_core::*;

/// Deliberately broken in five separate ways, one per contract the suite is
/// supposed to enforce: it ignores `expected`, its `delete` is a no-op that
/// reports success, its `scan` reports an empty store no matter what it holds,
/// it reads `PutOptions::default()` as "no `due` was supplied", and it re-spells
/// `due` to a different text on every read. Every one of those used to pass the
/// suite.
struct BrokenBackend {
    tasks: std::sync::Mutex<Vec<Task>>,
    /// Opt-in, because `assert_round_trip` below must still pass and it puts
    /// with the same default options.
    drops_due_on_default_put: bool,
    /// Opt-in for the same reason: the day never moves, so a round trip that
    /// compares calendar days rather than bytes cannot see this one.
    respells_due_on_read: bool,
}

impl Backend for BrokenBackend {
    fn capabilities(&self) -> cadet_core::SourceCapabilities {
        cadet_core::SourceCapabilities::full()
    }

    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        Err(BackendError::NotFound)
    }
    fn save_project(&self, _: ProjectConfig) -> Result<(), BackendError> {
        Ok(())
    }
    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        let found = self
            .tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.uid == uid)
            .cloned();
        Ok(found.map(|mut task| {
            // Defect 5: `due` comes back in a different spelling of the same
            // day on each read — the basic ISO form for an extended one and
            // back again. A caller that writes what it read straight back
            // therefore stores different text every time.
            if self.respells_due_on_read
                && let Some(due) = task.due.as_deref()
                && let Ok(day) = canonical_due_date(due)
            {
                task.due = Some(if due.contains('-') {
                    day.replace('-', "")
                } else {
                    day
                });
            }
            task
        }))
    }
    fn put(
        &self,
        mut task: Task,
        _expected: Option<Revision>,
        options: PutOptions,
    ) -> Result<Revision, BackendError> {
        // Defect 1: `expected` is ignored.
        if self.drops_due_on_default_put && !options.normalize_due_spelling {
            // Defect 4: the default read as "no `due` was supplied".
            task.due = None;
        }
        let mut g = self.tasks.lock().unwrap();
        g.retain(|t| t.uid != task.uid);
        let rev = revision(&task);
        g.push(task);
        Ok(rev)
    }
    fn delete(&self, _: TaskUid, _: Option<Revision>) -> Result<(), BackendError> {
        // Defect 2: nothing is deleted, and it reports success anyway.
        Ok(())
    }
    fn adopt(
        &self,
        _: String,
        _: TaskUid,
        _: TaskKey,
        _: jiff::Timestamp,
        _: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        Err(BackendError::NotFound)
    }
    fn scan(&self, _: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        // Defect 3: the scan never reports anything the store holds.
        Ok(ChangeSet::Snapshot {
            snapshot: Snapshot {
                complete: true,
                observed: vec![],
                ..Default::default()
            },
            tasks: Default::default(),
            cursor: None,
        })
    }
}

fn broken() -> BrokenBackend {
    BrokenBackend {
        tasks: std::sync::Mutex::new(vec![]),
        drops_due_on_default_put: false,
        respells_due_on_read: false,
    }
}

fn broken_dropping_due() -> BrokenBackend {
    BrokenBackend {
        drops_due_on_default_put: true,
        ..broken()
    }
}

fn broken_respelling_due() -> BrokenBackend {
    BrokenBackend {
        respells_due_on_read: true,
        ..broken()
    }
}

fn sample() -> Task {
    Task {
        uid: TaskUid::generate(),
        key: TaskKey::new("P", 1),
        title: "x".into(),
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
        fields: Default::default(),
        body: String::new(),
    }
}

fn rejects(name: &str, f: impl FnOnce() + std::panic::UnwindSafe) {
    let caught = std::panic::catch_unwind(f);
    assert!(
        caught.is_err(),
        "the suite must reject a backend that {name}"
    );
}

#[test]
fn the_suite_detects_a_backend_that_ignores_expected_revisions() {
    let b = broken();
    rejects("ignores `expected`", || {
        assert_stale_revision_is_rejected(&b, sample())
    });
}

#[test]
fn the_suite_detects_a_backend_whose_delete_does_nothing() {
    let b = broken();
    rejects("reports a delete it did not perform", || {
        assert_delete_removes_the_task(&b, sample())
    });
}

#[test]
fn the_suite_detects_a_backend_whose_scan_sees_nothing() {
    let b = broken();
    rejects("never reports what its store holds", || {
        assert_scan_detects_a_change(&b, sample())
    });
}

#[test]
fn the_suite_detects_a_backend_that_drops_due_on_a_default_put() {
    // `rejects` accepts any panic, so the control comes first: this same
    // backend with defect 4 switched off must PASS. Without it the test
    // stays green when defect 4 is replaced by an unrelated corruption.
    assert_default_put_carries_the_task_forward(&broken(), sample());
    let b = broken_dropping_due();
    rejects("drops `due` when `options` is the default", || {
        assert_default_put_carries_the_task_forward(&b, sample())
    });
}

/// The other half of `assert_default_put_carries_the_task_forward`: a backend
/// may re-spell `due` on read, but it must hand back the same text the read
/// before it reported. No real backend in the workspace can fail that —
/// `MarkdownBackend` re-spells once and then holds still, `LocalDbBackend`
/// never re-spells — so this is the only thing standing between that
/// assertion and deletion with every suite still green.
#[test]
fn the_suite_detects_a_backend_that_respells_due_on_every_read() {
    assert_default_put_carries_the_task_forward(&broken(), sample());
    let b = broken_respelling_due();
    rejects(
        "re-spells `due` to another spelling of the same day on every read",
        || assert_default_put_carries_the_task_forward(&b, sample()),
    );
}

/// Round-trip is the one contract this backend happens to satisfy. Asserted
/// explicitly so it is on the record that passing `assert_round_trip` alone
/// says almost nothing about a backend.
#[test]
fn round_trip_alone_does_not_certify_a_backend() {
    let b = broken();
    assert_round_trip(&b, sample());
}
