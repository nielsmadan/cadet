use crate::{Priority, Task, TaskUid};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentLink {
    pub uid: String,
    pub project: Option<String>,
    pub key: Option<String>,
    pub title: Option<String>,
    pub state: Option<String>,
    pub reason: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubTaskCounts {
    pub done: usize,
    pub total: usize,
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubTaskItem {
    pub uid: String,
    pub project: Option<String>,
    pub key: String,
    pub title: String,
    pub state: String,
    pub priority: Priority,
    pub due: Option<String>,
    pub is_terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeNode {
    pub uid: String,
    pub project: Option<String>,
    pub key: String,
    pub title: String,
    pub state: String,
    pub priority: Priority,
    pub due: Option<String>,
    pub is_terminal: bool,
    pub parent: Option<ParentLink>,
    pub counts: SubTaskCounts,
    pub children: Vec<TreeNode>,
    pub cycle: bool,
}

pub struct HierarchyTaskInput<'a> {
    pub project: Option<&'a str>,
    pub task: &'a Task,
    pub is_terminal: bool,
    pub state_rank: usize,
    pub priority_rank: i64,
    pub is_unserved: bool,
}

struct Node<'a> {
    project: Option<&'a str>,
    task: &'a Task,
    is_terminal: bool,
    state_rank: usize,
    priority_rank: i64,
    is_unserved: bool,
}

pub struct HierarchyGraph<'a> {
    nodes: Vec<Node<'a>>,
    by_uid: HashMap<&'a str, usize>,
    ambiguous: HashSet<&'a str>,
    children: HashMap<&'a str, Vec<usize>>,
    hidden_sub_task_uids: HashSet<String>,
    global_incomplete: bool,
    missing_reason: &'static str,
}

impl<'a> HierarchyGraph<'a> {
    pub fn build(
        inputs: impl IntoIterator<Item = HierarchyTaskInput<'a>>,
        hidden_sub_task_uids: HashSet<String>,
        global_incomplete: bool,
        missing_reason: &'static str,
    ) -> Self {
        let mut nodes = Vec::new();
        let mut by_uid: HashMap<&'a str, usize> = HashMap::new();
        let mut ambiguous: HashSet<&'a str> = HashSet::new();
        for input in inputs {
            let uid = input.task.uid.as_str();
            let idx = nodes.len();
            nodes.push(Node {
                project: input.project,
                task: input.task,
                is_terminal: input.is_terminal,
                state_rank: input.state_rank,
                priority_rank: input.priority_rank,
                is_unserved: input.is_unserved,
            });
            if by_uid.insert(uid, idx).is_some() {
                ambiguous.insert(uid);
            }
        }
        let mut children: HashMap<&'a str, Vec<usize>> = HashMap::new();
        for (idx, node) in nodes.iter().enumerate() {
            if let Some(parent) = &node.task.parent {
                children.entry(parent.as_str()).or_default().push(idx);
            }
        }
        for list in children.values_mut() {
            list.sort_by(|&a, &b| Self::cmp_nodes(&nodes[a], &nodes[b]));
        }
        Self {
            nodes,
            by_uid,
            ambiguous,
            children,
            hidden_sub_task_uids,
            global_incomplete,
            missing_reason,
        }
    }

    fn cmp_nodes(a: &Node<'_>, b: &Node<'_>) -> std::cmp::Ordering {
        a.state_rank
            .cmp(&b.state_rank)
            .then_with(|| a.task.due.is_none().cmp(&b.task.due.is_none()))
            .then_with(|| a.task.due.cmp(&b.task.due))
            .then_with(|| a.priority_rank.cmp(&b.priority_rank))
            .then_with(|| a.project.cmp(&b.project))
            .then_with(|| a.task.key.prefix.cmp(&b.task.key.prefix))
            .then_with(|| a.task.key.number.cmp(&b.task.key.number))
    }

    pub fn global_incomplete(&self) -> bool {
        self.global_incomplete
    }

    pub fn contains(&self, uid: &str) -> bool {
        self.by_uid.contains_key(uid) && !self.ambiguous.contains(uid)
    }

    pub fn has_cycle(&self, uid: &str) -> bool {
        let mut seen = HashSet::new();
        let mut cur = uid;
        while seen.insert(cur) {
            let Some(&idx) = self.by_uid.get(cur) else {
                return false;
            };
            if self.ambiguous.contains(cur) {
                return false;
            }
            match &self.nodes[idx].task.parent {
                Some(parent) => cur = parent.as_str(),
                None => return false,
            }
        }
        true
    }

    pub fn parent_of(&self, uid: &str) -> Option<ParentLink> {
        let &idx = self.by_uid.get(uid)?;
        let parent_uid = self.nodes[idx].task.parent.as_ref()?;
        Some(self.resolve_parent_link(uid, parent_uid))
    }

    pub fn resolve_parent_link(&self, child_uid: &str, parent_uid: &TaskUid) -> ParentLink {
        let p = parent_uid.as_str();
        if p == child_uid {
            return ParentLink {
                uid: p.to_string(),
                project: self.by_uid.get(p).and_then(|&i| {
                    (!self.nodes[i].is_unserved)
                        .then(|| self.nodes[i].project.map(str::to_string))
                        .flatten()
                }),
                key: self
                    .by_uid
                    .get(p)
                    .filter(|&&i| !self.nodes[i].is_unserved)
                    .map(|&i| self.nodes[i].task.key.to_string()),
                title: self
                    .by_uid
                    .get(p)
                    .filter(|&&i| !self.nodes[i].is_unserved)
                    .map(|&i| self.nodes[i].task.title.clone()),
                state: self
                    .by_uid
                    .get(p)
                    .filter(|&&i| !self.nodes[i].is_unserved)
                    .map(|&i| self.nodes[i].task.state.clone()),
                reason: Some("cycle"),
            };
        }
        if self.ambiguous.contains(p) {
            return ParentLink {
                uid: p.to_string(),
                project: None,
                key: None,
                title: None,
                state: None,
                reason: Some("ambiguous_uid"),
            };
        }
        match self.by_uid.get(p).copied() {
            None => ParentLink {
                uid: p.to_string(),
                project: None,
                key: None,
                title: None,
                state: None,
                reason: Some(self.missing_reason),
            },
            Some(i) if self.nodes[i].is_unserved => ParentLink {
                uid: p.to_string(),
                project: None,
                key: None,
                title: None,
                state: None,
                reason: Some("unshared_project"),
            },
            Some(i) => {
                let node = &self.nodes[i];
                let reason = self.has_cycle(child_uid).then_some("cycle");
                ParentLink {
                    uid: p.to_string(),
                    project: node.project.map(str::to_string),
                    key: Some(node.task.key.to_string()),
                    title: Some(node.task.title.clone()),
                    state: Some(node.task.state.clone()),
                    reason,
                }
            }
        }
    }

    pub fn direct_children(&self, uid: &str) -> Vec<SubTaskItem> {
        let Some(indices) = self.children.get(uid) else {
            return Vec::new();
        };
        indices
            .iter()
            .filter_map(|&idx| {
                let node = &self.nodes[idx];
                if node.is_unserved {
                    return None;
                }
                Some(self.to_item(node))
            })
            .collect()
    }

    fn to_item(&self, node: &Node<'_>) -> SubTaskItem {
        SubTaskItem {
            uid: node.task.uid.as_str().to_string(),
            project: node.project.map(str::to_string),
            key: node.task.key.to_string(),
            title: node.task.title.clone(),
            state: node.task.state.clone(),
            priority: node.task.priority.clone(),
            due: node.task.due.clone(),
            is_terminal: node.is_terminal,
        }
    }

    pub fn counts(&self, uid: &str) -> SubTaskCounts {
        let mut visited: HashSet<&str> = HashSet::new();
        visited.insert(uid);
        let mut queue: VecDeque<&str> = VecDeque::new();
        queue.push_back(uid);
        let mut done = 0usize;
        let mut total = 0usize;
        let mut incomplete = self.global_incomplete || self.hidden_sub_task_uids.contains(uid);

        while let Some(cur) = queue.pop_front() {
            if let Some(indices) = self.children.get(cur) {
                for &idx in indices {
                    let child = &self.nodes[idx];
                    let cuid = child.task.uid.as_str();
                    if child.is_unserved {
                        incomplete = true;
                        continue;
                    }
                    if self.ambiguous.contains(cuid) {
                        incomplete = true;
                    }
                    if visited.insert(cuid) {
                        total += 1;
                        let all_copies_terminal = if self.ambiguous.contains(cuid) {
                            self.nodes
                                .iter()
                                .filter(|n| n.task.uid.as_str() == cuid && !n.is_unserved)
                                .all(|n| n.is_terminal)
                        } else {
                            child.is_terminal
                        };
                        if all_copies_terminal {
                            done += 1;
                        }
                        if self.hidden_sub_task_uids.contains(cuid) {
                            incomplete = true;
                        }
                        queue.push_back(cuid);
                    }
                }
            }
        }

        SubTaskCounts {
            done,
            total,
            incomplete: total > 0 && incomplete,
        }
    }

    // O(N) bottom-up count for acyclic components; falls back to cycle-safe BFS for cycles or duplicate UIDs.
    pub fn all_counts(&self) -> HashMap<&'a str, SubTaskCounts> {
        let n = self.nodes.len();
        if !self.ambiguous.is_empty() {
            let mut out = HashMap::with_capacity(n);
            for node in &self.nodes {
                let uid = node.task.uid.as_str();
                if self.ambiguous.contains(uid) || node.is_unserved {
                    continue;
                }
                out.insert(uid, self.counts(uid));
            }
            return out;
        }
        let mut indegree = vec![0usize; n];
        for (idx, node) in self.nodes.iter().enumerate() {
            if let Some(list) = self.children.get(node.task.uid.as_str()) {
                indegree[idx] = list.iter().filter(|&&c| !self.nodes[c].is_unserved).count();
            }
        }
        let mut queue: VecDeque<usize> = (0..n).filter(|&i| indegree[i] == 0).collect();
        let mut done_acc = vec![0usize; n];
        let mut total_acc = vec![0usize; n];
        let mut inc_acc: Vec<bool> = self
            .nodes
            .iter()
            .map(|node| {
                self.global_incomplete
                    || self.hidden_sub_task_uids.contains(node.task.uid.as_str())
                    || self
                        .children
                        .get(node.task.uid.as_str())
                        .is_some_and(|list| list.iter().any(|&c| self.nodes[c].is_unserved))
            })
            .collect();
        let mut resolved = vec![false; n];

        while let Some(idx) = queue.pop_front() {
            resolved[idx] = true;
            let node = &self.nodes[idx];
            if node.is_unserved {
                continue;
            }
            let Some(parent) = &node.task.parent else {
                continue;
            };
            let Some(&pidx) = self.by_uid.get(parent.as_str()) else {
                continue;
            };
            total_acc[pidx] += 1 + total_acc[idx];
            done_acc[pidx] += usize::from(node.is_terminal) + done_acc[idx];
            if inc_acc[idx] {
                inc_acc[pidx] = true;
            }
            if indegree[pidx] > 0 {
                indegree[pidx] -= 1;
                if indegree[pidx] == 0 {
                    queue.push_back(pidx);
                }
            }
        }

        let mut out = HashMap::with_capacity(n);
        for (idx, node) in self.nodes.iter().enumerate() {
            let uid = node.task.uid.as_str();
            if node.is_unserved {
                continue;
            }
            let c = if resolved[idx] {
                SubTaskCounts {
                    done: done_acc[idx],
                    total: total_acc[idx],
                    incomplete: total_acc[idx] > 0 && inc_acc[idx],
                }
            } else {
                self.counts(uid)
            };
            out.insert(uid, c);
        }
        out
    }

    pub fn open_descendants(&self, uid: &str) -> (Vec<SubTaskItem>, bool) {
        let mut visited_nodes: HashSet<usize> = HashSet::new();
        let mut expanded_uids: HashSet<&str> = HashSet::new();
        expanded_uids.insert(uid);
        let mut queue: VecDeque<&str> = VecDeque::new();
        queue.push_back(uid);
        let mut open = Vec::new();
        let mut has_unserved_open = false;

        while let Some(cur) = queue.pop_front() {
            if let Some(indices) = self.children.get(cur) {
                for &idx in indices {
                    if !visited_nodes.insert(idx) {
                        continue;
                    }
                    let node = &self.nodes[idx];
                    if !node.is_terminal {
                        if node.is_unserved {
                            has_unserved_open = true;
                        } else {
                            open.push(self.to_item(node));
                        }
                    }
                    let cuid = node.task.uid.as_str();
                    if expanded_uids.insert(cuid) {
                        queue.push_back(cuid);
                    }
                }
            }
        }

        (open, has_unserved_open)
    }

    pub fn all_descendant_uids(&self, uid: &str) -> HashSet<String> {
        let mut visited: HashSet<&str> = HashSet::new();
        visited.insert(uid);
        let mut queue: VecDeque<&str> = VecDeque::new();
        queue.push_back(uid);
        while let Some(cur) = queue.pop_front() {
            if let Some(indices) = self.children.get(cur) {
                for &idx in indices {
                    let cuid = self.nodes[idx].task.uid.as_str();
                    if visited.insert(cuid) {
                        queue.push_back(cuid);
                    }
                }
            }
        }
        visited.remove(uid);
        visited.into_iter().map(str::to_string).collect()
    }

    pub fn same_project_descendants(&self, root_uids: &[&str]) -> Vec<TaskUid> {
        let mut visited_nodes: HashSet<usize> = HashSet::new();
        let mut expanded_uids: HashSet<&str> = root_uids.iter().copied().collect();
        let mut emitted: HashSet<&str> = root_uids.iter().copied().collect();
        let mut queue: VecDeque<&str> = root_uids.iter().copied().collect();
        let mut out = Vec::new();
        while let Some(cur) = queue.pop_front() {
            if let Some(indices) = self.children.get(cur) {
                for &idx in indices {
                    if !visited_nodes.insert(idx) {
                        continue;
                    }
                    let node = &self.nodes[idx];
                    let cuid = node.task.uid.as_str();
                    if node.project.is_none() && emitted.insert(cuid) {
                        out.push(node.task.uid.clone());
                    }
                    if expanded_uids.insert(cuid) {
                        queue.push_back(cuid);
                    }
                }
            }
        }
        out
    }

    pub fn ancestors_of(&self, uid: &str) -> Vec<&'a str> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        seen.insert(uid);
        let mut cur = uid;
        while let Some(&idx) = self.by_uid.get(cur) {
            if self.ambiguous.contains(cur) {
                break;
            }
            let Some(parent) = &self.nodes[idx].task.parent else {
                break;
            };
            let p = parent.as_str();
            if !seen.insert(p) {
                break;
            }
            if self.by_uid.contains_key(p) && !self.ambiguous.contains(p) {
                out.push(p);
                cur = p;
            } else {
                break;
            }
        }
        out
    }

    pub fn tree_from_root(&self, root_uid: &str, include_terminal: bool) -> Option<TreeNode> {
        let &idx = self.by_uid.get(root_uid)?;
        if self.ambiguous.contains(root_uid) || self.nodes[idx].is_unserved {
            return None;
        }
        let counts = self.all_counts();
        Some(self.build_tree_node(idx, &counts, include_terminal, true))
    }

    pub fn forest(&self, local_project_only: bool, include_terminal: bool) -> Vec<TreeNode> {
        let counts = self.all_counts();
        let mut visible_indices: Vec<usize> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| {
                !node.is_unserved
                    && !self.ambiguous.contains(node.task.uid.as_str())
                    && (!local_project_only || node.project.is_none())
            })
            .map(|(i, _)| i)
            .collect();
        visible_indices.sort_by(|&a, &b| Self::cmp_nodes(&self.nodes[a], &self.nodes[b]));

        let in_scope: HashSet<&str> = visible_indices
            .iter()
            .map(|&i| self.nodes[i].task.uid.as_str())
            .collect();

        let mut roots: Vec<usize> = Vec::new();
        let mut covered: HashSet<&str> = HashSet::new();

        for &idx in &visible_indices {
            let node = &self.nodes[idx];
            let uid = node.task.uid.as_str();
            let mut has_in_scope_ancestor = false;
            let mut seen_anc: HashSet<&str> = HashSet::new();
            seen_anc.insert(uid);
            let mut cur_parent = node.task.parent.as_ref().map(TaskUid::as_str);
            while let Some(ps) = cur_parent {
                if !seen_anc.insert(ps) {
                    break;
                }
                if in_scope.contains(ps) {
                    has_in_scope_ancestor = true;
                    break;
                }
                let Some(&pidx) = self.by_uid.get(ps) else {
                    break;
                };
                if self.ambiguous.contains(ps) || self.nodes[pidx].is_unserved {
                    break;
                }
                cur_parent = self.nodes[pidx].task.parent.as_ref().map(TaskUid::as_str);
            }
            if !has_in_scope_ancestor {
                roots.push(idx);
                self.mark_reachable(uid, &mut covered);
            }
        }

        // Pure cycle components have no node without an in-scope ancestor: pick deterministic roots.
        for &idx in &visible_indices {
            let uid = self.nodes[idx].task.uid.as_str();
            if !covered.contains(uid) {
                roots.push(idx);
                self.mark_reachable(uid, &mut covered);
            }
        }

        roots
            .into_iter()
            .filter(|&idx| {
                let node = &self.nodes[idx];
                let uid = node.task.uid.as_str();
                let c = counts.get(uid).copied().unwrap_or_default();
                include_terminal || !node.is_terminal || c.total > c.done
            })
            .map(|idx| self.build_tree_node(idx, &counts, include_terminal, true))
            .collect()
    }

    fn mark_reachable(&self, root_uid: &'a str, covered: &mut HashSet<&'a str>) {
        let mut queue = VecDeque::new();
        if covered.insert(root_uid) {
            queue.push_back(root_uid);
        }
        while let Some(cur) = queue.pop_front() {
            if let Some(list) = self.children.get(cur) {
                for &idx in list {
                    let cuid = self.nodes[idx].task.uid.as_str();
                    if !self.nodes[idx].is_unserved && covered.insert(cuid) {
                        queue.push_back(cuid);
                    }
                }
            }
        }
    }

    fn make_tree_node(
        &self,
        idx: usize,
        counts: &HashMap<&'a str, SubTaskCounts>,
        include_parent_link: bool,
        children: Vec<TreeNode>,
        cycle: bool,
    ) -> TreeNode {
        let node = &self.nodes[idx];
        let uid = node.task.uid.as_str();
        TreeNode {
            uid: uid.to_string(),
            project: node.project.map(str::to_string),
            key: node.task.key.to_string(),
            title: node.task.title.clone(),
            state: node.task.state.clone(),
            priority: node.task.priority.clone(),
            due: node.task.due.clone(),
            is_terminal: node.is_terminal,
            parent: if include_parent_link {
                self.parent_of(uid)
            } else {
                None
            },
            counts: counts.get(uid).copied().unwrap_or_default(),
            children,
            cycle,
        }
    }

    fn build_tree_node(
        &self,
        root_idx: usize,
        counts: &HashMap<&'a str, SubTaskCounts>,
        include_terminal: bool,
        include_root_parent_link: bool,
    ) -> TreeNode {
        struct Frame<'a> {
            idx: usize,
            uid: &'a str,
            include_parent_link: bool,
            pending_children: Vec<usize>,
            next_child: usize,
            built_children: Vec<TreeNode>,
        }

        let collect_children = |uid: &str| -> Vec<usize> {
            self.children
                .get(uid)
                .map(|indices| {
                    indices
                        .iter()
                        .copied()
                        .filter(|&cidx| {
                            let cnode = &self.nodes[cidx];
                            if cnode.is_unserved || self.ambiguous.contains(cnode.task.uid.as_str())
                            {
                                return false;
                            }
                            let cc = counts
                                .get(cnode.task.uid.as_str())
                                .copied()
                                .unwrap_or_default();
                            include_terminal || !cnode.is_terminal || cc.total > cc.done
                        })
                        .collect()
                })
                .unwrap_or_default()
        };

        let root_uid = self.nodes[root_idx].task.uid.as_str();
        let mut path: HashSet<&'a str> = HashSet::new();
        path.insert(root_uid);
        let mut stack = vec![Frame {
            idx: root_idx,
            uid: root_uid,
            include_parent_link: include_root_parent_link,
            pending_children: collect_children(root_uid),
            next_child: 0,
            built_children: Vec::new(),
        }];

        loop {
            let frame = stack.last_mut().expect("non-empty frame stack");
            if frame.next_child < frame.pending_children.len() {
                let cidx = frame.pending_children[frame.next_child];
                frame.next_child += 1;
                let cuid = self.nodes[cidx].task.uid.as_str();
                if !path.insert(cuid) {
                    let cyc_node = self.make_tree_node(cidx, counts, false, Vec::new(), true);
                    stack
                        .last_mut()
                        .expect("non-empty frame stack")
                        .built_children
                        .push(cyc_node);
                } else {
                    stack.push(Frame {
                        idx: cidx,
                        uid: cuid,
                        include_parent_link: false,
                        pending_children: collect_children(cuid),
                        next_child: 0,
                        built_children: Vec::new(),
                    });
                }
            } else {
                let done = stack.pop().expect("non-empty frame stack");
                path.remove(done.uid);
                let built = self.make_tree_node(
                    done.idx,
                    counts,
                    done.include_parent_link,
                    done.built_children,
                    false,
                );
                if let Some(parent) = stack.last_mut() {
                    parent.built_children.push(built);
                } else {
                    return built;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TaskKey;
    use std::collections::BTreeMap;

    fn make(uid: &TaskUid, num: u32, state: &str, parent: Option<&TaskUid>) -> Task {
        Task {
            uid: uid.clone(),
            key: TaskKey::new("T", num),
            title: format!("Task {num}"),
            state: state.into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            due: None,
            priority: Priority::default(),
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: parent.cloned(),
            fields: BTreeMap::new(),
            body: String::new(),
        }
    }

    fn inp<'a>(project: Option<&'a str>, task: &'a Task) -> HierarchyTaskInput<'a> {
        HierarchyTaskInput {
            project,
            task,
            is_terminal: task.state == "done",
            state_rank: usize::from(task.state == "done"),
            priority_rank: 0,
            is_unserved: false,
        }
    }

    #[test]
    fn counts_cover_all_levels_and_cycles_do_not_hang() {
        let a = TaskUid::generate();
        let b = TaskUid::generate();
        let c = TaskUid::generate();
        let ta = make(&a, 1, "todo", None);
        let tb = make(&b, 2, "done", Some(&a));
        let tc = make(&c, 3, "todo", Some(&b));
        let g = HierarchyGraph::build(
            [inp(None, &ta), inp(Some("other"), &tb), inp(None, &tc)],
            HashSet::new(),
            false,
            "missing",
        );
        let all = g.all_counts();
        assert_eq!(
            all[a.as_str()],
            SubTaskCounts {
                done: 1,
                total: 2,
                incomplete: false
            }
        );
        assert_eq!(
            all[b.as_str()],
            SubTaskCounts {
                done: 0,
                total: 1,
                incomplete: false
            }
        );

        let cyc1 = TaskUid::generate();
        let cyc2 = TaskUid::generate();
        let t1 = make(&cyc1, 10, "todo", Some(&cyc2));
        let t2 = make(&cyc2, 11, "done", Some(&cyc1));
        let cg = HierarchyGraph::build(
            [inp(None, &t1), inp(None, &t2)],
            HashSet::new(),
            false,
            "missing",
        );
        assert!(cg.has_cycle(cyc1.as_str()));
        assert_eq!(
            cg.counts(cyc1.as_str()),
            SubTaskCounts {
                done: 1,
                total: 1,
                incomplete: false
            }
        );
        let tree = cg.tree_from_root(cyc1.as_str(), true).unwrap();
        assert_eq!(tree.children.len(), 1);
        assert_eq!(tree.children[0].children.len(), 1);
        assert!(tree.children[0].children[0].cycle);
    }

    #[test]
    fn duplicate_uid_open_sub_task_blocks_close_and_marks_count_incomplete() {
        let root = TaskUid::generate();
        let dup = TaskUid::generate();
        let t_root = make(&root, 1, "todo", None);
        let t_dup_done = make(&dup, 2, "done", Some(&root));
        let t_dup_open = make(&dup, 3, "todo", Some(&root));
        let g = HierarchyGraph::build(
            [
                inp(None, &t_root),
                inp(Some("proj_a"), &t_dup_done),
                inp(Some("proj_b"), &t_dup_open),
            ],
            HashSet::new(),
            false,
            "missing",
        );
        let (open, _) = g.open_descendants(root.as_str());
        assert_eq!(open.len(), 1, "open duplicate-UID copy must block close");
        assert_eq!(open[0].project.as_deref(), Some("proj_b"));
        let c = g.all_counts()[root.as_str()];
        assert_eq!(c.total, 1);
        assert_eq!(c.done, 0);
        assert!(
            c.incomplete,
            "duplicate-UID child must mark count incomplete"
        );
    }

    #[test]
    fn forest_local_only_does_not_duplicate_local_grandchild_under_foreign_parent() {
        let a = TaskUid::generate();
        let b = TaskUid::generate();
        let c = TaskUid::generate();
        let ta = make(&a, 1, "todo", None);
        let tb = make(&b, 2, "todo", Some(&a));
        let tc = make(&c, 3, "todo", Some(&b));
        let g = HierarchyGraph::build(
            [inp(None, &ta), inp(Some("beta"), &tb), inp(None, &tc)],
            HashSet::new(),
            false,
            "missing",
        );
        let roots = g.forest(true, true);
        assert_eq!(
            roots.len(),
            1,
            "grandchild must not appear as a duplicate root"
        );
        assert_eq!(roots[0].uid, a.as_str());
        assert_eq!(roots[0].children[0].uid, b.as_str());
        assert_eq!(roots[0].children[0].children[0].uid, c.as_str());
        let desc = g.all_descendant_uids(a.as_str());
        assert!(!desc.contains(a.as_str()));
        assert!(desc.contains(b.as_str()) && desc.contains(c.as_str()));
        let same_proj = g.same_project_descendants(&[a.as_str()]);
        assert_eq!(same_proj, vec![c]);
    }
}
