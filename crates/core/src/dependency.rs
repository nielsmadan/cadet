use crate::{Task, TaskUid};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum DependencyAuthority {
    #[default]
    Local,
    Source(String),
    RemoteProject(String),
}

impl DependencyAuthority {
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    pub fn source_name(&self) -> Option<&str> {
        match self {
            Self::Source(name) => Some(name.as_str()),
            _ => None,
        }
    }

    pub fn remote_project(&self) -> Option<&str> {
        match self {
            Self::RemoteProject(project) => Some(project.as_str()),
            _ => None,
        }
    }

    pub fn label(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::Source(name) => Some(name.as_str()),
            Self::RemoteProject(project) => Some(project.as_str()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DependencyLink {
    pub authority: DependencyAuthority,
    pub uid: TaskUid,
}

impl DependencyLink {
    pub fn new(authority: DependencyAuthority, uid: TaskUid) -> Self {
        Self { authority, uid }
    }

    pub fn local(uid: TaskUid) -> Self {
        Self::new(DependencyAuthority::Local, uid)
    }

    pub fn source(source: impl Into<String>, uid: TaskUid) -> Self {
        Self::new(DependencyAuthority::Source(source.into()), uid)
    }

    pub fn remote_project(project: impl Into<String>, uid: TaskUid) -> Self {
        Self::new(DependencyAuthority::RemoteProject(project.into()), uid)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        if let Some(rest) = raw.strip_prefix("source:") {
            let (source, uid_raw) = rest.split_once('/')?;
            if source.is_empty()
                || source.contains('/')
                || source.contains(':')
                || source.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return None;
            }
            let uid = TaskUid::parse(uid_raw)?;
            return Some(Self::source(source, uid));
        }
        if let Some(rest) = raw.strip_prefix("remote:") {
            let (project, uid_raw) = rest.rsplit_once('/')?;
            if project.is_empty()
                || project.starts_with('/')
                || project.ends_with('/')
                || project.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return None;
            }
            let uid = TaskUid::parse(uid_raw)?;
            return Some(Self::remote_project(project, uid));
        }
        TaskUid::parse(raw).map(Self::local)
    }

    pub fn parse_in(raw: &str, authority: &DependencyAuthority) -> Option<Self> {
        match authority {
            DependencyAuthority::Local => Self::parse(raw),
            DependencyAuthority::Source(_) | DependencyAuthority::RemoteProject(_) => {
                TaskUid::parse(raw).map(|uid| Self::new(authority.clone(), uid))
            }
        }
    }

    pub fn canonical(&self) -> String {
        match &self.authority {
            DependencyAuthority::Local => self.uid.as_str().to_string(),
            DependencyAuthority::Source(source) => format!("source:{source}/{}", self.uid.as_str()),
            DependencyAuthority::RemoteProject(project) => {
                format!("remote:{project}/{}", self.uid.as_str())
            }
        }
    }

    pub fn matches_stored(stored: &str, target: &str) -> bool {
        if stored == target {
            return true;
        }
        match (Self::parse(stored), Self::parse(target)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }
}

impl fmt::Display for DependencyLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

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
    pub authority: DependencyAuthority,
    pub task: &'a Task,
    pub terminal: &'a [String],
}

struct GraphNode<'a> {
    project: Option<&'a str>,
    authority: DependencyAuthority,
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

fn canonical_link_in(raw: &str, authority: &DependencyAuthority) -> Option<String> {
    DependencyLink::parse_in(raw, authority).map(|link| link.canonical())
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
            let key = task.uid.as_str().to_string();
            let node = GraphNode {
                project: None,
                authority: DependencyAuthority::Local,
                task,
                terminal,
            };
            if by_uid.insert(key.clone(), node).is_some() {
                ambiguous.insert(key);
            }
        }
        for foreign in foreign_tasks {
            let key = DependencyLink::new(foreign.authority.clone(), foreign.task.uid.clone())
                .canonical();
            let node = GraphNode {
                project: Some(foreign.project),
                authority: foreign.authority,
                task: foreign.task,
                terminal: foreign.terminal,
            };
            if by_uid.insert(key.clone(), node).is_some() {
                ambiguous.insert(key);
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
        for (node_key, node) in &self.tasks {
            remaining.insert(node_key.clone(), node.task.depends_on.len());
            if self.ambiguous.contains(node_key) {
                invalid.insert(node_key.clone(), "ambiguous_uid");
            } else if self.unsafe_uids.contains(node_key) {
                invalid.insert(node_key.clone(), "invalid_dependency");
            }
            for raw in &node.task.depends_on {
                match canonical_link_in(raw, &node.authority) {
                    Some(target)
                        if self.tasks.contains_key(&target)
                            && !self.foreign_errors.contains_key(&target) =>
                    {
                        dependents.entry(target).or_default().push(node_key.clone());
                    }
                    _ => {
                        invalid.insert(node_key.clone(), "invalid_dependency");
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
            let Some(target) = canonical_link_in(raw, &node.authority) else {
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
                let Some(link) = DependencyLink::parse(raw) else {
                    return Dependency {
                        uid: raw.clone(),
                        project: None,
                        key: None,
                        title: None,
                        state: None,
                        reason: Some("invalid_uid"),
                    };
                };
                let node_key = link.canonical();
                let uid_str = link.uid.as_str().to_string();
                if let Some((project, reason)) = self.foreign_errors.get(&node_key) {
                    return Dependency {
                        uid: uid_str,
                        project: project
                            .clone()
                            .or_else(|| link.authority.label().map(str::to_string)),
                        key: None,
                        title: None,
                        state: None,
                        reason: Some(reason),
                    };
                }
                let node = self.tasks.get(&node_key);
                let reason = match node {
                    None => Some(match &link.authority {
                        DependencyAuthority::Local => self.missing_reason,
                        DependencyAuthority::Source(_) => "not_found_in_source",
                        DependencyAuthority::RemoteProject(_) => "missing",
                    }),
                    Some(node) => self.invalid_reason(&node_key).or_else(|| {
                        (!node.terminal.contains(&node.task.state)).then_some("unfinished")
                    }),
                };
                let visible = node.filter(|_| !self.ambiguous.contains(&node_key));
                Dependency {
                    uid: uid_str,
                    project: visible
                        .and_then(|n| n.project.map(str::to_string))
                        .or_else(|| {
                            visible
                                .is_none()
                                .then(|| link.authority.label().map(str::to_string))
                                .flatten()
                        }),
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

    #[test]
    fn dependency_link_parses_local_source_and_remote_project_forms() {
        let uid = TaskUid::generate();
        let lower = uid.as_str().to_ascii_lowercase();

        let local = DependencyLink::parse(&lower).unwrap();
        assert_eq!(local, DependencyLink::local(uid.clone()));
        assert_eq!(local.canonical(), uid.as_str());

        let src = DependencyLink::parse(&format!("source:studio/{lower}")).unwrap();
        assert_eq!(src, DependencyLink::source("studio", uid.clone()));
        assert_eq!(src.canonical(), format!("source:studio/{}", uid.as_str()));

        let rem = DependencyLink::parse(&format!("remote:team/rem/{lower}")).unwrap();
        assert_eq!(rem, DependencyLink::remote_project("team/rem", uid.clone()));
        assert_eq!(rem.canonical(), format!("remote:team/rem/{}", uid.as_str()));

        assert!(DependencyLink::parse(&format!("source:a/b/{lower}")).is_none());
        assert!(DependencyLink::parse(&format!("source:/{lower}")).is_none());
        assert!(DependencyLink::parse(&format!("remote:/{lower}")).is_none());
        assert!(DependencyLink::parse("not-a-uid").is_none());
    }

    #[test]
    fn authority_isolates_identical_uids_and_qualifies_server_transitive_edges() {
        let shared_uid = TaskUid::generate();
        let server_prereq_uid = TaskUid::generate();
        let local_dep_uid = TaskUid::generate();

        let local_copy = make_task(&shared_uid, 1, Vec::new());
        let local_waiter = make_task(
            &local_dep_uid,
            2,
            vec![DependencyLink::source("studio", shared_uid.clone()).canonical()],
        );
        let mut other_source_copy = make_task(&shared_uid, 1, Vec::new());
        other_source_copy.state = "done".into();

        let mut studio_task =
            make_task(&shared_uid, 1, vec![server_prereq_uid.as_str().to_string()]);
        studio_task.state = "shipped".into();
        let mut studio_inner = make_task(&server_prereq_uid, 2, Vec::new());
        studio_inner.state = "done".into();

        let local_tasks = [local_copy, local_waiter];
        let local_terminal = vec!["done".to_string()];
        let studio_terminal = vec!["shipped".to_string()];
        let unsafe_uids = BTreeSet::new();

        let wrong_authority = DependencyGraph::with_foreign(
            local_tasks.iter(),
            &local_terminal,
            &unsafe_uids,
            [ForeignTask {
                project: "other/work",
                authority: DependencyAuthority::Source("other".into()),
                task: &other_source_copy,
                terminal: &local_terminal,
            }]
            .into_iter(),
            std::iter::empty(),
            BTreeMap::new(),
            "missing",
        );
        let deps = wrong_authority.direct(&local_tasks[1].depends_on);
        assert_eq!(deps[0].uid, shared_uid.as_str());
        assert_eq!(deps[0].project.as_deref(), Some("studio"));
        assert_eq!(deps[0].reason, Some("not_found_in_source"));

        let right_authority = DependencyGraph::with_foreign(
            local_tasks.iter(),
            &local_terminal,
            &unsafe_uids,
            [
                ForeignTask {
                    project: "studio/work",
                    authority: DependencyAuthority::Source("studio".into()),
                    task: &studio_task,
                    terminal: &studio_terminal,
                },
                ForeignTask {
                    project: "studio/base",
                    authority: DependencyAuthority::Source("studio".into()),
                    task: &studio_inner,
                    terminal: &local_terminal,
                },
            ]
            .into_iter(),
            std::iter::empty(),
            BTreeMap::new(),
            "missing",
        );
        let deps = right_authority.direct(&local_tasks[1].depends_on);
        assert_eq!(deps[0].uid, shared_uid.as_str());
        assert_eq!(deps[0].project.as_deref(), Some("studio/work"));
        assert_eq!(deps[0].reason, None);
    }
}
