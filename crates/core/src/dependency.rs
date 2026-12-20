use crate::{Task, TaskUid};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub uid: String,
    pub key: Option<String>,
    pub title: Option<String>,
    pub state: Option<String>,
    pub reason: Option<&'static str>,
}

pub struct DependencyGraph<'a> {
    tasks: BTreeMap<String, &'a Task>,
    ambiguous: BTreeSet<String>,
    unsafe_uids: &'a BTreeSet<String>,
    invalid: BTreeMap<String, &'static str>,
    terminal: &'a [String],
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
        let mut by_uid = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for task in tasks {
            let uid = task.uid.as_str().to_string();
            if by_uid.insert(uid.clone(), task).is_some() {
                ambiguous.insert(uid);
            }
        }
        let mut graph = Self {
            tasks: by_uid,
            ambiguous,
            unsafe_uids,
            invalid: BTreeMap::new(),
            terminal,
        };
        graph.invalid = graph.invalid_graph();
        graph
    }

    fn invalid_graph(&self) -> BTreeMap<String, &'static str> {
        let mut remaining = BTreeMap::new();
        let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut invalid = BTreeMap::new();
        for (uid, task) in &self.tasks {
            remaining.insert(uid.clone(), task.depends_on.len());
            if self.ambiguous.contains(uid) {
                invalid.insert(uid.clone(), "ambiguous_uid");
            } else if self.unsafe_uids.contains(uid) {
                invalid.insert(uid.clone(), "invalid_dependency");
            }
            for raw in &task.depends_on {
                match canonical_uid(raw) {
                    Some(target) if self.tasks.contains_key(&target) => {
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
            .map(|task| task.depends_on.as_slice())
    }

    pub fn contains(&self, uid: &str) -> bool {
        self.tasks.contains_key(uid)
            && !self.ambiguous.contains(uid)
            && !self.unsafe_uids.contains(uid)
    }

    pub fn invalid_reason(&self, uid: &str) -> Option<&'static str> {
        self.invalid.get(uid).copied()
    }

    pub fn direct(&self, links: &[String]) -> Vec<Dependency> {
        links
            .iter()
            .map(|raw| {
                let uid = canonical_uid(raw);
                let task = uid.as_ref().and_then(|uid| self.tasks.get(uid));
                let reason = match (&uid, task) {
                    (None, _) => Some("invalid_uid"),
                    (Some(_), None) => Some("missing"),
                    (Some(uid), Some(task)) => self
                        .invalid_reason(uid)
                        .or_else(|| (!self.terminal.contains(&task.state)).then_some("unfinished")),
                };
                let task = task.filter(|t| !self.ambiguous.contains(t.uid.as_str()));
                Dependency {
                    uid: uid.unwrap_or_else(|| raw.clone()),
                    key: task.map(|t| t.key.to_string()),
                    title: task.map(|t| t.title.clone()),
                    state: task.map(|t| t.state.clone()),
                    reason,
                }
            })
            .collect()
    }
}
