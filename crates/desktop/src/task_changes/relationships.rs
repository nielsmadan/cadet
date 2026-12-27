use super::task_from_row;
use crate::service::{Progress, ProjectSnapshot};
use cadet_app::TaskHierarchy;
use cadet_core::{
    Dependency, DependencyGraph, ForeignTask, HierarchyGraph, HierarchyTaskInput, TaskUid,
};
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Debug, Clone)]
pub(super) struct Links {
    pub dependencies: Vec<Dependency>,
    pub hierarchy: TaskHierarchy,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Origin<'a> {
    Local,
    Source(&'a str),
    Standalone(&'a str),
}

pub(super) fn origin(project: &ProjectSnapshot) -> Origin<'_> {
    match project.project.source.as_deref() {
        Some(source) => Origin::Source(source),
        None if project.remote.is_some() => Origin::Standalone(&project.project.id),
        None => Origin::Local,
    }
}

pub(super) fn refresh(projects: &mut [ProjectSnapshot]) -> HashMap<String, HashMap<String, Links>> {
    if projects
        .iter()
        .flat_map(|project| &project.tasks)
        .all(|row| {
            row.summary.depends_on.is_empty()
                && row.summary.parent.is_none()
                && row.progress.is_none()
        })
    {
        return HashMap::new();
    }
    let inputs: Vec<_> = projects
        .iter()
        .filter_map(|project| {
            let config = project.config.clone()?;
            let tasks: Vec<_> = project
                .tasks
                .iter()
                .filter_map(|row| {
                    let uid = TaskUid::parse(&row.summary.uid)?;
                    Some((task_from_row(row, uid), row.is_terminal))
                })
                .collect();
            Some((project.project.id.clone(), config, tasks))
        })
        .collect();
    let rows = || {
        inputs.iter().flat_map(|(project, config, tasks)| {
            tasks
                .iter()
                .map(move |(task, terminal)| (project, config, task, terminal))
        })
    };
    let empty = BTreeSet::new();
    let incomplete = projects
        .iter()
        .any(|project| project.config.is_none() || project.lock_busy);
    let dependencies = DependencyGraph::with_foreign(
        std::iter::empty(),
        &[],
        &empty,
        rows().map(|(project, config, task, _)| ForeignTask {
            project,
            task,
            terminal: &config.workflow.terminal,
        }),
        std::iter::empty(),
        Default::default(),
        if incomplete {
            "not_loaded_yet"
        } else {
            "missing"
        },
    );
    let hierarchy = HierarchyGraph::build(
        rows().map(|(project, config, task, terminal)| HierarchyTaskInput {
            project: Some(project),
            task,
            is_terminal: *terminal,
            state_rank: config
                .workflow
                .states
                .iter()
                .position(|state| state == &task.state)
                .unwrap_or(usize::MAX),
            priority_rank: config.priorities.rank(&task.priority),
            is_unserved: false,
        }),
        HashSet::new(),
        incomplete,
        "missing",
    );
    let counts = hierarchy.all_counts();

    let mut links = HashMap::new();
    for (project_id, project_rows) in projects
        .iter_mut()
        .map(|project| (&project.project.id, &mut project.tasks))
    {
        let mut project_links = HashMap::new();
        for row in project_rows {
            let mut direct = Vec::new();
            if !row.summary.depends_on.is_empty() {
                direct = dependencies.direct(&row.summary.depends_on);
                for dep in &mut direct {
                    if dep.project.as_ref() == Some(project_id) {
                        dep.project = None;
                    }
                }
                row.waits = direct
                    .iter()
                    .filter(|dep| dep.reason.is_some())
                    .cloned()
                    .collect();
                row.is_eligible = !row.is_terminal
                    && row.waits.is_empty()
                    && dependencies.invalid_reason(&row.summary.uid).is_none();
                row.eligibility_unknown = incomplete
                    && row
                        .waits
                        .iter()
                        .any(|dep| dep.reason == Some("not_loaded_yet"));
            }
            let projected = counts
                .get(row.summary.uid.as_str())
                .copied()
                .unwrap_or_default();
            let previous = row.progress.take();
            row.progress = if previous
                .as_ref()
                .is_some_and(|progress| progress.counts.incomplete)
            {
                previous
            } else if projected.total > 0 {
                Some(Progress {
                    counts: projected,
                    explanation: previous.map_or_else(String::new, |progress| progress.explanation),
                })
            } else {
                None
            };
            let parent = row
                .summary
                .parent
                .as_ref()
                .map(|parent| hierarchy.resolve_parent_link(&row.summary.uid, parent));
            if direct.is_empty() && parent.is_none() && row.progress.is_none() {
                continue;
            }
            let mut sub_tasks = hierarchy.direct_children(&row.summary.uid);
            for child in &mut sub_tasks {
                if child.project.as_ref() == Some(project_id) {
                    child.project = None;
                }
            }
            let parent = parent.map(|mut link| {
                if link.project.as_ref() == Some(project_id) {
                    link.project = None;
                }
                link
            });
            project_links.insert(
                row.summary.uid.clone(),
                Links {
                    dependencies: direct,
                    hierarchy: TaskHierarchy {
                        parent,
                        sub_tasks,
                        counts: row.progress.as_ref().map(|progress| progress.counts),
                        warnings: Vec::new(),
                    },
                },
            );
        }
        if !project_links.is_empty() {
            links.insert(project_id.clone(), project_links);
        }
    }
    links
}
