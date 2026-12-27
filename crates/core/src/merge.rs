use crate::Task;
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskField {
    Title,
    State,
    Due,
    Priority,
    Tags,
    Prerequisites,
    Parent,
    Description,
    Custom(String),
}

impl TaskField {
    pub fn name(&self) -> &str {
        match self {
            Self::Title => "title",
            Self::State => "state",
            Self::Due => "due",
            Self::Priority => "priority",
            Self::Tags => "tags",
            Self::Prerequisites => "depends_on",
            Self::Parent => "parent",
            Self::Description => "description",
            Self::Custom(name) => name,
        }
    }
}

pub struct TaskMerge {
    pub task: Task,
    pub changed: BTreeSet<TaskField>,
    pub conflicts: BTreeSet<TaskField>,
}

pub fn merge_task(base: &Task, mine: &Task, server: &Task) -> TaskMerge {
    merge(base, mine, server, false, |_| true)
}

pub fn apply_task_edit(base: &Task, mine: &Task, current: &Task) -> TaskMerge {
    merge(base, mine, current, true, |_| true)
}

pub fn select_task_fields(base: &Task, mine: &Task, fields: &BTreeSet<TaskField>) -> Task {
    merge(base, mine, base, false, |field| fields.contains(field)).task
}

pub fn remaining_task_edit(base: &Task, mine: &Task, later_base: &Task, later: &Task) -> Task {
    let replaced = merge_task(later_base, later, later_base).changed;
    let mut remaining = merge(base, mine, base, false, |field| !replaced.contains(field)).task;
    if replaced.contains(&TaskField::Tags) {
        remaining.tags = remaining_list_edit(&base.tags, &mine.tags, &later_base.tags, &later.tags);
    }
    if replaced.contains(&TaskField::Prerequisites) {
        remaining.depends_on = remaining_list_edit(
            &base.depends_on,
            &mine.depends_on,
            &later_base.depends_on,
            &later.depends_on,
        );
    }
    remaining
}

pub fn has_other_task_changes(base: &Task, mine: &Task, server: &Task) -> bool {
    let local = merge_task(base, mine, base).changed;
    let remote = merge_task(base, server, base).changed;
    remote.difference(&local).next().is_some()
        || list_changes_outside(&base.tags, &mine.tags, &server.tags)
        || list_changes_outside(&base.depends_on, &mine.depends_on, &server.depends_on)
}

fn list_changes_outside(base: &[String], mine: &[String], server: &[String]) -> bool {
    let base: BTreeSet<_> = base.iter().collect();
    let mine: BTreeSet<_> = mine.iter().collect();
    let server: BTreeSet<_> = server.iter().collect();
    base.symmetric_difference(&server)
        .any(|value| base.contains(value) == mine.contains(value))
}

fn merge(
    base: &Task,
    mine: &Task,
    server: &Task,
    prefer_mine: bool,
    include: impl Fn(&TaskField) -> bool,
) -> TaskMerge {
    let mut result = TaskMerge {
        task: server.clone(),
        changed: BTreeSet::new(),
        conflicts: BTreeSet::new(),
    };
    macro_rules! scalar {
        ($member:ident, $field:ident) => {
            if include(&TaskField::$field) {
                let (value, conflict) = scalar(&base.$member, &mine.$member, &server.$member);
                if conflict {
                    result.conflicts.insert(TaskField::$field);
                }
                if (!conflict || prefer_mine) && value != &server.$member {
                    result.changed.insert(TaskField::$field);
                    result.task.$member = value.clone();
                }
            }
        };
    }
    scalar!(title, Title);
    scalar!(state, State);
    scalar!(due, Due);
    scalar!(priority, Priority);
    scalar!(parent, Parent);
    scalar!(body, Description);

    for (field, base, mine, server, merged) in [
        (
            TaskField::Tags,
            &base.tags,
            &mine.tags,
            &server.tags,
            &mut result.task.tags,
        ),
        (
            TaskField::Prerequisites,
            &base.depends_on,
            &mine.depends_on,
            &server.depends_on,
            &mut result.task.depends_on,
        ),
    ] {
        if include(&field)
            && let Some(value) = merge_list(base, mine, server)
        {
            result.changed.insert(field);
            *merged = value;
        }
    }

    for name in base
        .fields
        .keys()
        .chain(mine.fields.keys())
        .collect::<BTreeSet<_>>()
    {
        let field = TaskField::Custom(name.clone());
        if !include(&field) {
            continue;
        }
        let base = base.fields.get(name);
        let mine = mine.fields.get(name);
        let server = server.fields.get(name);
        let (value, conflict) = scalar(&base, &mine, &server);
        if conflict {
            result.conflicts.insert(field.clone());
        }
        if (!conflict || prefer_mine) && *value != server {
            result.changed.insert(field);
            match value {
                Some(value) => result.task.fields.insert(name.clone(), (*value).clone()),
                None => result.task.fields.remove(name),
            };
        }
    }
    result
}

fn scalar<'a, T: PartialEq>(base: &'a T, mine: &'a T, server: &'a T) -> (&'a T, bool) {
    if mine == base || mine == server {
        (server, false)
    } else {
        (mine, base != server)
    }
}

fn remaining_list_edit(
    base: &[String],
    mine: &[String],
    later_base: &[String],
    later: &[String],
) -> Vec<String> {
    let later_base: BTreeSet<_> = later_base.iter().collect();
    let later: BTreeSet<_> = later.iter().collect();
    let replaced: BTreeSet<_> = later_base.symmetric_difference(&later).copied().collect();
    let wanted = mine
        .iter()
        .filter(|value| !replaced.contains(value) || base.contains(value))
        .chain(
            base.iter()
                .filter(|value| replaced.contains(value) && !mine.contains(value)),
        )
        .cloned()
        .collect::<Vec<_>>();
    merge_list(base, &wanted, base).unwrap_or_else(|| base.to_vec())
}

fn merge_list(base: &[String], mine: &[String], server: &[String]) -> Option<Vec<String>> {
    if base == mine {
        return None;
    }
    let base_set: BTreeSet<_> = base.iter().collect();
    let mine_set: BTreeSet<_> = mine.iter().collect();
    let removed: BTreeSet<_> = base_set.difference(&mine_set).copied().collect();
    let mut present: BTreeSet<_> = server.iter().collect();
    let merged: Vec<_> = server
        .iter()
        .filter(|value| !removed.contains(value))
        .chain(
            mine.iter()
                .filter(|value| !base_set.contains(value) && present.insert(value)),
        )
        .cloned()
        .collect();
    (merged != server).then_some(merged)
}
