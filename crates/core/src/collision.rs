use crate::canonical::canonical_projection;
use crate::model::{Task, TaskKey, TaskUid};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct Candidate {
    pub task: Task,
    /// Backend-relative path, `/`-separated and NFC-normalised by the caller.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Resolution {
    pub path: String,
    /// `None` means the candidate keeps the key it already had.
    pub new_key: Option<TaskKey>,
    pub renumbered_from: Option<TaskKey>,
}

#[derive(Debug, Clone)]
pub struct UnresolvedGroup {
    pub key: TaskKey,
    /// Highest number already spoken for when this group was reached, so the
    /// caller can say how many were actually left rather than claiming none.
    pub floor: u32,
    pub members: Vec<Candidate>,
}

#[derive(Debug, Clone, Default)]
pub struct CollisionOutcome {
    pub resolutions: Vec<Resolution>,
    pub unresolved: Vec<UnresolvedGroup>,
}

/// Order-independent resolution of duplicate keys across a complete scan.
/// `high_water` is the highest key number ever allocated for this project.
/// The counter's floor is the greater of `high_water` and the maximum key
/// number present in `candidates`, so renumbering can never collide with a
/// key already visible in this batch. Spec §5.
///
/// `assigned` holds the numbers earlier passes gave to losers whose file has not
/// been rewritten yet. A loser keeps its number, and nobody else is given it.
/// The caller leaves out a number that a task now holds.
///
/// Partial by design: a group with no numbers left for its losers is reported
/// in `unresolved` and spends nothing, rather than aborting the whole call.
/// It spending nothing is what frees those numbers, so a later group can be
/// given a number it could not otherwise have had. Each group is measured
/// against the same unadvanced counter, so more than one can go unresolved.
pub fn resolve_collisions(
    candidates: Vec<Candidate>,
    high_water: u32,
    assigned: &BTreeMap<TaskUid, u32>,
) -> CollisionOutcome {
    resolve_collisions_preserving(candidates, high_water, assigned, |_| false)
}

pub fn resolve_collisions_preserving(
    candidates: Vec<Candidate>,
    high_water: u32,
    assigned: &BTreeMap<TaskUid, u32>,
    keep: impl Fn(&Task) -> bool,
) -> CollisionOutcome {
    let observed_max = candidates
        .iter()
        .map(|c| c.task.key.number)
        .max()
        .unwrap_or(0);
    let last_assigned = assigned.values().copied().max().unwrap_or(0);
    let mut next = high_water.max(observed_max).max(last_assigned);

    // Ordered by key, not insertion: near the ceiling the running budget
    // decides which groups fit, so insertion order would reach the candidates.
    let mut groups: BTreeMap<TaskKey, Vec<Candidate>> = BTreeMap::new();
    for c in candidates {
        groups.entry(c.task.key.clone()).or_default().push(c);
    }

    let mut out = CollisionOutcome::default();

    for (key, mut group) in groups {
        if group.len() == 1 {
            out.resolutions.push(Resolution {
                path: group.remove(0).path,
                new_key: None,
                renumbered_from: None,
            });
            continue;
        }
        group.sort_by(|a, b| {
            (!keep(&a.task))
                .cmp(&!keep(&b.task))
                .then_with(|| a.task.created.cmp(&b.task.created))
                .then_with(|| canonical_projection(&a.task).cmp(&canonical_projection(&b.task)))
                .then_with(|| a.path.cmp(&b.path))
        });
        // Whole group or none of it: numbering some of the losers leaves the
        // key duplicated anyway and spends numbers a later group could use.
        let unnumbered = group[1..]
            .iter()
            .filter(|c| !assigned.contains_key(&c.task.uid))
            .count();
        if unnumbered as u64 > u64::from(u32::MAX - next) {
            out.unresolved.push(UnresolvedGroup {
                key,
                floor: next,
                members: group,
            });
            continue;
        }
        let mut it = group.into_iter();
        if let Some(keeper) = it.next() {
            out.resolutions.push(Resolution {
                path: keeper.path,
                new_key: None,
                renumbered_from: None,
            });
        }
        for loser in it {
            let number = assigned.get(&loser.task.uid).copied().unwrap_or_else(|| {
                next = next.checked_add(1).expect("group budget checked above");
                next
            });
            out.resolutions.push(Resolution {
                path: loser.path,
                new_key: Some(TaskKey::new(key.prefix.clone(), number)),
                renumbered_from: Some(key.clone()),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    use std::collections::BTreeMap;

    fn cand(key: u32, created_s: i64, path: &str, body: &str) -> Candidate {
        Candidate {
            task: Task {
                uid: TaskUid::generate(),
                key: TaskKey::new("P", key),
                title: "t".into(),
                state: "todo".into(),
                created: jiff::Timestamp::from_second(created_s).unwrap(),
                updated: jiff::Timestamp::UNIX_EPOCH,
                due: None,
                priority: Priority::Normal,
                tags: vec![],
                renumbered_from: None,
                possible_duplicate_of: None,
                depends_on: Vec::new(),
                parent: None,
                fields: BTreeMap::new(),
                body: body.into(),
            },
            path: path.into(),
        }
    }

    fn resolve_fresh(candidates: Vec<Candidate>, high_water: u32) -> CollisionOutcome {
        resolve_collisions(candidates, high_water, &BTreeMap::new())
    }

    #[test]
    fn a_number_given_earlier_is_kept_and_given_to_nobody_else() {
        let first = cand(4, 200, "b.md", "y");
        let second = cand(4, 300, "c.md", "z");
        let assigned = BTreeMap::from([(first.task.uid.clone(), 5)]);
        let out = settled(resolve_collisions(
            vec![
                second,
                first,
                cand(4, 100, "a.md", "x"),
                cand(6, 50, "d.md", "w"),
            ],
            4,
            &assigned,
        ));
        let number = |path: &str| {
            let found = out.iter().find(|r| r.path == path).unwrap();
            found.new_key.as_ref().map(|key| key.number)
        };
        assert_eq!(number("a.md"), None);
        assert_eq!(number("b.md"), Some(5));
        assert_eq!(number("c.md"), Some(7));
    }

    #[test]
    fn a_number_given_earlier_needs_no_room_at_the_ceiling() {
        let loser = cand(4, 200, "b.md", "y");
        let assigned = BTreeMap::from([(loser.task.uid.clone(), u32::MAX)]);
        let out = settled(resolve_collisions(
            vec![loser, cand(4, 100, "a.md", "x")],
            4,
            &assigned,
        ));
        assert_eq!(out[1].new_key, Some(TaskKey::new("P", u32::MAX)));
    }

    fn settled(out: CollisionOutcome) -> Vec<Resolution> {
        assert!(out.unresolved.is_empty(), "expected every group to fit");
        out.resolutions
    }

    #[test]
    fn no_collision_leaves_keys_untouched() {
        let out = settled(resolve_fresh(
            vec![cand(1, 10, "a.md", "x"), cand(2, 20, "b.md", "y")],
            2,
        ));
        assert!(out.iter().all(|r| r.new_key.is_none()));
    }

    #[test]
    fn earlier_created_keeps_the_key() {
        let out = settled(resolve_fresh(
            vec![cand(4, 200, "b.md", "y"), cand(4, 100, "a.md", "x")],
            4,
        ));
        let keeper = out.iter().find(|r| r.path == "a.md").unwrap();
        let loser = out.iter().find(|r| r.path == "b.md").unwrap();
        assert!(keeper.new_key.is_none());
        assert_eq!(loser.new_key, Some(TaskKey::new("P", 5)));
        assert_eq!(loser.renumbered_from, Some(TaskKey::new("P", 4)));
    }

    #[test]
    fn result_is_independent_of_input_order() {
        let a = cand(4, 100, "a.md", "x");
        let b = cand(4, 200, "b.md", "y");
        let c = cand(4, 300, "c.md", "z");
        let fwd = settled(resolve_fresh(vec![a.clone(), b.clone(), c.clone()], 4));
        let rev = settled(resolve_fresh(vec![c, b, a], 4));
        let norm = |mut v: Vec<Resolution>| {
            v.sort_by(|x, y| x.path.cmp(&y.path));
            v.into_iter()
                .map(|r| (r.path, r.new_key))
                .collect::<Vec<_>>()
        };
        assert_eq!(norm(fwd), norm(rev));
    }

    #[test]
    fn identical_timestamps_are_broken_by_content_then_path() {
        // Same created, same content: only `path` can decide. This models `cp -p`,
        // which produces byte-identical files — so both candidates share one uid,
        // not `cand()`'s freshly generated one, since `canonical_projection`
        // includes `uid` and two random uids would settle the tie before `path`
        // ever gets a say.
        let uid = TaskUid::generate();
        let mut z = cand(4, 100, "z.md", "same");
        z.task.uid = uid.clone();
        let mut a = cand(4, 100, "a.md", "same");
        a.task.uid = uid;
        let out = settled(resolve_fresh(vec![z, a], 4));
        let keeper = out.iter().find(|r| r.new_key.is_none()).unwrap();
        assert_eq!(keeper.path, "a.md");
    }

    #[test]
    fn renumbering_starts_above_the_high_water_mark() {
        let out = settled(resolve_fresh(
            vec![cand(4, 100, "a.md", "x"), cand(4, 200, "b.md", "y")],
            40,
        ));
        let loser = out.iter().find(|r| r.path == "b.md").unwrap();
        assert_eq!(loser.new_key, Some(TaskKey::new("P", 41)));
    }

    #[test]
    fn a_group_with_no_numbers_left_is_reported_unresolved() {
        let out = resolve_fresh(
            vec![cand(4, 100, "a.md", "x"), cand(4, 200, "b.md", "y")],
            u32::MAX,
        );
        assert!(out.resolutions.is_empty());
        assert_eq!(out.unresolved.len(), 1);
        assert_eq!(out.unresolved[0].key, TaskKey::new("P", 4));
        assert_eq!(out.unresolved[0].floor, u32::MAX);
        let mut paths: Vec<&str> = out.unresolved[0]
            .members
            .iter()
            .map(|m| m.path.as_str())
            .collect();
        paths.sort_unstable();
        assert_eq!(paths, ["a.md", "b.md"]);
    }

    #[test]
    fn a_group_that_fits_is_resolved_while_one_that_does_not_is_reported() {
        // Two numbers left: `P-4` needs one and gets it; `P-5` needs two.
        let out = resolve_fresh(
            vec![
                cand(4, 100, "a1.md", "x"),
                cand(4, 200, "a2.md", "y"),
                cand(5, 100, "b1.md", "p"),
                cand(5, 200, "b2.md", "q"),
                cand(5, 300, "b3.md", "r"),
            ],
            u32::MAX - 2,
        );
        let a2 = out
            .resolutions
            .iter()
            .find(|r| r.path == "a2.md")
            .expect("the group that fits is resolved");
        assert_eq!(a2.new_key, Some(TaskKey::new("P", u32::MAX - 1)));
        assert_eq!(a2.renumbered_from, Some(TaskKey::new("P", 4)));
        assert_eq!(out.unresolved.len(), 1);
        assert_eq!(out.unresolved[0].key, TaskKey::new("P", 5));
        assert_eq!(out.unresolved[0].members.len(), 3);
    }

    #[test]
    fn a_group_too_large_to_fit_spends_nothing() {
        // `P-4` needs two numbers and one is left, so `P-9`'s single loser
        // still gets it.
        let out = resolve_fresh(
            vec![
                cand(4, 100, "a1.md", "x"),
                cand(4, 200, "a2.md", "y"),
                cand(4, 300, "a3.md", "z"),
                cand(9, 100, "b1.md", "p"),
                cand(9, 200, "b2.md", "q"),
            ],
            u32::MAX - 1,
        );
        let b2 = out
            .resolutions
            .iter()
            .find(|r| r.path == "b2.md")
            .expect("the later group still fits");
        assert_eq!(b2.new_key, Some(TaskKey::new("P", u32::MAX)));
        assert_eq!(out.unresolved.len(), 1);
        assert_eq!(out.unresolved[0].key, TaskKey::new("P", 4));
    }

    #[test]
    fn a_group_that_exactly_fits_is_renumbered() {
        let out = settled(resolve_fresh(
            vec![
                cand(4, 100, "a.md", "x"),
                cand(4, 200, "b.md", "y"),
                cand(4, 300, "c.md", "z"),
            ],
            u32::MAX - 2,
        ));
        let b = out.iter().find(|r| r.path == "b.md").unwrap();
        let c = out.iter().find(|r| r.path == "c.md").unwrap();
        assert_eq!(b.new_key, Some(TaskKey::new("P", u32::MAX - 1)));
        assert_eq!(c.new_key, Some(TaskKey::new("P", u32::MAX)));
    }

    #[test]
    fn renumbering_one_below_the_largest_key_number_succeeds() {
        let out = settled(resolve_fresh(
            vec![cand(4, 100, "a.md", "x"), cand(4, 200, "b.md", "y")],
            u32::MAX - 1,
        ));
        let loser = out.iter().find(|r| r.path == "b.md").unwrap();
        assert_eq!(loser.new_key, Some(TaskKey::new("P", u32::MAX)));
    }

    #[test]
    fn result_is_independent_of_input_order_across_multiple_groups() {
        let a = cand(4, 100, "a.md", "x");
        let b = cand(4, 200, "b.md", "y");
        let c = cand(4, 300, "c.md", "z");
        let d = cand(9, 100, "d.md", "p");
        let e = cand(9, 200, "e.md", "q");

        let norm = |mut v: Vec<Resolution>| {
            v.sort_by(|x, y| x.path.cmp(&y.path));
            v.into_iter()
                .map(|r| (r.path, r.new_key))
                .collect::<Vec<_>>()
        };

        let order1 = settled(resolve_fresh(
            vec![a.clone(), b.clone(), c.clone(), d.clone(), e.clone()],
            4,
        ));
        let order2 = settled(resolve_fresh(
            vec![e.clone(), d.clone(), c.clone(), b.clone(), a.clone()],
            4,
        ));
        // Interleaved: alternates between the two groups.
        let order3 = settled(resolve_fresh(vec![d, a, e, b, c], 4));

        let n1 = norm(order1);
        assert_eq!(n1, norm(order2));
        assert_eq!(n1, norm(order3));
    }

    #[test]
    fn losers_are_renumbered_in_sorted_order() {
        let out = settled(resolve_fresh(
            vec![
                cand(4, 300, "c.md", "z"),
                cand(4, 100, "a.md", "x"),
                cand(4, 200, "b.md", "y"),
            ],
            4,
        ));
        let b = out.iter().find(|r| r.path == "b.md").unwrap();
        let c = out.iter().find(|r| r.path == "c.md").unwrap();
        assert_eq!(b.new_key, Some(TaskKey::new("P", 5)));
        assert_eq!(c.new_key, Some(TaskKey::new("P", 6)));
    }

    #[test]
    fn empty_input_and_single_candidate_are_no_ops() {
        let out = settled(resolve_fresh(vec![], 5));
        assert!(out.is_empty());

        let out = settled(resolve_fresh(vec![cand(1, 10, "a.md", "x")], 5));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].new_key, None);
    }

    #[test]
    fn renumbering_never_collides_with_a_key_already_in_the_batch() {
        let out = settled(resolve_fresh(
            vec![
                cand(4, 200, "b.md", "y"),
                cand(4, 100, "a.md", "x"),
                cand(5, 50, "live.md", "w"),
            ],
            4,
        ));
        let loser = out.iter().find(|r| r.path == "b.md").unwrap();
        assert_ne!(loser.new_key, Some(TaskKey::new("P", 5)));
        let live = out.iter().find(|r| r.path == "live.md").unwrap();
        assert_eq!(live.new_key, None);
    }
}
