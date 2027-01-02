use super::mirror::{Due, Mirror, Status, Task};
use crate::identity::{ProviderTaskId, ProviderTaskRecord};
use cadet_core::{
    BackendError, Cursor, FieldDef, FieldType, FieldValue, Priorities, Priority, ProjectConfig,
    TaskUid, Workflow, revision,
};
use std::collections::BTreeMap;

const OPEN: &str = "open";
const DONE: &str = "done";
const UNLISTED: &str = "unlisted";
const LOWEST_PRIORITY: &str = "p4";
const PRIORITIES: [(&str, u8); 4] = [("p1", 4), ("p2", 3), ("p3", 2), (LOWEST_PRIORITY, 1)];
const TASK_URL: &str = "https://app.todoist.com/app/task/";

const FIELDS: &[(&str, FieldType)] = &[
    ("due_at", FieldType::Str),
    ("repeats", FieldType::Str),
    ("deadline", FieldType::Date),
    ("duration", FieldType::Str),
    ("section", FieldType::Str),
    ("assignee", FieldType::Str),
    ("completed_at", FieldType::Str),
    ("url", FieldType::Str),
];

pub(crate) fn project_config(mirror: &Mirror, id: &str) -> Option<ProjectConfig> {
    let project = mirror.projects.get(id)?;
    Some(ProjectConfig {
        id: id.to_string(),
        name: project.name.clone(),
        prefix: project.prefix.clone(),
        prefix_aliases: Vec::new(),
        include: Vec::new(),
        exclude: Vec::new(),
        workflow: Workflow {
            states: [OPEN, UNLISTED, DONE].map(String::from).to_vec(),
            initial: OPEN.into(),
            terminal: vec![DONE.into()],
            transitions: BTreeMap::new(),
        },
        priorities: Priorities {
            values: PRIORITIES.map(|(name, _)| name.to_string()).to_vec(),
            default: LOWEST_PRIORITY.into(),
        },
        defaults: Default::default(),
        fields: FIELDS
            .iter()
            .map(|(name, ty)| FieldDef {
                name: name.to_string(),
                ty: ty.clone(),
                required: false,
                default: None,
                label: None,
            })
            .collect(),
        require_hold_reason: false,
    })
}

pub(crate) fn project_tasks(
    mirror: &Mirror,
    id: &str,
    me: &str,
) -> Result<Vec<ProviderTaskRecord>, BackendError> {
    mirror
        .tasks
        .iter()
        .filter(|(_, task)| task.project == id)
        .map(|(task_id, task)| task_record(mirror, task_id, task, me))
        .collect()
}

// Includes exact title, body and tags so whitespace-only changes still refresh the cache.
pub(crate) fn fingerprint(config_toml: &str, tasks: &[cadet_core::Task]) -> Cursor {
    let mut parts = vec![config_toml.to_string()];
    for task in tasks {
        parts.push(task.uid.as_str().to_string());
        parts.push(task.key.to_string());
        parts.push(task.updated.to_string());
        parts.push(revision(task).as_str().to_string());
        parts.push(task.title.len().to_string());
        parts.push(task.title.clone());
        parts.push(task.body.len().to_string());
        parts.push(task.body.clone());
        parts.push(task.tags.len().to_string());
        parts.extend(task.tags.iter().cloned());
    }
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    Cursor(TaskUid::derived(&parts).as_str().as_bytes().to_vec())
}

fn task_record(
    mirror: &Mirror,
    id: &str,
    task: &Task,
    me: &str,
) -> Result<ProviderTaskRecord, BackendError> {
    let added = timestamp(id, task.added_at.as_deref())?;
    let updated = timestamp(id, task.updated_at.as_deref())?;
    let known = added.or(updated).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    Ok(ProviderTaskRecord {
        id: ProviderTaskId::account_wide(id),
        title: task.content.clone(),
        state: match task.status {
            Status::Active => OPEN,
            Status::Done => DONE,
            Status::Unlisted => UNLISTED,
        }
        .into(),
        created: added.unwrap_or(known),
        updated: updated.unwrap_or(known),
        due: task.due.as_ref().map(calendar_day),
        priority: Priority::new(priority_name(task.priority).unwrap_or(LOWEST_PRIORITY)),
        tags: task.labels.clone(),
        parent_id: task.parent.as_deref().map(ProviderTaskId::account_wide),
        depends_on: Vec::new(),
        fields: fields(mirror, id, task, me),
        body: task.description.clone(),
    })
}

pub(crate) fn priority_name(provider: u8) -> Option<&'static str> {
    PRIORITIES
        .iter()
        .find(|(_, value)| *value == provider)
        .map(|(name, _)| *name)
}

pub(crate) fn provider_priority(name: &str) -> Option<u8> {
    PRIORITIES
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, value)| *value)
}

fn timestamp(id: &str, raw: Option<&str>) -> Result<Option<jiff::Timestamp>, BackendError> {
    raw.map(|raw| {
        raw.parse().map_err(|_| {
            BackendError::Io(format!("Todoist sent task `{id}` with an unreadable time"))
        })
    })
    .transpose()
}

fn fields(mirror: &Mirror, id: &str, task: &Task, me: &str) -> BTreeMap<String, FieldValue> {
    let section = task
        .section
        .as_ref()
        .and_then(|section| mirror.sections.get(section))
        .map(|section| section.name.clone());
    let assignee = task
        .assignee
        .as_deref()
        .map(|id| if id == me { "me" } else { id }.to_string());
    let completed_at = (task.status == Status::Done)
        .then(|| task.completed_at.clone())
        .flatten();
    [
        ("due_at", task.due.as_ref().and_then(exact_time)),
        (
            "repeats",
            task.due.as_ref().and_then(|due| due.rule.clone()),
        ),
        ("duration", task.duration.clone()),
        ("section", section),
        ("assignee", assignee),
        ("completed_at", completed_at),
        ("url", Some(format!("{TASK_URL}{id}"))),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_string(), FieldValue::Str(value?))))
    .chain(
        task.deadline
            .clone()
            .map(|date| ("deadline".to_string(), FieldValue::Date(date))),
    )
    .collect()
}

fn zoned(due: &Due) -> Option<jiff::ZonedDateTime> {
    let at: jiff::Timestamp = due.date.parse().ok()?;
    at.in_tz(due.timezone.as_deref()?).ok()
}

// The day in the task's own zone; a floating time already is local.
fn calendar_day(due: &Due) -> String {
    match zoned(due) {
        Some(at) => at.date().to_string(),
        None => due.date.chars().take_while(|c| *c != 'T').collect(),
    }
}

fn exact_time(due: &Due) -> Option<String> {
    match zoned(due) {
        Some(at) => Some(at.to_string()),
        None => due.date.contains('T').then(|| due.date.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::mirror::{Access, Project, Section};
    use super::*;

    fn due(date: &str, timezone: Option<&str>) -> Due {
        Due {
            date: date.into(),
            timezone: timezone.map(Into::into),
            rule: None,
        }
    }

    fn mirror(task: Task) -> Mirror {
        let project = Project {
            name: "Garden".into(),
            prefix: "GARD".into(),
            access: Access::Listed,
        };
        let section = Section {
            name: "Beds".into(),
            project: "p-B".into(),
        };
        Mirror {
            projects: BTreeMap::from([("p-B".into(), project)]),
            sections: BTreeMap::from([("s-1".into(), section)]),
            tasks: BTreeMap::from([("t-03".into(), task)]),
        }
    }

    fn task() -> Task {
        Task {
            project: "p-B".into(),
            section: Some("s-1".into()),
            parent: Some("t-01".into()),
            content: "**water** plants".into(),
            description: "literal *text*".into(),
            priority: 4,
            due: Some(due("2026-03-28T07:00:00Z", Some("Europe/Berlin"))),
            deadline: Some("2026-04-01".into()),
            duration: Some("30 minute".into()),
            labels: vec!["outside".into()],
            assignee: Some("u-1".into()),
            added_at: Some("2026-03-01T08:00:00.123456Z".into()),
            updated_at: None,
            completed_at: None,
            status: Status::Active,
        }
    }

    fn only(task: Task) -> ProviderTaskRecord {
        let mut records = project_tasks(&mirror(task), "p-B", "u-1").unwrap();
        assert_eq!(records.len(), 1);
        records.remove(0)
    }

    fn text(record: &ProviderTaskRecord, name: &str) -> Option<String> {
        match record.fields.get(name) {
            Some(FieldValue::Str(value) | FieldValue::Date(value)) => Some(value.clone()),
            _ => None,
        }
    }

    #[test]
    fn eight_in_berlin_stays_eight_across_the_clock_change() {
        for (utc, day, local) in [
            (
                "2026-03-28T07:00:00Z",
                "2026-03-28",
                "2026-03-28T08:00:00+01:00[Europe/Berlin]",
            ),
            (
                "2026-03-29T06:00:00Z",
                "2026-03-29",
                "2026-03-29T08:00:00+02:00[Europe/Berlin]",
            ),
        ] {
            let due = due(utc, Some("Europe/Berlin"));
            assert_eq!(calendar_day(&due), day);
            assert_eq!(exact_time(&due).as_deref(), Some(local));
        }
    }

    #[test]
    fn a_late_evening_keeps_the_day_of_its_own_zone() {
        let due = due("2026-03-28T23:30:00Z", Some("Asia/Tokyo"));
        assert_eq!(calendar_day(&due), "2026-03-29");
    }

    #[test]
    fn a_floating_time_is_shown_as_sent() {
        let due = due("2026-03-28T08:00:00", None);
        assert_eq!(calendar_day(&due), "2026-03-28");
        assert_eq!(exact_time(&due).as_deref(), Some("2026-03-28T08:00:00"));
    }

    #[test]
    fn a_whole_day_has_no_exact_time() {
        let due = due("2026-03-28", None);
        assert_eq!(calendar_day(&due), "2026-03-28");
        assert_eq!(exact_time(&due), None);
    }

    #[test]
    fn content_and_provider_values_arrive_unchanged() {
        let record = only(task());
        assert_eq!(record.title, "**water** plants");
        assert_eq!(record.body, "literal *text*");
        assert_eq!(record.priority.as_str(), "p1");
        assert_eq!(record.parent_id, Some(ProviderTaskId::account_wide("t-01")));
        assert_eq!(text(&record, "section").as_deref(), Some("Beds"));
        assert_eq!(text(&record, "assignee").as_deref(), Some("me"));
        assert_eq!(text(&record, "deadline").as_deref(), Some("2026-04-01"));
        assert_eq!(
            text(&record, "url").as_deref(),
            Some("https://app.todoist.com/app/task/t-03")
        );
    }

    #[test]
    fn priorities_map_both_ways_and_nothing_else_is_accepted() {
        for (name, provider) in [("p1", 4), ("p2", 3), ("p3", 2), ("p4", 1)] {
            assert_eq!(provider_priority(name), Some(provider));
            assert_eq!(priority_name(provider), Some(name));
        }
        for name in ["P1", "p0", "p5", "4", "high", ""] {
            assert_eq!(provider_priority(name), None, "{name}");
        }
        for provider in [0, 5] {
            assert_eq!(priority_name(provider), None, "{provider}");
        }
    }

    #[test]
    fn a_label_that_changes_only_in_spaces_refreshes_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let cursor = |labels: &[&str]| {
            let labels = labels.iter().map(|label| label.to_string()).collect();
            let record = only(Task { labels, ..task() });
            let tasks = crate::identity::map_provider_tasks(
                Some(&index),
                "key",
                "p-B",
                "GARD",
                vec![record],
            );
            fingerprint("", &tasks.unwrap())
        };
        assert_ne!(cursor(&["home"]), cursor(&["home "]));
        assert_eq!(cursor(&["home"]), cursor(&["home"]));
    }

    #[test]
    fn somebody_elses_task_names_their_id() {
        let record = only(Task {
            assignee: Some("u-2".into()),
            ..task()
        });
        assert_eq!(text(&record, "assignee").as_deref(), Some("u-2"));
    }

    #[test]
    fn the_config_survives_being_written_and_read() {
        let config = project_config(&mirror(task()), "p-B").unwrap();
        assert_eq!(ProjectConfig::parse(&config.render_toml()).unwrap(), config);
    }
}
