use crate::canonical::Revision;
use crate::model::{TaskKey, TaskUid};
use crate::pathfilter::TaskPathFilter;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq)]
pub struct Observed {
    pub uid: Option<TaskUid>,
    pub path: String,
    pub revision: Revision,
    pub unsafe_dependency_target: bool,
    pub unidentified_dependencies: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    pub complete: bool,
    pub observed: Vec<Observed>,
    pub unreadable: Vec<String>,
    pub unmaterialised: Vec<String>,
    pub unreadable_keys: Vec<TaskKey>,
    pub non_tasks: Vec<String>,
    pub unidentified_parents: Vec<(String, TaskUid)>,
    pub hidden_sub_task_uids: BTreeSet<TaskUid>,
    pub sub_tasks_incomplete: bool,
    pub sub_task_projects: Vec<String>,
    pub path_filter: Option<TaskPathFilter>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexEntry {
    pub uid: TaskUid,
    pub path: String,
    pub revision: Revision,
    pub first_seen_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct IndexView {
    pub entries: Vec<IndexEntry>,
    /// path -> (revision when first seen, timestamp ms).
    ///
    /// Contract: the caller MUST clear a path's entry here whenever an
    /// `Outcome::Adopt` claims it. If the caller does not, and the path is
    /// later deleted and recreated — paths, unlike uids, are reused — the
    /// newcomer inherits the stale first-seen timestamp, trivially satisfies
    /// the grace-period check, and is adopted immediately with no grace
    /// period at all, defeating the "never mutate on first observation" rule
    /// that exists to stop a rename delivered mid-sync from being written to.
    pub pending: BTreeMap<String, (Revision, i64)>,
    /// uid -> timestamp ms when absence was first observed.
    ///
    /// Contract: the caller MUST clear a uid's entry here whenever an
    /// `Outcome` reclaims it — i.e. on `Update`, `Rename`, or `Unchanged` for that uid.
    /// If the caller does not, a task that vanishes, reappears, and then
    /// vanishes again is deleted immediately on the second disappearance,
    /// with no grace period, because the stale first-absence timestamp is
    /// still on record and already satisfies the grace-period check.
    pub pending_deletions: BTreeMap<TaskUid, i64>,
}

#[derive(Debug, Clone, Copy)]
pub struct ScanClock {
    pub now_ms: i64,
    pub grace_ms: i64,
    /// True only for the single reconcile pass that immediately follows an
    /// explicit `undo`: restoring the previous commit's files makes an absence intentional,
    /// not a possible sync artefact, so a uid observed absent for the FIRST
    /// time in this pass — no `pending_deletions` record yet — is deleted
    /// at once instead of entering the normal grace period. A uid that
    /// already had a `pending_deletions` record before this pass (mid grace
    /// period for a reason unrelated to the undo) is left exactly as it
    /// was: this flag must never shorten or reset an unrelated task's
    /// countdown.
    pub immediate_deletion: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RejectReason {
    Incomplete,
    SuspectedIncompleteScan,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    PendingAdoption {
        path: String,
    },
    Adopt {
        path: String,
    },
    Update {
        uid: TaskUid,
        path: String,
    },
    Rename {
        uid: TaskUid,
        to: String,
    },
    Copy {
        source: TaskUid,
        path: String,
    },
    /// A copy seen for the first time. Giving it a fresh identity means
    /// writing to a file Cadet did not create, so it waits out the same
    /// grace period as `PendingAdoption` — §5 names this exact case: a
    /// rename delivered mid-sync (create lands before delete) is
    /// indistinguishable from a duplicate until it has been seen unchanged
    /// twice, 60s apart.
    PendingCopy {
        source: TaskUid,
        path: String,
    },
    PendingDeletion {
        uid: TaskUid,
    },
    Unchanged {
        uid: TaskUid,
    },
    Delete {
        uid: TaskUid,
    },
    Filtered {
        uid: TaskUid,
    },
    /// Rejects the whole scan: the caller must discard every other `Outcome`
    /// returned alongside this one (this is always the sole element of the
    /// vec), including unrelated `Update`s for tasks that did not change.
    /// A `Rename` or `Delete` conclusion depends on an absence being real;
    /// under an incomplete snapshot, or a drop too large to trust, absence
    /// is not reliable evidence, so applying only some of the computed
    /// outcomes is more dangerous than applying none of them. Reads are
    /// served from the index and are unaffected — the only cost is that
    /// legitimate edits are picked up on the next complete, trusted scan.
    ScanRejected {
        reason: RejectReason,
    },
}

const DROP_FRACTION: f64 = 0.10;
const DROP_ABSOLUTE: usize = 5;

/// Whether reconcile may write to this file yet: §5 allows it only once the
/// file has been observed at the same revision across two scans at least
/// `grace_ms` apart. Changed content restarts the countdown.
fn ready_to_write(o: &Observed, idx: &IndexView, clock: ScanClock) -> bool {
    idx.pending
        .get(&o.path)
        .is_some_and(|(r, t)| r == &o.revision && clock.now_ms - t >= clock.grace_ms)
}

/// A path holding a uid another live path already claims. Giving it a fresh
/// identity is a write to a user file, so it waits out the grace period.
fn copy(source: &TaskUid, o: &Observed, idx: &IndexView, clock: ScanClock) -> Outcome {
    if ready_to_write(o, idx, clock) {
        Outcome::Copy {
            source: source.clone(),
            path: o.path.clone(),
        }
    } else {
        Outcome::PendingCopy {
            source: source.clone(),
            path: o.path.clone(),
        }
    }
}

/// Applies the §5 resolution table to one scan.
///
/// Two guarantees: it is pure — all time enters via `clock`, never a clock
/// read — and its result is independent of the order of `snap.observed`.
/// When one uid appears at multiple live paths in the same scan, the
/// lexicographically smallest path wins the `Update`/`Rename` slot and every
/// other path becomes a `Copy`, regardless of the order the scanner happened
/// to walk the directory in (which is `readdir` order — unstable across
/// filesystems and across scans of the same directory).
pub fn resolve_identity(snap: &Snapshot, idx: &IndexView, clock: ScanClock) -> Vec<Outcome> {
    resolve_identity_accepting(snap, idx, clock, &BTreeSet::new())
}

pub fn resolve_identity_accepting(
    snap: &Snapshot,
    idx: &IndexView,
    clock: ScanClock,
    accepted_missing: &BTreeSet<TaskUid>,
) -> Vec<Outcome> {
    let observed_uids: BTreeSet<&TaskUid> = snap
        .observed
        .iter()
        .filter_map(|o| o.uid.as_ref())
        .collect();
    let is_filtered_absent = |e: &IndexEntry| {
        !observed_uids.contains(&e.uid)
            && snap
                .path_filter
                .as_ref()
                .is_some_and(|filter| !filter.matches(&e.path))
    };
    let known = idx
        .entries
        .iter()
        .filter(|e| !accepted_missing.contains(&e.uid) && !is_filtered_absent(e))
        .count();
    // Distinct known uids covered by the snapshot, not observed rows — a
    // duplicated path (an ordinary copy) must not be able to mask real
    // absences by inflating the count of "things we saw".
    let known_uids: BTreeSet<&TaskUid> = idx
        .entries
        .iter()
        .filter(|e| !accepted_missing.contains(&e.uid) && !is_filtered_absent(e))
        .map(|e| &e.uid)
        .collect();
    let live_paths: BTreeSet<&str> = snap.observed.iter().map(|o| o.path.as_str()).collect();
    let live_uid_paths: BTreeSet<(&TaskUid, &str)> = snap
        .observed
        .iter()
        .filter_map(|o| o.uid.as_ref().map(|u| (u, o.path.as_str())))
        .collect();
    let incomplete_paths: BTreeSet<&str> = snap
        .unreadable
        .iter()
        .chain(snap.unmaterialised.iter())
        .map(String::as_str)
        .collect();

    let mut incomplete_known: BTreeSet<&TaskUid> = BTreeSet::new();
    for e in &idx.entries {
        if is_filtered_absent(e) {
            continue;
        }
        if incomplete_paths.contains(e.path.as_str()) {
            // An unreadable or unmaterialised indexed path cannot be treated as unchanged
            // when another file claims its uid or when the same path also appears observed.
            if observed_uids.contains(&e.uid) || live_paths.contains(e.path.as_str()) {
                return vec![Outcome::ScanRejected {
                    reason: RejectReason::Incomplete,
                }];
            }
            incomplete_known.insert(&e.uid);
        }
    }

    let observed_known = known_uids
        .iter()
        .filter(|u| observed_uids.contains(*u) || incomplete_known.contains(*u))
        .count();

    // Guard 2: a proportionally large *and* absolutely significant drop is not evidence.
    if known > 0 && observed_known < known {
        let dropped = known - observed_known;
        if dropped > DROP_ABSOLUTE && (dropped as f64 / known as f64) > DROP_FRACTION {
            return vec![Outcome::ScanRejected {
                reason: RejectReason::SuspectedIncompleteScan,
            }];
        }
    }

    let mut out = Vec::new();
    let mut claimed: BTreeSet<TaskUid> = BTreeSet::new();

    // Classify in path order, not scan (readdir) order, so that when one uid
    // appears at multiple live paths the same path always wins the
    // Update/Rename slot on every machine, regardless of directory walk
    // order. This also makes the emitted `Outcome` order deterministic.
    let mut ordered: Vec<&Observed> = snap.observed.iter().collect();
    ordered.sort_by(|a, b| a.path.cmp(&b.path));

    for o in ordered {
        match &o.uid {
            None => {
                out.push(if ready_to_write(o, idx, clock) {
                    Outcome::Adopt {
                        path: o.path.clone(),
                    }
                } else {
                    Outcome::PendingAdoption {
                        path: o.path.clone(),
                    }
                });
            }
            // A uid already claimed by an earlier row in this same scan
            // cannot be claimed again: two live paths can't both be the one
            // task that uid identifies, so every occurrence after the first
            // is a copy. This is checked BEFORE consulting the index,
            // because it holds whether or not the index has ever heard of
            // the uid — an index that knows nothing (a rebuild, a first
            // sync) is exactly the case where two files sharing a uid would
            // otherwise both be adopted and collapse into one.
            Some(u) if claimed.contains(u) => out.push(copy(u, o, idx, clock)),
            Some(u) => match idx.entries.iter().find(|e| &e.uid == u) {
                None => {
                    claimed.insert(u.clone());
                    out.push(Outcome::Adopt {
                        path: o.path.clone(),
                    })
                }
                Some(entry) if entry.path == o.path => {
                    claimed.insert(u.clone());
                    out.push(Outcome::Update {
                        uid: u.clone(),
                        path: o.path.clone(),
                    });
                }
                Some(entry) if live_uid_paths.contains(&(u, entry.path.as_str())) => {
                    out.push(copy(u, o, idx, clock));
                }
                Some(_) => {
                    claimed.insert(u.clone());
                    out.push(Outcome::Rename {
                        uid: u.clone(),
                        to: o.path.clone(),
                    });
                }
            },
        }
    }

    // Guard 1: deletion is only inferable from a complete snapshot.
    for e in &idx.entries {
        // Redundant with `claimed`: every claimed uid necessarily came from a
        // row in `snap.observed`, so this single check covers both claimed
        // and copied-but-unclaimed occurrences.
        if observed_uids.contains(&e.uid) {
            continue;
        }
        if is_filtered_absent(e) {
            out.push(Outcome::Filtered { uid: e.uid.clone() });
            continue;
        }
        if incomplete_known.contains(&e.uid) {
            out.push(Outcome::Unchanged { uid: e.uid.clone() });
            continue;
        }
        if !snap.complete {
            // Wholesale rejection: every other `Outcome` already pushed into
            // `out` for this call — including unrelated, legitimate
            // `Update`s — is discarded, not just the ones touching this
            // uid. See the doc comment on `Outcome::ScanRejected`.
            return vec![Outcome::ScanRejected {
                reason: RejectReason::Incomplete,
            }];
        }
        // Guard 3: absence must persist across the grace period — except a
        // fresh (never-before-seen) absence during the post-undo pass,
        // which is confirmed on the spot. See `ScanClock::immediate_deletion`.
        let confirmed = if accepted_missing.contains(&e.uid)
            || (clock.immediate_deletion && !idx.pending_deletions.contains_key(&e.uid))
        {
            true
        } else {
            idx.pending_deletions
                .get(&e.uid)
                .is_some_and(|t| clock.now_ms - t >= clock.grace_ms)
        };
        out.push(if confirmed {
            Outcome::Delete { uid: e.uid.clone() }
        } else {
            Outcome::PendingDeletion { uid: e.uid.clone() }
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::Revision;
    use crate::model::TaskUid;

    fn uid(n: u8) -> TaskUid {
        TaskUid::parse(&format!("01ARZ3NDEKTSV4RRFFQ69G5F{:02}", n)).unwrap()
    }
    fn rev(s: &str) -> Revision {
        Revision::from_raw(s)
    }
    fn seen(u: TaskUid, path: &str) -> IndexEntry {
        IndexEntry {
            uid: u,
            path: path.into(),
            revision: rev("r1"),
            first_seen_ms: 0,
        }
    }
    fn clock(now_ms: i64) -> ScanClock {
        ScanClock {
            now_ms,
            grace_ms: 60_000,
            immediate_deletion: false,
        }
    }

    fn undo_clock(now_ms: i64) -> ScanClock {
        ScanClock {
            immediate_deletion: true,
            ..clock(now_ms)
        }
    }

    #[test]
    fn missing_uid_is_pending_adoption_not_an_immediate_write() {
        let snap = Snapshot {
            complete: true,
            observed: vec![Observed {
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
                uid: None,
                path: "new.md".into(),
                revision: rev("r1"),
            }],
            ..Default::default()
        };
        let out = resolve_identity(&snap, &IndexView::default(), clock(0));
        assert_eq!(
            out,
            vec![Outcome::PendingAdoption {
                path: "new.md".into()
            }]
        );
    }

    #[test]
    fn pending_adoption_becomes_adopt_after_the_grace_period() {
        let snap = Snapshot {
            complete: true,
            observed: vec![Observed {
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
                uid: None,
                path: "new.md".into(),
                revision: rev("r1"),
            }],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.pending.insert("new.md".into(), (rev("r1"), 0));
        let out = resolve_identity(&snap, &idx, clock(60_001));
        assert_eq!(
            out,
            vec![Outcome::Adopt {
                path: "new.md".into()
            }]
        );
    }

    #[test]
    fn changed_content_restarts_the_grace_period() {
        let snap = Snapshot {
            complete: true,
            observed: vec![Observed {
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
                uid: None,
                path: "new.md".into(),
                revision: rev("r2"),
            }],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.pending.insert("new.md".into(), (rev("r1"), 0));
        let out = resolve_identity(&snap, &idx, clock(60_001));
        assert_eq!(
            out,
            vec![Outcome::PendingAdoption {
                path: "new.md".into()
            }]
        );
    }

    #[test]
    fn known_uid_at_same_path_is_an_update() {
        let snap = Snapshot {
            complete: true,
            observed: vec![Observed {
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
                uid: Some(uid(1)),
                path: "a.md".into(),
                revision: rev("r2"),
            }],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        let out = resolve_identity(&snap, &idx, clock(0));
        assert_eq!(
            out,
            vec![Outcome::Update {
                uid: uid(1),
                path: "a.md".into()
            }]
        );
    }

    #[test]
    fn known_uid_at_new_path_with_old_path_gone_is_a_rename() {
        let snap = Snapshot {
            complete: true,
            observed: vec![Observed {
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
                uid: Some(uid(1)),
                path: "b.md".into(),
                revision: rev("r1"),
            }],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        let out = resolve_identity(&snap, &idx, clock(0));
        assert_eq!(
            out,
            vec![Outcome::Rename {
                uid: uid(1),
                to: "b.md".into()
            }]
        );
    }

    #[test]
    fn same_uid_at_two_live_paths_is_a_copy() {
        let snap = Snapshot {
            complete: true,
            observed: vec![
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "a.md".into(),
                    revision: rev("r1"),
                },
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "b.md".into(),
                    revision: rev("r1"),
                },
            ],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        let out = resolve_identity(&snap, &idx, clock(0));
        assert!(out.contains(&Outcome::Update {
            uid: uid(1),
            path: "a.md".into()
        }));
        // Pending on a first observation — see
        // `a_copy_waits_out_the_grace_period_before_it_is_given_an_identity`.
        assert!(out.contains(&Outcome::PendingCopy {
            source: uid(1),
            path: "b.md".into()
        }));
    }

    /// The index knows nothing (a rebuild, or a first sync), and two files
    /// carry the same uid. Both cannot be the one task that uid identifies:
    /// the first claims it, every other occurrence is a copy. Without this the
    /// rebuild path silently yields FEWER tasks than the backend holds —
    /// `entries` and `tasks` are both keyed on `(project, uid)` and collapse
    /// the two into one — which is §1 inverted.
    #[test]
    fn a_uid_unknown_to_the_index_can_still_only_be_claimed_once() {
        let snap = Snapshot {
            complete: true,
            observed: vec![
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "a.md".into(),
                    revision: rev("r1"),
                },
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "b.md".into(),
                    revision: rev("r1"),
                },
            ],
            ..Default::default()
        };
        let out = resolve_identity(&snap, &IndexView::default(), clock(0));
        assert!(
            out.contains(&Outcome::Adopt {
                path: "a.md".into()
            }),
            "the first path keeps the uid, got {out:?}"
        );
        assert!(
            out.contains(&Outcome::PendingCopy {
                source: uid(1),
                path: "b.md".into()
            }),
            "the second path must not claim the same uid, got {out:?}"
        );
    }

    /// §5: "closes the everyday failure where a rename delivered mid-sync
    /// (create lands before delete) is read as a duplicate and permanently
    /// renumbered." A copy is a first observation like any other.
    #[test]
    fn a_copy_waits_out_the_grace_period_before_it_is_given_an_identity() {
        let snap = Snapshot {
            complete: true,
            observed: vec![
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "a.md".into(),
                    revision: rev("r1"),
                },
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "b.md".into(),
                    revision: rev("r2"),
                },
            ],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));

        let out = resolve_identity(&snap, &idx, clock(1_000));
        assert!(
            out.contains(&Outcome::PendingCopy {
                source: uid(1),
                path: "b.md".into()
            }),
            "no file may be written on first observation, got {out:?}"
        );

        idx.pending.insert("b.md".into(), (rev("r2"), 1_000));
        let out = resolve_identity(&snap, &idx, clock(61_001));
        assert!(
            out.contains(&Outcome::Copy {
                source: uid(1),
                path: "b.md".into()
            }),
            "the copy must be adopted once the grace period elapses, got {out:?}"
        );
    }

    #[test]
    fn one_uid_at_two_new_paths_is_a_rename_plus_a_copy() {
        // Both destinations are new; the old path is gone entirely. This
        // must not become two `Rename`s for the same uid.
        let snap = Snapshot {
            complete: true,
            observed: vec![
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "b.md".into(),
                    revision: rev("r1"),
                },
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "c.md".into(),
                    revision: rev("r1"),
                },
            ],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        let out = resolve_identity(&snap, &idx, clock(0));
        assert_eq!(
            out.iter()
                .filter(|o| matches!(o, Outcome::Rename { .. }))
                .count(),
            1
        );
        assert_eq!(
            out.iter()
                .filter(|o| matches!(o, Outcome::PendingCopy { .. }))
                .count(),
            1
        );
        // Pin *which* path wins: the lexicographically smaller one, not
        // whichever happened to be observed first.
        assert!(out.contains(&Outcome::Rename {
            uid: uid(1),
            to: "b.md".into()
        }));
        assert!(out.contains(&Outcome::PendingCopy {
            source: uid(1),
            path: "c.md".into()
        }));
    }

    #[test]
    fn rename_destination_is_independent_of_observed_order() {
        // Same scenario as `one_uid_at_two_new_paths_is_a_rename_plus_a_copy`,
        // run with the two observations in both orders. Two machines walking
        // the same directory in different (readdir) orders must compute the
        // same verdict: b.md always wins the Rename slot.
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));

        let forward = Snapshot {
            complete: true,
            observed: vec![
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "b.md".into(),
                    revision: rev("r1"),
                },
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "c.md".into(),
                    revision: rev("r1"),
                },
            ],
            ..Default::default()
        };
        let reversed = Snapshot {
            complete: true,
            observed: vec![
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "c.md".into(),
                    revision: rev("r1"),
                },
                Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(1)),
                    path: "b.md".into(),
                    revision: rev("r1"),
                },
            ],
            ..Default::default()
        };

        let mut out_forward = resolve_identity(&forward, &idx, clock(0));
        let mut out_reversed = resolve_identity(&reversed, &idx, clock(0));
        out_forward.sort_by_key(|o| format!("{o:?}"));
        out_reversed.sort_by_key(|o| format!("{o:?}"));

        assert_eq!(out_forward, out_reversed);
        assert!(out_forward.contains(&Outcome::Rename {
            uid: uid(1),
            to: "b.md".into()
        }));
    }

    #[test]
    fn absent_uid_in_a_complete_snapshot_is_pending_deletion_first() {
        let snap = Snapshot {
            complete: true,
            observed: vec![],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        let out = resolve_identity(&snap, &idx, clock(0));
        assert_eq!(out, vec![Outcome::PendingDeletion { uid: uid(1) }]);
    }

    #[test]
    fn deletion_confirms_only_after_the_grace_period() {
        let snap = Snapshot {
            complete: true,
            observed: vec![],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.pending_deletions.insert(uid(1), 0);
        let out = resolve_identity(&snap, &idx, clock(60_001));
        assert_eq!(out, vec![Outcome::Delete { uid: uid(1) }]);
    }

    #[test]
    fn immediate_deletion_deletes_a_freshly_absent_uid_at_once() {
        let snap = Snapshot {
            complete: true,
            observed: vec![],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        // No `pending_deletions` record yet — this is the first time the
        // uid is observed absent.
        let out = resolve_identity(&snap, &idx, undo_clock(0));
        assert_eq!(out, vec![Outcome::Delete { uid: uid(1) }]);
    }

    #[test]
    fn immediate_deletion_does_not_disturb_an_already_pending_uid() {
        let snap = Snapshot {
            complete: true,
            observed: vec![],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        // Already mid grace period for a reason unrelated to this pass.
        idx.pending_deletions.insert(uid(1), 0);
        let out = resolve_identity(&snap, &idx, undo_clock(1_000));
        assert_eq!(
            out,
            vec![Outcome::PendingDeletion { uid: uid(1) }],
            "an existing pending-deletion record must not be short-circuited by an unrelated undo"
        );
    }

    #[test]
    fn incomplete_snapshot_never_deletes() {
        let snap = Snapshot {
            complete: false,
            observed: vec![],
            ..Default::default()
        };
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.pending_deletions.insert(uid(1), 0);
        let out = resolve_identity(&snap, &idx, clock(60_001));
        assert_eq!(
            out,
            vec![Outcome::ScanRejected {
                reason: RejectReason::Incomplete
            }]
        );
    }

    #[test]
    fn incomplete_snapshot_discards_even_valid_updates() {
        // uid(1) is present with a changed revision — an ordinary, valid
        // Update on its own. uid(2) is absent from an incomplete snapshot.
        // Rejection must be wholesale: the valid Update is discarded too.
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.entries.push(seen(uid(2), "b.md"));
        let snap = Snapshot {
            complete: false,
            observed: vec![Observed {
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
                uid: Some(uid(1)),
                path: "a.md".into(),
                revision: rev("r2"),
            }],
            ..Default::default()
        };
        let out = resolve_identity(&snap, &idx, clock(0));
        assert_eq!(
            out,
            vec![Outcome::ScanRejected {
                reason: RejectReason::Incomplete
            }]
        );
        assert!(!out.iter().any(|o| matches!(o, Outcome::Update { .. })));
    }

    #[test]
    fn large_proportional_drop_rejects_the_whole_scan() {
        // 40 known, 4 observed: 90% drop, well over both thresholds.
        let mut idx = IndexView::default();
        for n in 0..40 {
            idx.entries.push(seen(uid(n), &format!("t{n}.md")));
        }
        let snap = Snapshot {
            complete: true,
            observed: (0..4)
                .map(|n| Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(n)),
                    path: format!("t{n}.md"),
                    revision: rev("r1"),
                })
                .collect(),
            ..Default::default()
        };
        let out = resolve_identity(&snap, &idx, clock(0));
        assert_eq!(
            out,
            vec![Outcome::ScanRejected {
                reason: RejectReason::SuspectedIncompleteScan
            }]
        );
    }

    #[test]
    fn duplicate_paths_do_not_mask_a_mass_deletion() {
        // 40 known, only 7 genuinely survive (33 gone — an 82.5% real drop).
        // One survivor, uid(0), is additionally duplicated to 28 extra live
        // paths — ordinary copying, not an attack. The guard must count
        // distinct known uids covered by the snapshot, not observed rows:
        // 35 rows cover only 7 distinct known uids.
        let mut idx = IndexView::default();
        for n in 0..40 {
            idx.entries.push(seen(uid(n), &format!("t{n}.md")));
        }
        let mut observed: Vec<Observed> = (0..7)
            .map(|n| Observed {
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
                uid: Some(uid(n)),
                path: format!("t{n}.md"),
                revision: rev("r1"),
            })
            .collect();
        observed.extend((0..28).map(|n| Observed {
            unsafe_dependency_target: false,
            unidentified_dependencies: Vec::new(),
            uid: Some(uid(0)),
            path: format!("dup{n}.md"),
            revision: rev("r1"),
        }));
        let snap = Snapshot {
            complete: true,
            observed,
            ..Default::default()
        };
        let out = resolve_identity(&snap, &idx, clock(0));
        assert_eq!(
            out,
            vec![Outcome::ScanRejected {
                reason: RejectReason::SuspectedIncompleteScan
            }]
        );
    }

    #[test]
    fn small_deletions_always_pass_the_threshold() {
        // 40 known, 37 observed: 7.5% and 3 tasks — under both limits.
        let mut idx = IndexView::default();
        for n in 0..40 {
            idx.entries.push(seen(uid(n), &format!("t{n}.md")));
        }
        let snap = Snapshot {
            complete: true,
            observed: (0..37)
                .map(|n| Observed {
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                    uid: Some(uid(n)),
                    path: format!("t{n}.md"),
                    revision: rev("r1"),
                })
                .collect(),
            ..Default::default()
        };
        let out = resolve_identity(&snap, &idx, clock(0));
        assert_eq!(
            out.iter()
                .filter(|o| matches!(o, Outcome::PendingDeletion { .. }))
                .count(),
            3
        );
    }

    #[test]
    fn unreadable_indexed_path_rejects_scan_even_when_uid_appears_in_copy() {
        let idx = IndexView {
            entries: vec![seen(uid(1), "task.md")],
            ..Default::default()
        };
        let snap = Snapshot {
            complete: false,
            observed: vec![Observed {
                uid: Some(uid(1)),
                path: "a-copy.md".into(),
                revision: rev("r1"),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            }],
            unreadable: vec!["task.md".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&snap, &idx, clock(120_000)),
            vec![Outcome::ScanRejected {
                reason: RejectReason::Incomplete,
            }]
        );
    }

    #[test]
    fn resolve_identity_accepting_deletes_only_accepted_without_grace_and_keeps_guard_for_others() {
        let idx = IndexView {
            entries: (1..=20)
                .map(|i| seen(uid(i), &format!("t{i}.md")))
                .collect(),
            ..Default::default()
        };
        let snap = Snapshot {
            complete: true,
            observed: (7..=20)
                .map(|i| Observed {
                    uid: Some(uid(i)),
                    path: format!("t{i}.md"),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                })
                .collect(),
            ..Default::default()
        };
        let accepted: BTreeSet<TaskUid> = (1..=6).map(uid).collect();
        let out = resolve_identity_accepting(&snap, &idx, clock(0), &accepted);
        assert_eq!(
            out.iter()
                .filter(|o| matches!(o, Outcome::Delete { .. }))
                .count(),
            6
        );
        assert_eq!(
            out.iter()
                .filter(|o| matches!(o, Outcome::Update { .. }))
                .count(),
            14
        );

        let extra_missing_snap = Snapshot {
            complete: true,
            observed: (13..=20)
                .map(|i| Observed {
                    uid: Some(uid(i)),
                    path: format!("t{i}.md"),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            resolve_identity_accepting(&extra_missing_snap, &idx, clock(0), &accepted),
            vec![Outcome::ScanRejected {
                reason: RejectReason::SuspectedIncompleteScan,
            }]
        );

        let one_extra_missing_snap = Snapshot {
            complete: true,
            observed: (8..=20)
                .map(|i| Observed {
                    uid: Some(uid(i)),
                    path: format!("t{i}.md"),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                })
                .collect(),
            ..Default::default()
        };
        let one_extra_out =
            resolve_identity_accepting(&one_extra_missing_snap, &idx, clock(0), &accepted);
        assert_eq!(
            one_extra_out
                .iter()
                .filter(|o| matches!(o, Outcome::Delete { .. }))
                .count(),
            6
        );
        assert!(
            one_extra_out.contains(&Outcome::PendingDeletion { uid: uid(7) }),
            "unaccepted missing task 7 must wait out grace period: {one_extra_out:?}"
        );
    }

    #[test]
    fn unreadable_known_path_stays_unchanged_and_allows_unrelated_updates() {
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.entries.push(seen(uid(2), "b.md"));
        let snap = Snapshot {
            complete: false,
            observed: vec![Observed {
                uid: Some(uid(1)),
                path: "a.md".into(),
                revision: rev("r2"),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            }],
            unreadable: vec!["b.md".into()],
            ..Default::default()
        };
        let out = resolve_identity(&snap, &idx, clock(120_000));
        assert_eq!(
            out,
            vec![
                Outcome::Update {
                    uid: uid(1),
                    path: "a.md".into(),
                },
                Outcome::Unchanged { uid: uid(2) },
            ]
        );
    }

    #[test]
    fn unmaterialised_known_path_stays_unchanged_and_allows_unrelated_updates() {
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.entries.push(seen(uid(2), "b.md"));
        let snap = Snapshot {
            complete: false,
            observed: vec![Observed {
                uid: Some(uid(1)),
                path: "a.md".into(),
                revision: rev("r2"),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            }],
            unmaterialised: vec!["b.md".into()],
            ..Default::default()
        };
        let out = resolve_identity(&snap, &idx, clock(120_000));
        assert_eq!(
            out,
            vec![
                Outcome::Update {
                    uid: uid(1),
                    path: "a.md".into(),
                },
                Outcome::Unchanged { uid: uid(2) },
            ]
        );
    }

    #[test]
    fn unreadable_known_path_still_rejects_when_another_known_task_is_missing() {
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.entries.push(seen(uid(2), "b.md"));
        idx.entries.push(seen(uid(3), "c.md"));
        let snap = Snapshot {
            complete: false,
            observed: vec![Observed {
                uid: Some(uid(1)),
                path: "a.md".into(),
                revision: rev("r2"),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            }],
            unreadable: vec!["b.md".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&snap, &idx, clock(120_000)),
            vec![Outcome::ScanRejected {
                reason: RejectReason::Incomplete,
            }]
        );
    }

    #[test]
    fn unreadable_unknown_path_rejects_when_a_known_task_is_missing() {
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.entries.push(seen(uid(2), "b.md"));
        let snap = Snapshot {
            complete: false,
            observed: vec![Observed {
                uid: Some(uid(1)),
                path: "a.md".into(),
                revision: rev("r2"),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            }],
            unreadable: vec!["renamed-b.md".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&snap, &idx, clock(120_000)),
            vec![Outcome::ScanRejected {
                reason: RejectReason::Incomplete,
            }]
        );
    }

    #[test]
    fn unmaterialised_indexed_path_rejects_scan_when_uid_appears_in_copy() {
        let idx = IndexView {
            entries: vec![seen(uid(1), "task.md")],
            ..Default::default()
        };
        let snap = Snapshot {
            complete: false,
            observed: vec![Observed {
                uid: Some(uid(1)),
                path: "a-copy.md".into(),
                revision: rev("r1"),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            }],
            unmaterialised: vec!["task.md".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&snap, &idx, clock(120_000)),
            vec![Outcome::ScanRejected {
                reason: RejectReason::Incomplete,
            }]
        );
    }

    #[test]
    fn unreadable_known_path_never_confirms_pending_or_immediate_deletion() {
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.entries.push(seen(uid(2), "b.md"));
        idx.pending_deletions.insert(uid(2), 0);
        let snap = Snapshot {
            complete: false,
            observed: vec![Observed {
                uid: Some(uid(1)),
                path: "a.md".into(),
                revision: rev("r1"),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            }],
            unreadable: vec!["b.md".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&snap, &idx, clock(120_000)),
            vec![
                Outcome::Update {
                    uid: uid(1),
                    path: "a.md".into(),
                },
                Outcome::Unchanged { uid: uid(2) },
            ]
        );
        assert_eq!(
            resolve_identity(&snap, &idx, undo_clock(120_000)),
            vec![
                Outcome::Update {
                    uid: uid(1),
                    path: "a.md".into(),
                },
                Outcome::Unchanged { uid: uid(2) },
            ]
        );
    }

    #[test]
    fn unreadable_known_path_allows_unrelated_rename_and_copy_without_reassignment() {
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.entries.push(seen(uid(2), "b.md"));
        idx.entries.push(seen(uid(3), "c.md"));
        let snap = Snapshot {
            complete: false,
            observed: vec![
                Observed {
                    uid: Some(uid(1)),
                    path: "a-renamed.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(3)),
                    path: "c.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(3)),
                    path: "c-copy.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
            ],
            unreadable: vec!["b.md".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&snap, &idx, clock(0)),
            vec![
                Outcome::Rename {
                    uid: uid(1),
                    to: "a-renamed.md".into(),
                },
                Outcome::PendingCopy {
                    source: uid(3),
                    path: "c-copy.md".into(),
                },
                Outcome::Update {
                    uid: uid(3),
                    path: "c.md".into(),
                },
                Outcome::Unchanged { uid: uid(2) },
            ]
        );
    }

    #[test]
    fn many_unreadable_known_paths_stay_unchanged_while_real_mass_drop_still_rejects() {
        let idx = IndexView {
            entries: (1..=20)
                .map(|i| seen(uid(i), &format!("t{i}.md")))
                .collect(),
            ..Default::default()
        };
        let all_accounted = Snapshot {
            complete: false,
            observed: (1..=10)
                .map(|i| Observed {
                    uid: Some(uid(i)),
                    path: format!("t{i}.md"),
                    revision: rev("r2"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                })
                .collect(),
            unreadable: (11..=15).map(|i| format!("t{i}.md")).collect(),
            unmaterialised: (16..=20).map(|i| format!("t{i}.md")).collect(),
            ..Default::default()
        };
        let out = resolve_identity(&all_accounted, &idx, clock(120_000));
        assert_eq!(
            out.iter()
                .filter(|o| matches!(o, Outcome::Update { .. }))
                .count(),
            10
        );
        assert_eq!(
            out.iter()
                .filter(|o| matches!(o, Outcome::Unchanged { .. }))
                .count(),
            10
        );

        let real_drop = Snapshot {
            complete: false,
            observed: (1..=9)
                .map(|i| Observed {
                    uid: Some(uid(i)),
                    path: format!("t{i}.md"),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                })
                .collect(),
            unreadable: vec!["t10.md".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&real_drop, &idx, clock(0)),
            vec![Outcome::ScanRejected {
                reason: RejectReason::SuspectedIncompleteScan,
            }]
        );
    }

    #[test]
    fn replaced_path_under_incomplete_scan_and_inconsistent_path_both_reject() {
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.entries.push(seen(uid(2), "b.md"));

        let replaced = Snapshot {
            complete: false,
            observed: vec![
                Observed {
                    uid: Some(uid(1)),
                    path: "a.md".into(),
                    revision: rev("r2"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: None,
                    path: "b.md".into(),
                    revision: rev("r9"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
            ],
            unreadable: vec!["other.md".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&replaced, &idx, clock(120_000)),
            vec![Outcome::ScanRejected {
                reason: RejectReason::Incomplete,
            }]
        );

        let inconsistent = Snapshot {
            complete: false,
            observed: vec![
                Observed {
                    uid: Some(uid(1)),
                    path: "a.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: None,
                    path: "b.md".into(),
                    revision: rev("r9"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
            ],
            unreadable: vec!["b.md".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&inconsistent, &idx, clock(120_000)),
            vec![Outcome::ScanRejected {
                reason: RejectReason::Incomplete,
            }]
        );
    }

    #[test]
    fn moved_task_whose_old_path_is_reused_by_another_task_is_renamed_not_copied() {
        let mut idx = IndexView::default();
        idx.entries.push(seen(uid(1), "a.md"));
        idx.entries.push(seen(uid(2), "b.md"));
        idx.entries.push(seen(uid(3), "c.md"));

        let complete_reused = Snapshot {
            complete: true,
            observed: vec![
                Observed {
                    uid: Some(uid(3)),
                    path: "a.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(2)),
                    path: "b.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(1)),
                    path: "moved.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&complete_reused, &idx, clock(120_000)),
            vec![
                Outcome::Rename {
                    uid: uid(3),
                    to: "a.md".into(),
                },
                Outcome::Update {
                    uid: uid(2),
                    path: "b.md".into(),
                },
                Outcome::Rename {
                    uid: uid(1),
                    to: "moved.md".into(),
                },
            ]
        );

        let incomplete_reused = Snapshot {
            complete: false,
            observed: vec![
                Observed {
                    uid: Some(uid(3)),
                    path: "a.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(1)),
                    path: "moved.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
            ],
            unreadable: vec!["b.md".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&incomplete_reused, &idx, clock(120_000)),
            vec![
                Outcome::Rename {
                    uid: uid(3),
                    to: "a.md".into(),
                },
                Outcome::Rename {
                    uid: uid(1),
                    to: "moved.md".into(),
                },
                Outcome::Unchanged { uid: uid(2) },
            ]
        );

        let reused_with_two_new_paths = Snapshot {
            complete: true,
            observed: vec![
                Observed {
                    uid: None,
                    path: "a.md".into(),
                    revision: rev("r9"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(2)),
                    path: "b.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(3)),
                    path: "c.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(1)),
                    path: "moved-z.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(1)),
                    path: "moved-a.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
            ],
            ..Default::default()
        };
        let dup_out = resolve_identity(&reused_with_two_new_paths, &idx, clock(0));
        assert!(dup_out.contains(&Outcome::Rename {
            uid: uid(1),
            to: "moved-a.md".into(),
        }));
        assert!(dup_out.contains(&Outcome::PendingCopy {
            source: uid(1),
            path: "moved-z.md".into(),
        }));

        let idx_z = IndexView {
            entries: vec![seen(uid(1), "z-orig.md")],
            ..Default::default()
        };
        let copy_sorts_before_orig = Snapshot {
            complete: true,
            observed: vec![
                Observed {
                    uid: Some(uid(1)),
                    path: "a-copy.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(1)),
                    path: "z-orig.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&copy_sorts_before_orig, &idx_z, clock(0)),
            vec![
                Outcome::PendingCopy {
                    source: uid(1),
                    path: "a-copy.md".into(),
                },
                Outcome::Update {
                    uid: uid(1),
                    path: "z-orig.md".into(),
                },
            ]
        );
    }

    #[test]
    fn filtered_entries_drop_without_deletion_large_drop_or_incomplete_rejection() {
        let filter = TaskPathFilter::compile(&[], &["archive/**".into()]).unwrap();
        let idx = IndexView {
            entries: (1..=10)
                .map(|i| {
                    let path = if i <= 8 {
                        format!("archive/t{i}.md")
                    } else {
                        format!("tasks/t{i}.md")
                    };
                    seen(uid(i), &path)
                })
                .collect(),
            ..Default::default()
        };
        let snap = Snapshot {
            complete: false,
            observed: vec![
                Observed {
                    uid: Some(uid(9)),
                    path: "tasks/t9.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
                Observed {
                    uid: Some(uid(10)),
                    path: "tasks/t10.md".into(),
                    revision: rev("r1"),
                    unsafe_dependency_target: false,
                    unidentified_dependencies: Vec::new(),
                },
            ],
            unreadable: vec!["tasks/other-unreadable.md".into()],
            path_filter: Some(filter),
            ..Default::default()
        };
        let out = resolve_identity(&snap, &idx, clock(0));
        assert_eq!(
            out.iter()
                .filter(|o| matches!(o, Outcome::Filtered { .. }))
                .count(),
            8
        );
        assert_eq!(
            out.iter()
                .filter(|o| matches!(o, Outcome::Update { .. }))
                .count(),
            2
        );
        assert!(!out.iter().any(|o| matches!(
            o,
            Outcome::PendingDeletion { .. } | Outcome::Delete { .. } | Outcome::ScanRejected { .. }
        )));
    }

    #[test]
    fn filtered_and_unreadable_known_paths_coexist_without_rejecting() {
        let filter = TaskPathFilter::compile(&[], &["archive/**".into()]).unwrap();
        let idx = IndexView {
            entries: vec![
                seen(uid(1), "tasks/a.md"),
                seen(uid(2), "tasks/b.md"),
                seen(uid(3), "archive/c.md"),
            ],
            ..Default::default()
        };
        let snap = Snapshot {
            complete: false,
            observed: vec![Observed {
                uid: Some(uid(1)),
                path: "tasks/a.md".into(),
                revision: rev("r2"),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            }],
            unreadable: vec!["tasks/b.md".into()],
            path_filter: Some(filter),
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&snap, &idx, clock(120_000)),
            vec![
                Outcome::Update {
                    uid: uid(1),
                    path: "tasks/a.md".into(),
                },
                Outcome::Unchanged { uid: uid(2) },
                Outcome::Filtered { uid: uid(3) },
            ]
        );
    }

    #[test]
    fn task_moved_from_excluded_path_to_included_path_is_a_rename() {
        let filter =
            TaskPathFilter::compile(&["tasks/**/*.md".into()], &["archive/**".into()]).unwrap();
        let idx = IndexView {
            entries: vec![seen(uid(1), "archive/t1.md")],
            ..Default::default()
        };
        let snap = Snapshot {
            complete: true,
            observed: vec![Observed {
                uid: Some(uid(1)),
                path: "tasks/t1.md".into(),
                revision: rev("r1"),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            }],
            path_filter: Some(filter),
            ..Default::default()
        };
        assert_eq!(
            resolve_identity(&snap, &idx, clock(0)),
            vec![Outcome::Rename {
                uid: uid(1),
                to: "tasks/t1.md".into(),
            }]
        );
    }
}
