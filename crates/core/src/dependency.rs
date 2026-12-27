use crate::{Task, TaskUid};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub uid: String,
    pub project: Option<String>,
    pub key: Option<String>,
    pub title: Option<String>,
    pub state: Option<String>,
    pub reason: Option<&'static str>,
}

pub struct ForeignTask<'a> {
    pub project: &'a str,
    pub task: &'a Task,
    pub terminal: &'a [String],
}

struct GraphNode<'a> {
    project: Option<&'a str>,
    task: &'a Task,
    terminal: &'a [String],
}

pub struct DependencyGraph<'a> {
    tasks: BTreeMap<String, GraphNode<'a>>,
    ambiguous: BTreeSet<String>,
    unsafe_uids: BTreeSet<String>,
    foreign_errors: BTreeMap<String, (Option<String>, &'static str)>,
    missing_reason: &'static str,
    invalid: BTreeMap<String, &'static str>,
}

fn canonical_uid(raw: &str) -> Option<String> {
    TaskUid::parse(raw).map(|uid| uid.as_str().to_string())
}

impl<'a> DependencyGraph<'a> {
    pub fn new(
        tasks: impl Iterator<Item = &'a Task>,
        terminal: &'a [String],
        unsafe_uids: &'a BTreeSet<String>,
    ) -> Self {
        Self::with_foreign(
            tasks,
            terminal,
            unsafe_uids,
            std::iter::empty(),
            std::iter::empty(),
            BTreeMap::new(),
            "missing",
        )
    }

    pub fn with_foreign(
        tasks: impl Iterator<Item = &'a Task>,
        terminal: &'a [String],
        unsafe_uids: &'a BTreeSet<String>,
        foreign_tasks: impl Iterator<Item = ForeignTask<'a>>,
        foreign_unsafe_uids: impl Iterator<Item = &'a str>,
        foreign_errors: BTreeMap<String, (Option<String>, &'static str)>,
        missing_reason: &'static str,
    ) -> Self {
        let mut by_uid = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for task in tasks {
            let uid = task.uid.as_str().to_string();
            let node = GraphNode {
                project: None,
                task,
                terminal,
            };
            if by_uid.insert(uid.clone(), node).is_some() {
                ambiguous.insert(uid);
            }
        }
        for foreign in foreign_tasks {
            let uid = foreign.task.uid.as_str().to_string();
            let node = GraphNode {
                project: Some(foreign.project),
                task: foreign.task,
                terminal: foreign.terminal,
            };
            if by_uid.insert(uid.clone(), node).is_some() {
                ambiguous.insert(uid);
            }
        }
        let mut combined_unsafe = unsafe_uids.clone();
        combined_unsafe.extend(foreign_unsafe_uids.map(str::to_string));
        let mut graph = Self {
            tasks: by_uid,
            ambiguous,
            unsafe_uids: combined_unsafe,
            foreign_errors,
            missing_reason,
            invalid: BTreeMap::new(),
        };
        graph.invalid = graph.invalid_graph();
        graph
    }

    fn invalid_graph(&self) -> BTreeMap<String, &'static str> {
        let mut remaining = BTreeMap::new();
        let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut invalid = BTreeMap::new();
        for (uid, node) in &self.tasks {
            remaining.insert(uid.clone(), node.task.depends_on.len());
            if self.ambiguous.contains(uid) {
                invalid.insert(uid.clone(), "ambiguous_uid");
            } else if self.unsafe_uids.contains(uid) {
                invalid.insert(uid.clone(), "invalid_dependency");
            }
            for raw in &node.task.depends_on {
                match canonical_uid(raw) {
                    Some(target)
                        if self.tasks.contains_key(&target)
                            && !self.foreign_errors.contains_key(&target) =>
                    {
                        dependents.entry(target).or_default().push(uid.clone());
                    }
                    _ => {
                        invalid.insert(uid.clone(), "invalid_dependency");
                    }
                }
            }
        }
        let mut queue: VecDeque<_> = invalid.keys().cloned().collect();
        while let Some(uid) = queue.pop_front() {
            for dependent in dependents.get(&uid).into_iter().flatten() {
                if !invalid.contains_key(dependent) {
                    invalid.insert(dependent.clone(), "invalid_dependency");
                    queue.push_back(dependent.clone());
                }
            }
        }
        let mut queue: VecDeque<_> = remaining
            .iter()
            .filter(|(uid, count)| **count == 0 && !invalid.contains_key(*uid))
            .map(|(uid, _)| uid.clone())
            .collect();
        while let Some(uid) = queue.pop_front() {
            remaining.remove(&uid);
            for dependent in dependents.get(&uid).into_iter().flatten() {
                if let Some(count) = remaining.get_mut(dependent) {
                    *count -= 1;
                    if *count == 0 && !invalid.contains_key(dependent) {
                        queue.push_back(dependent.clone());
                    }
                }
            }
        }
        for uid in remaining.into_keys() {
            invalid.entry(uid).or_insert("cycle");
        }
        invalid
    }

    pub fn links(&self, uid: &str) -> Option<&[String]> {
        self.tasks
            .get(uid)
            .filter(|_| !self.ambiguous.contains(uid))
            .map(|node| node.task.depends_on.as_slice())
    }

    pub fn contains(&self, uid: &str) -> bool {
        self.tasks.contains_key(uid)
            && !self.ambiguous.contains(uid)
            && !self.unsafe_uids.contains(uid)
    }

    pub fn invalid_reason(&self, uid: &str) -> Option<&'static str> {
        self.invalid.get(uid).copied()
    }

    pub fn is_terminal(&self, uid: &str) -> bool {
        self.tasks
            .get(uid)
            .is_some_and(|node| node.terminal.contains(&node.task.state))
    }

    pub fn invalid_only_due_to_missing(&self, uid: &str) -> bool {
        let mut visiting = BTreeSet::new();
        let mut memo = BTreeMap::new();
        self.check_only_missing(uid, &mut visiting, &mut memo)
    }

    fn is_remote_unknown_reason(reason: &str) -> bool {
        matches!(
            reason,
            "missing"
                | "not_loaded_yet"
                | "not_found_in_source"
                | "unreadable_project"
                | "incomplete_snapshot"
        )
    }

    fn check_only_missing(
        &self,
        uid: &str,
        visiting: &mut BTreeSet<String>,
        memo: &mut BTreeMap<String, bool>,
    ) -> bool {
        if let Some(&cached) = memo.get(uid) {
            return cached;
        }
        let Some(node) = self.tasks.get(uid) else {
            return self.foreign_errors.get(uid).map_or_else(
                || Self::is_remote_unknown_reason(self.missing_reason),
                |(_, r)| Self::is_remote_unknown_reason(r),
            );
        };
        if self.ambiguous.contains(uid) || self.unsafe_uids.contains(uid) {
            memo.insert(uid.to_string(), false);
            return false;
        }
        if !visiting.insert(uid.to_string()) {
            return false;
        }
        let ok = node.task.depends_on.iter().all(|raw| {
            let Some(target) = canonical_uid(raw) else {
                return false;
            };
            if let Some((_, reason)) = self.foreign_errors.get(&target) {
                return Self::is_remote_unknown_reason(reason);
            }
            match self.tasks.get(&target) {
                None => Self::is_remote_unknown_reason(self.missing_reason),
                Some(_) => self.check_only_missing(&target, visiting, memo),
            }
        });
        visiting.remove(uid);
        memo.insert(uid.to_string(), ok);
        ok
    }

    pub fn direct(&self, links: &[String]) -> Vec<Dependency> {
        links
            .iter()
            .map(|raw| {
                let uid = canonical_uid(raw);
                if let Some(uid_str) = uid.as_deref()
                    && let Some((project, reason)) = self.foreign_errors.get(uid_str)
                {
                    return Dependency {
                        uid: uid_str.to_string(),
                        project: project.clone(),
                        key: None,
                        title: None,
                        state: None,
                        reason: Some(reason),
                    };
                }
                let node = uid.as_ref().and_then(|uid| self.tasks.get(uid));
                let reason = match (&uid, node) {
                    (None, _) => Some("invalid_uid"),
                    (Some(_), None) => Some(self.missing_reason),
                    (Some(uid), Some(node)) => self.invalid_reason(uid).or_else(|| {
                        (!node.terminal.contains(&node.task.state)).then_some("unfinished")
                    }),
                };
                let visible = node.filter(|n| !self.ambiguous.contains(n.task.uid.as_str()));
                Dependency {
                    uid: uid.unwrap_or_else(|| raw.clone()),
                    project: visible.and_then(|n| n.project.map(str::to_string)),
                    key: visible.map(|n| n.task.key.to_string()),
                    title: visible.map(|n| n.task.title.clone()),
                    state: visible.map(|n| n.task.state.clone()),
                    reason,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TaskKey, TaskUid};

    fn make_task(uid: &TaskUid, num: u32, deps: Vec<String>) -> Task {
        Task {
            uid: uid.clone(),
            key: TaskKey {
                prefix: "T".into(),
                number: num,
            },
            title: format!("Task {num}"),
            state: "done".into(),
            priority: crate::Priority::Normal,
            tags: Vec::new(),
            due: None,
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            depends_on: deps,
            parent: None,
            fields: BTreeMap::new(),
            body: String::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
        }
    }

    #[test]
    fn invalid_only_due_to_missing_handles_30_layer_diamond() {
        let missing = TaskUid::generate();
        let mut tasks = Vec::new();
        let mut prev_pair: Vec<TaskUid> = vec![missing.clone()];
        let mut num = 1u32;
        for _ in 0..30 {
            let a = TaskUid::generate();
            let b = TaskUid::generate();
            let deps: Vec<String> = prev_pair.iter().map(|u| u.as_str().to_string()).collect();
            tasks.push(make_task(&a, num, deps.clone()));
            num += 1;
            tasks.push(make_task(&b, num, deps));
            num += 1;
            prev_pair = vec![a, b];
        }
        let top = TaskUid::generate();
        tasks.push(make_task(
            &top,
            num,
            prev_pair.iter().map(|u| u.as_str().to_string()).collect(),
        ));
        let terminal = vec!["done".to_string()];
        let unsafe_uids = BTreeSet::new();
        let graph = DependencyGraph::new(tasks.iter(), &terminal, &unsafe_uids);
        assert!(graph.invalid_only_due_to_missing(top.as_str()));
    }
}
