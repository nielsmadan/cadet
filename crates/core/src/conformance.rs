//! The contract every Backend implementation must satisfy. When a second
//! backend is added, it calls this same suite — that is what stops a backend
//! lying about its behaviour.
//!
//! Spec §9.1 names five categories: round-trip CRUD, a conditional write
//! rejecting a stale revision, `scan` detecting external changes,
//! `scan(None)` returning a complete snapshot, and deletion semantics. Each
//! has an `assert_*` here, and `crates/core/tests/conformance.rs` proves the
//! suite fails for a backend that gets them wrong.

use crate::{
    Backend, BackendError, ChangeSet, Cursor, Observed, PutOptions, Task, TaskKey, TaskUid,
    canonical_due_date,
};

pub fn assert_scan_is_a_complete_snapshot(b: &dyn Backend) {
    match b.scan(None).unwrap() {
        ChangeSet::Snapshot { snapshot, .. } => assert!(
            snapshot.complete,
            "scan(None) must return a complete snapshot — deletion inference depends on it"
        ),
        ChangeSet::Delta { .. } | ChangeSet::Partial { .. } => {
            panic!("scan(None) must not return a Delta or Partial")
        }
    }
}

pub fn assert_stale_revision_is_rejected(b: &dyn Backend, mut task: Task) {
    let rev = b.put(task.clone(), None, PutOptions::default()).unwrap();
    task.title = format!("{}!", task.title);
    b.put(task.clone(), Some(rev.clone()), PutOptions::default())
        .unwrap();
    task.title = format!("{}?", task.title);
    assert!(
        matches!(
            b.put(task, Some(rev), PutOptions::default()),
            Err(BackendError::RevisionMismatch)
        ),
        "a stale `expected` revision must be rejected"
    );
}

/// Round-trip CRUD. Compares every field a backend is responsible for
/// persisting: `uid`, `key`, `title`, `state`, `created`, `due`, `priority`,
/// `tags`, custom `fields`, `body`, `renumbered_from` and
/// `possible_duplicate_of` — not a sample of three. A backend that drops any
/// one of them round-trips "successfully" under a weaker check while losing
/// user data on every write.
///
/// `renumbered_from` and `possible_duplicate_of` are overwritten on `task`
/// before the round trip regardless of what the caller passed in: leaving
/// them at whatever a fixture happened to set (usually `None`) would let a
/// backend that silently drops them pass every time every fixture in the
/// suite left them unset.
///
/// `title`, `tags` and `body` are overwritten for the same reason, one step
/// further: every fixture in the suite was friendly, so nothing here could see
/// a value that fights the storage format. These are hostile to a
/// line-oriented, comma-separated, fence-delimited encoding specifically — a
/// title carrying `:` and `#` and a leading `-`, tags carrying commas, quotes,
/// brackets and their own padding, and a body whose first lines are a
/// frontmatter block of their own. All of it is ordinary text a user can type,
/// and a backend that mangles any of it loses their data silently.
///
/// What is deliberately NOT here, stated honestly because the easy version of
/// this paragraph is wrong: a newline in the title, a title padded with spaces,
/// and an empty tag. All three are things `MarkdownBackend` *cannot* round-trip
/// — `split_line` trims every frontmatter scalar, and `render_list`/`list` drop
/// an empty item — while local-db keeps all three. They are not excluded
/// because the CLI launders them: note that ` padded ` IS in the tag list
/// above, and the CLI trims padded tags too, so "the CLI trims it" cannot be
/// the reason. Only the newline is genuinely a validity call, and it earns that
/// on its own merits: a title that ends its own frontmatter line is pathological
/// whatever stores it.
///
/// `due` is a fourth divergence, and why the assertion below compares calendar
/// days rather than bytes: Markdown canonicalises a parseable date on read,
/// local-db does not. The fixture is deliberately non-canonical so a backend
/// that loses the day cannot pass. A blank `due:` is a fifth, reading back as
/// `None` from Markdown and `Some("")` from local-db.
///
/// The consequence, which the CLI guards hide rather than resolve: a direct
/// `Backend::put` with a padded title, or an empty tag, still diverges between
/// the two backends, and nothing in this suite asserts either way. Resolving it
/// means either quoting frontmatter scalars — a file-format change, with
/// hand-written `title: "x"` to disambiguate — or declaring the divergence
/// acceptable at the trait level. Neither belongs in a review-fix wave.
pub fn assert_round_trip(b: &dyn Backend, mut task: Task) {
    let mut parent_task = task.clone();
    parent_task.uid = TaskUid::generate();
    parent_task.key = TaskKey::new(task.key.prefix.clone(), task.key.number.wrapping_add(100));
    parent_task.title = "Round-trip parent".to_string();
    parent_task.parent = None;
    b.put(parent_task.clone(), None, PutOptions::default())
        .unwrap();

    task.renumbered_from = Some(TaskKey::new(
        task.key.prefix.clone(),
        task.key.number.wrapping_add(1),
    ));
    task.possible_duplicate_of = Some(TaskUid::generate());
    task.depends_on = vec![
        TaskUid::generate().as_str().into(),
        TaskUid::generate().as_str().into(),
    ];
    task.parent = Some(parent_task.uid);
    task.due = Some("2026-8-10".to_string());
    task.title = r#"- "Ship: v2" #1 -- [now]"#.to_string();
    task.tags = vec![
        "with,comma".into(),
        "q\"uote".into(),
        " padded ".into(),
        "#hash".into(),
        "a: b".into(),
        "[bracket]".into(),
    ];
    task.body = "---\ntitle: not the title\n---\n\n- a list\n".to_string();

    b.put(task.clone(), None, PutOptions::default()).unwrap();
    let got = b
        .get(task.uid.clone())
        .unwrap()
        .expect("task must be readable after put");
    assert_eq!(got.uid, task.uid);
    assert_eq!(got.key, task.key, "key must survive a round trip");
    assert_eq!(got.title, task.title);
    assert_eq!(got.state, task.state);
    assert_eq!(
        got.created, task.created,
        "created must survive a round trip"
    );
    assert!(
        same_day(got.due.as_deref(), task.due.as_deref()),
        "due must survive a round trip as the same calendar date: wrote {:?}, read {:?}",
        task.due,
        got.due
    );
    assert_eq!(
        got.priority, task.priority,
        "priority must survive a round trip"
    );
    assert_eq!(got.tags, task.tags, "tags must survive a round trip");
    assert_eq!(got.depends_on, task.depends_on);
    assert_eq!(got.parent, task.parent, "parent must survive a round trip");
    assert_eq!(
        got.fields, task.fields,
        "custom fields must survive a round trip"
    );
    assert_eq!(got.body, task.body, "body must survive a round trip");
    assert_eq!(
        got.renumbered_from, task.renumbered_from,
        "renumbered_from must survive a round trip — collision resolution \
         writes it back through `put`, and losing it makes `cadet doctor`'s \
         renumber bookkeeping permanently wrong"
    );
    assert_eq!(
        got.possible_duplicate_of, task.possible_duplicate_of,
        "possible_duplicate_of must survive a round trip"
    );
}

/// `PutOptions::default()` writes the task it is handed and changes nothing
/// else. Every read-modify-write in `app` depends on it: a backend must not
/// read the default as "no `due` was supplied" and drop the value, nor drift
/// the date on each such write. The fixture is deliberately non-canonical,
/// since canonical text survives both backends untouched. Preserving the
/// author's exact spelling is pinned in `backend-markdown`'s own suite.
pub fn assert_default_put_carries_the_task_forward(b: &dyn Backend, mut task: Task) {
    task.due = Some("2026-8-10".to_string());
    b.put(task.clone(), None, PutOptions::default()).unwrap();

    let mut carried = b
        .get(task.uid.clone())
        .unwrap()
        .expect("task must be readable after put");
    let stored_due = carried.due.clone();
    carried.state = format!("{}-moved", carried.state);
    b.put(carried.clone(), None, PutOptions::default()).unwrap();

    let got = b
        .get(task.uid.clone())
        .unwrap()
        .expect("task must still be readable after an unrelated change");
    assert_eq!(
        got.state, carried.state,
        "a put with the default options must apply the change it was given"
    );
    assert_eq!(
        got.due, stored_due,
        "a put with the default options must hand `due` back exactly as the \
         read before it reported — `app` writes tasks back this way without \
         ever setting `due`"
    );
    assert!(
        same_day(got.due.as_deref(), task.due.as_deref()),
        "carrying a task forward must not drift its due date: wrote {:?}, read {:?}",
        task.due,
        got.due
    );
}

/// Deletion semantics: a deleted task is gone, and deleting something that is
/// not there is `NotFound` rather than a silent success — a caller cannot
/// tell "I removed it" from "there was nothing to remove" otherwise.
pub fn assert_delete_removes_the_task(b: &dyn Backend, task: Task) {
    b.put(task.clone(), None, PutOptions::default()).unwrap();
    assert!(
        b.get(task.uid.clone()).unwrap().is_some(),
        "the task must exist before it is deleted"
    );
    b.delete(task.uid.clone(), None).unwrap();
    assert!(
        b.get(task.uid.clone()).unwrap().is_none(),
        "delete must remove the task"
    );
    assert!(
        matches!(b.delete(task.uid, None), Err(BackendError::NotFound)),
        "deleting a task that is not there must be NotFound, not a silent success"
    );
}

/// External-change detection: `scan` reports the store as it is now, not as
/// the backend last remembered handing it out. A task written to the store
/// appears in the next scan, and changing it changes the revision the scan
/// reports — that revision is the only signal reconcile has that a file
/// changed under it.
pub fn assert_scan_detects_a_change(b: &dyn Backend, mut task: Task) {
    b.put(task.clone(), None, PutOptions::default()).unwrap();
    let first = observe(b, &task.uid).expect("scan must observe a task that is in the store");

    task.title = format!("{} (edited)", task.title);
    b.put(task.clone(), None, PutOptions::default()).unwrap();
    let second = observe(b, &task.uid).expect("scan must still observe the task after a change");

    assert_ne!(
        first.revision, second.revision,
        "scan must report a new revision once the task changes"
    );
}

/// The property the delta design rests on: applying every delta since a
/// cursor must produce exactly what a full scan returns. The snapshot path
/// and the delta path are two descriptions of one truth, and this fails the
/// moment they disagree — which is this codebase's most-repeated defect.
///
/// `serves_deltas` names what the backend claims: the assertion cannot infer
/// it from `scan(Some(_))` returning a `Snapshot` alone, because that is also
/// the correct response from a backend that never does deltas at all (e.g.
/// `backend-markdown`). When the caller says `true`, a `Snapshot` in reply to
/// a cursor the backend itself just issued is a contradiction, not a
/// legitimate opt-out, and this panics rather than returning quietly.
pub fn assert_deltas_reconstruct_the_snapshot(b: &dyn Backend, seed: Task, serves_deltas: bool) {
    // Establish a cursor with one task already present.
    b.put(seed.clone(), None, PutOptions::default()).unwrap();
    let cursor = match b.scan(None).unwrap() {
        ChangeSet::Snapshot { .. } => match b.scan(Some(Cursor(b"0".to_vec()))).unwrap() {
            ChangeSet::Delta { cursor, .. } => cursor,
            ChangeSet::Snapshot { .. } if serves_deltas => panic!(
                "a backend that claims to serve deltas returned a Snapshot for \
                 scan(Some(_)) — a backend claiming deltas must serve one for a \
                 cursor it just issued"
            ),
            ChangeSet::Snapshot { .. } => return, // backend does not do deltas
            ChangeSet::Partial { .. } => {
                panic!("scan(Some(_)) must not return Partial during conformance")
            }
        },
        ChangeSet::Delta { .. } | ChangeSet::Partial { .. } => {
            panic!("scan(None) must not return a Delta or Partial")
        }
    };

    let added = {
        let mut t = seed.clone();
        t.uid = TaskUid::generate();
        t.key = TaskKey::new(seed.key.prefix.clone(), seed.key.number + 1);
        t.title = "added after the cursor".into();
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        t
    };

    let mut changed = seed.clone();
    changed.depends_on = vec![TaskUid::generate().as_str().to_string()];
    changed.parent = Some(added.uid.clone());
    b.put(changed.clone(), None, PutOptions::default()).unwrap();

    let removed = {
        let mut t = seed.clone();
        t.uid = TaskUid::generate();
        t.key = TaskKey::new(seed.key.prefix.clone(), seed.key.number + 2);
        t.title = "removed after the cursor".into();
        b.put(t.clone(), None, PutOptions::default()).unwrap();
        b.delete(t.uid.clone(), None).unwrap();
        t
    };

    let ChangeSet::Delta {
        upserts, deletes, ..
    } = b.scan(Some(cursor)).unwrap()
    else {
        panic!("scan(Some(cursor)) must return a Delta once the backend supports them");
    };

    assert!(
        upserts.iter().any(|t| t.uid == changed.uid
            && t.depends_on == changed.depends_on
            && t.parent == changed.parent),
        "an edit after the cursor must appear in the delta"
    );
    assert!(
        upserts.iter().any(|t| t.uid == added.uid),
        "a task created after the cursor must appear in the delta"
    );
    assert!(
        deletes.contains(&removed.uid),
        "a task deleted after the cursor must appear in the delta's deletes"
    );

    // The whole point: the delta agrees with a full scan.
    let ChangeSet::Snapshot { tasks, .. } = b.scan(None).unwrap() else {
        panic!("scan(None) must return a Snapshot");
    };
    assert!(
        !tasks.values().any(|t| t.uid == removed.uid),
        "a deleted task must be absent from a full scan"
    );
    for t in &upserts {
        if deletes.contains(&t.uid) {
            continue;
        }
        let full = tasks
            .values()
            .find(|f| f.uid == t.uid)
            .expect("every upsert must be present in a full scan");
        assert_eq!(
            full.depends_on, t.depends_on,
            "the delta and the full scan must agree on dependencies"
        );
        assert_eq!(
            full.parent, t.parent,
            "the delta and the full scan must agree on parent"
        );
    }
}

/// Whether two `due` values name the same calendar day. A backend may return
/// its own spelling, so string equality would over-specify the contract. A
/// value that does not parse names no day and must come back byte for byte.
fn same_day(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => match (canonical_due_date(a), canonical_due_date(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => a == b,
        },
        _ => false,
    }
}

fn observe(b: &dyn Backend, uid: &TaskUid) -> Option<Observed> {
    match b.scan(None).unwrap() {
        ChangeSet::Snapshot { snapshot, .. } => snapshot
            .observed
            .into_iter()
            .find(|o| o.uid.as_ref() == Some(uid)),
        ChangeSet::Delta { .. } | ChangeSet::Partial { .. } => {
            panic!("scan(None) must not return a Delta or Partial")
        }
    }
}

pub fn assert_prefix_rename(b: &dyn Backend, task: Task, to_prefix: &str) {
    assert!(
        b.supports_prefix_rename(),
        "expected backend to support prefix rename"
    );
    let from_prefix = task.key.prefix.clone();
    let number = task.key.number;
    let uid = task.uid.clone();
    let updated = task.updated;
    b.put(task.clone(), None, PutOptions::default()).unwrap();

    b.check_prefix_rename(vec![uid.clone()]).unwrap();
    let migrated = b
        .rename_key_prefix(
            vec![uid.clone()],
            from_prefix.clone(),
            to_prefix.to_string(),
        )
        .unwrap();
    assert_eq!(migrated, 1);

    let after = b
        .get(uid.clone())
        .unwrap()
        .expect("task must remain readable");
    assert_eq!(after.uid, uid);
    assert_eq!(after.key, TaskKey::new(to_prefix, number));
    assert_eq!(after.updated, updated);
    assert_eq!(after.title, task.title);
    assert_eq!(after.state, task.state);
    assert_eq!(after.depends_on, task.depends_on);
    assert_eq!(after.parent, task.parent);
    assert_eq!(after.body, task.body);

    let rerun = b
        .rename_key_prefix(vec![uid], from_prefix, to_prefix.to_string())
        .unwrap();
    assert_eq!(rerun, 0, "prefix rename must be idempotent");
}
