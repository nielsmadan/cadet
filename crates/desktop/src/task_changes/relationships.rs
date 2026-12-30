use super::task_from_row;
use crate::service::{Progress, ProjectSnapshot};
use crate::state::SourceState;
use cadet_app::TaskHierarchy;
use cadet_core::{
    Dependency, DependencyAuthority, DependencyGraph, DependencyLink, ForeignTask, HierarchyGraph,
    HierarchyTaskInput, Task, TaskUid,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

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

pub(super) fn is_remote_project_verified(
    project: &ProjectSnapshot,
    sources: &[SourceState],
) -> bool {
    if project.error.is_some()
        || project.config.is_none()
        || project.lock_busy
        || !project.reconciled_clean
    {
        return false;
    }
    let Some(remote) = project.remote.as_ref() else {
        return false;
    };
    if !remote.listed || remote.problem.is_some() || remote.synced_ms.is_none() {
        return false;
    }
    if let Some(source_name) = project.project.source.as_deref() {
        let Some(state) = sources.iter().find(|s| s.source.name == source_name) else {
            return false;
        };
        if state.asking
            || state.source.config.is_err()
            || state.source.completeness.is_partial()
            || state.problem.is_some()
            || state.source.synced_ms.is_none()
        {
            return false;
        }
    }
    true
}

fn authority_matches_wait_project(authority: &DependencyAuthority, project: Option<&str>) -> bool {
    let Some(project) = project else {
        return false;
    };
    match authority {
        DependencyAuthority::Local => false,
        DependencyAuthority::Source(src) => {
            project == src
                || project
                    .strip_prefix(src.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        }
        DependencyAuthority::RemoteProject(id) => project == id,
    }
}

struct BaseRemoteBlocks {
    unverifiable_authorities: BTreeSet<DependencyAuthority>,
    broken_links: BTreeMap<String, (Option<String>, &'static str)>,
}

fn collect_base_remote_blocks(all_bases: &[ProjectSnapshot]) -> BaseRemoteBlocks {
    let mut unverifiable_authorities = BTreeSet::new();
    let mut broken_links = BTreeMap::new();
    for local_proj in all_bases.iter().filter(|p| origin(p) == Origin::Local) {
        for row in &local_proj.tasks {
            if row.waits.is_empty() {
                continue;
            }
            let remote_links: Vec<DependencyLink> = row
                .summary
                .depends_on
                .iter()
                .filter_map(|raw| DependencyLink::parse(raw))
                .filter(|link| !link.authority.is_local())
                .collect();
            if remote_links.is_empty() {
                continue;
            }
            for wait in &row.waits {
                let Some(reason) = wait.reason else {
                    continue;
                };
                for link in remote_links.iter().filter(|l| {
                    l.uid.as_str() == wait.uid
                        && authority_matches_wait_project(&l.authority, wait.project.as_deref())
                }) {
                    match reason {
                        "unreadable_project" | "incomplete_snapshot" | "not_loaded_yet" => {
                            unverifiable_authorities.insert(link.authority.clone());
                        }
                        "not_found_in_source" | "missing" => {
                            broken_links.insert(
                                link.canonical(),
                                (
                                    wait.project
                                        .clone()
                                        .or_else(|| link.authority.label().map(str::to_string)),
                                    reason,
                                ),
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    BaseRemoteBlocks {
        unverifiable_authorities,
        broken_links,
    }
}

fn is_authority_verified(
    authority: &DependencyAuthority,
    all_bases: &[ProjectSnapshot],
    sources: &[SourceState],
    unverifiable_authorities: &BTreeSet<DependencyAuthority>,
) -> bool {
    if unverifiable_authorities.contains(authority) {
        return false;
    }
    match authority {
        DependencyAuthority::Local => true,
        DependencyAuthority::Source(src) => {
            let Some(state) = sources.iter().find(|s| s.source.name == *src) else {
                return false;
            };
            if state.asking
                || state.source.config.is_err()
                || state.source.completeness.is_partial()
                || state.problem.is_some()
                || state.source.synced_ms.is_none()
            {
                return false;
            }
            all_bases
                .iter()
                .filter(|p| {
                    p.project.source.as_deref() == Some(src.as_str())
                        && p.remote.as_ref().is_some_and(|r| r.listed)
                })
                .all(|p| is_remote_project_verified(p, sources))
        }
        DependencyAuthority::RemoteProject(project_id) => all_bases
            .iter()
            .find(|p| {
                p.project.id == *project_id && p.project.source.is_none() && p.remote.is_some()
            })
            .is_some_and(|p| is_remote_project_verified(p, sources)),
    }
}

pub(super) fn refresh(
    projects: &mut [ProjectSnapshot],
    all_bases: &[ProjectSnapshot],
    sources: &[SourceState],
) -> HashMap<String, HashMap<String, Links>> {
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
    let is_local_origin = projects.first().is_some_and(|p| origin(p) == Origin::Local);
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

    let mut remote_inputs: Vec<(
        String,
        DependencyAuthority,
        cadet_core::ProjectConfig,
        Vec<Task>,
    )> = Vec::new();
    let mut foreign_errors: BTreeMap<String, (Option<String>, &'static str)> = BTreeMap::new();
    let mut has_unverified_remote = false;

    if is_local_origin {
        let remote_links: Vec<DependencyLink> = projects
            .iter()
            .flat_map(|p| &p.tasks)
            .flat_map(|row| &row.summary.depends_on)
            .filter_map(|raw| DependencyLink::parse(raw))
            .filter(|link| !link.authority.is_local())
            .collect();
        let BaseRemoteBlocks {
            unverifiable_authorities,
            broken_links: base_broken_links,
        } = collect_base_remote_blocks(all_bases);
        let authorities: BTreeSet<DependencyAuthority> = remote_links
            .iter()
            .map(|link| link.authority.clone())
            .collect();
        for authority in &authorities {
            if !is_authority_verified(authority, all_bases, sources, &unverifiable_authorities) {
                for link in remote_links.iter().filter(|l| &l.authority == authority) {
                    foreign_errors.insert(
                        link.canonical(),
                        (
                            link.authority.label().map(str::to_string),
                            "unreadable_project",
                        ),
                    );
                }
                continue;
            }
            for remote_proj in all_bases.iter().filter(|p| match authority {
                DependencyAuthority::Source(src) => {
                    p.project.source.as_deref() == Some(src.as_str())
                        && p.remote.as_ref().is_some_and(|r| r.listed)
                }
                DependencyAuthority::RemoteProject(id) => {
                    p.project.id == *id && p.project.source.is_none() && p.remote.is_some()
                }
                DependencyAuthority::Local => false,
            }) {
                let Some(config) = remote_proj.config.clone() else {
                    continue;
                };
                let mut tasks = Vec::new();
                for row in &remote_proj.tasks {
                    let Some(uid) = TaskUid::parse(&row.summary.uid) else {
                        continue;
                    };
                    let key = DependencyLink::new(authority.clone(), uid.clone()).canonical();
                    if let Some(broken) = base_broken_links.get(&key) {
                        foreign_errors.insert(key, broken.clone());
                        continue;
                    }
                    if remote_proj
                        .remote
                        .as_ref()
                        .is_some_and(|r| r.queue.waiting(&row.summary.uid))
                    {
                        has_unverified_remote = true;
                        foreign_errors.insert(
                            key,
                            (Some(remote_proj.project.id.clone()), "not_loaded_yet"),
                        );
                        continue;
                    }
                    tasks.push(task_from_row(row, uid));
                }
                remote_inputs.push((
                    remote_proj.project.id.clone(),
                    authority.clone(),
                    config,
                    tasks,
                ));
            }
        }
    }

    let empty = BTreeSet::new();
    let incomplete = projects
        .iter()
        .any(|project| project.config.is_none() || project.lock_busy);
    let local_foreign = rows().map(|(project, config, task, _)| ForeignTask {
        project,
        authority: DependencyAuthority::Local,
        task,
        terminal: &config.workflow.terminal,
    });
    let remote_foreign = remote_inputs
        .iter()
        .flat_map(|(project, authority, config, tasks)| {
            tasks.iter().map(move |task| ForeignTask {
                project: project.as_str(),
                authority: authority.clone(),
                task,
                terminal: &config.workflow.terminal,
            })
        });
    let dependencies = DependencyGraph::with_foreign(
        std::iter::empty(),
        &[],
        &empty,
        local_foreign.chain(remote_foreign),
        std::iter::empty(),
        foreign_errors,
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
                for (idx, dep) in direct.iter_mut().enumerate() {
                    let is_local_link = row
                        .summary
                        .depends_on
                        .get(idx)
                        .and_then(|raw| DependencyLink::parse(raw))
                        .is_some_and(|link| link.authority.is_local());
                    if is_local_link && dep.project.as_ref() == Some(project_id) {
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
                row.eligibility_unknown = (incomplete || has_unverified_remote)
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
