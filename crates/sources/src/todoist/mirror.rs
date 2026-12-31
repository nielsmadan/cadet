use super::api::{CollaboratorStateDto, DueDto, ItemDto, SyncAnswer};
use crate::adapter::ProjectAccess;
use cadet_core::BackendError;
use cadet_store_sqlite::StreamRecord;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const PROJECT: &str = "project";
const SECTION: &str = "section";
const TASK: &str = "task";
const FALLBACK_PREFIX: &str = "TASK";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Access {
    Listed,
    Unlisted,
    Lost,
    // Kept with its tasks until the user forgets it.
    Deleted,
}

impl From<Access> for ProjectAccess {
    fn from(value: Access) -> Self {
        match value {
            Access::Listed => Self::Listed,
            Access::Unlisted => Self::Unlisted,
            Access::Lost => Self::LostAccess,
            Access::Deleted => Self::Deleted,
        }
    }
}

// These are stored: a new field needs `#[serde(default)]`, or records from before are dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Project {
    pub name: String,
    pub prefix: String,
    pub access: Access,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Section {
    pub name: String,
    pub project: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Status {
    Active,
    Done,
    // Missing from a full answer, and Todoist does not say why.
    Unlisted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Due {
    pub date: String,
    pub timezone: Option<String>,
    pub rule: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Task {
    pub project: String,
    pub section: Option<String>,
    pub parent: Option<String>,
    pub content: String,
    pub description: String,
    pub priority: u8,
    pub due: Option<Due>,
    pub deadline: Option<String>,
    pub duration: Option<String>,
    pub labels: Vec<String>,
    pub assignee: Option<String>,
    pub added_at: Option<String>,
    pub updated_at: Option<String>,
    pub completed_at: Option<String>,
    pub status: Status,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Mirror {
    pub projects: BTreeMap<String, Project>,
    pub sections: BTreeMap<String, Section>,
    pub tasks: BTreeMap<String, Task>,
}

impl From<&DueDto> for Due {
    fn from(due: &DueDto) -> Self {
        Self {
            date: due.date.clone(),
            timezone: due.timezone.clone(),
            rule: due
                .is_recurring
                .then(|| due.string.clone().unwrap_or_else(|| "recurring".into())),
        }
    }
}

fn required<T>(value: Option<T>, kind: &str, id: &str, field: &str) -> Result<T, BackendError> {
    value.ok_or_else(|| {
        BackendError::Io(format!("Todoist sent {kind} `{id}` without its `{field}`"))
    })
}

fn has_left(state: &CollaboratorStateDto) -> bool {
    state.is_deleted || matches!(state.state.as_deref(), Some("deleted" | "inactive"))
}

fn completed_since(item: &ItemDto, last_sync: Option<jiff::Timestamp>) -> bool {
    let completed = item
        .completed_at
        .as_deref()
        .and_then(|raw| raw.parse::<jiff::Timestamp>().ok());
    matches!((completed, last_sync), (Some(completed), Some(last)) if completed >= last)
}

impl Task {
    fn from_item(item: &ItemDto) -> Result<Self, BackendError> {
        Ok(Self {
            project: required(item.project_id.clone(), TASK, &item.id, "project_id")?,
            section: item.section_id.clone(),
            parent: item.parent_id.clone(),
            content: required(item.content.clone(), TASK, &item.id, "content")?,
            description: item.description.clone().unwrap_or_default(),
            priority: item.priority.unwrap_or(1),
            due: item.due.as_ref().map(Due::from),
            deadline: item.deadline.as_ref().map(|deadline| deadline.date.clone()),
            duration: item
                .duration
                .as_ref()
                .map(|duration| format!("{} {}", duration.amount, duration.unit)),
            labels: item.labels.clone(),
            assignee: item.responsible_uid.clone(),
            added_at: item.added_at.clone(),
            updated_at: item.updated_at.clone(),
            completed_at: item.completed_at.clone(),
            status: if item.checked {
                Status::Done
            } else {
                Status::Active
            },
        })
    }
}

fn record<T: Serialize>(
    kind: &str,
    id: &str,
    project: &str,
    value: &T,
) -> Result<StreamRecord, BackendError> {
    Ok(StreamRecord {
        kind: kind.to_string(),
        provider_id: id.to_string(),
        project: Some(project.to_string()),
        payload: serde_json::to_string(value).map_err(|err| BackendError::Io(err.to_string()))?,
    })
}

impl Mirror {
    // Leaves out records another version wrote differently, and says whether there were none.
    pub fn from_records(records: &[StreamRecord]) -> (Self, bool) {
        let mut mirror = Self::default();
        let mut is_complete = true;
        for record in records {
            is_complete &= mirror.insert_record(record).is_ok();
        }
        (mirror, is_complete)
    }

    fn insert_record(&mut self, record: &StreamRecord) -> Result<(), serde_json::Error> {
        let id = record.provider_id.clone();
        match record.kind.as_str() {
            PROJECT => {
                self.projects
                    .insert(id, serde_json::from_str(&record.payload)?);
            }
            SECTION => {
                self.sections
                    .insert(id, serde_json::from_str(&record.payload)?);
            }
            TASK => {
                self.tasks
                    .insert(id, serde_json::from_str(&record.payload)?);
            }
            _ => {}
        }
        Ok(())
    }

    pub fn to_records(&self) -> Result<Vec<StreamRecord>, BackendError> {
        let projects = self
            .projects
            .iter()
            .map(|(id, value)| record(PROJECT, id, id, value));
        let sections = self
            .sections
            .iter()
            .map(|(id, value)| record(SECTION, id, &value.project, value));
        let tasks = self
            .tasks
            .iter()
            .map(|(id, value)| record(TASK, id, &value.project, value));
        projects.chain(sections).chain(tasks).collect()
    }

    pub fn apply(
        &self,
        answer: &SyncAnswer,
        me: &str,
        last_sync: Option<jiff::Timestamp>,
    ) -> Result<Self, BackendError> {
        let mut next = self.clone();
        next.apply_projects(answer)?;
        next.close_projects(answer, me);
        next.apply_sections(answer)?;
        for item in &answer.items {
            next.apply_item(item, last_sync)?;
        }
        if answer.full_sync {
            next.mark_missing(answer);
        }
        Ok(next)
    }

    // A project this account left can be followed by a deletion of it, which is not to be believed.
    fn close_projects(&mut self, answer: &SyncAnswer, me: &str) {
        for state in &answer.collaborator_states {
            if state.user_id == me
                && has_left(state)
                && let Some(project) = self.projects.get_mut(&state.project_id)
            {
                project.access = Access::Lost;
            }
        }
        for deleted in answer.projects.iter().filter(|project| project.is_deleted) {
            if let Some(project) = self.projects.get_mut(&deleted.id)
                && project.access != Access::Lost
            {
                project.access = Access::Deleted;
            }
        }
    }

    // What such a project held is kept as it was last seen.
    fn is_closed(&self, project: &str) -> bool {
        self.projects
            .get(project)
            .is_some_and(|project| matches!(project.access, Access::Lost | Access::Deleted))
    }

    fn apply_projects(&mut self, answer: &SyncAnswer) -> Result<(), BackendError> {
        let live: BTreeMap<&str, _> = answer
            .projects
            .iter()
            .filter(|project| !project.is_deleted)
            .map(|project| (project.id.as_str(), project))
            .collect();
        for (id, project) in live {
            let name = required(project.name.clone(), PROJECT, id, "name")?;
            let prefix = match self.projects.get(id) {
                Some(known) => known.prefix.clone(),
                None => self.free_prefix(&name),
            };
            let access = if project.is_archived {
                Access::Unlisted
            } else {
                Access::Listed
            };
            let project = Project {
                name,
                prefix,
                access,
            };
            self.projects.insert(id.to_string(), project);
        }
        Ok(())
    }

    fn apply_sections(&mut self, answer: &SyncAnswer) -> Result<(), BackendError> {
        for section in &answer.sections {
            if section.is_deleted {
                let home = self.sections.get(&section.id).map(|known| &known.project);
                if !home.is_some_and(|home| self.is_closed(home)) {
                    self.sections.remove(&section.id);
                }
                continue;
            }
            let id = &section.id;
            let value = Section {
                name: required(section.name.clone(), SECTION, id, "name")?,
                project: required(section.project_id.clone(), SECTION, id, "project_id")?,
            };
            self.sections.insert(id.clone(), value);
        }
        Ok(())
    }

    fn apply_item(
        &mut self,
        item: &ItemDto,
        last_sync: Option<jiff::Timestamp>,
    ) -> Result<(), BackendError> {
        let known = self.tasks.get(&item.id);
        if item.is_deleted {
            if !known.is_some_and(|task| self.is_closed(&task.project)) {
                self.tasks.remove(&item.id);
            }
            return Ok(());
        }
        if item.checked && known.is_none() && !completed_since(item, last_sync) {
            return Ok(());
        }
        self.tasks.insert(item.id.clone(), Task::from_item(item)?);
        Ok(())
    }

    fn mark_missing(&mut self, answer: &SyncAnswer) {
        let projects: BTreeSet<&str> = answer.projects.iter().map(|p| p.id.as_str()).collect();
        for (id, project) in &mut self.projects {
            if project.access == Access::Listed && !projects.contains(id.as_str()) {
                project.access = Access::Unlisted;
            }
        }
        let items: BTreeSet<&str> = answer.items.iter().map(|item| item.id.as_str()).collect();
        for (id, task) in &mut self.tasks {
            let listed = self
                .projects
                .get(&task.project)
                .is_some_and(|project| project.access == Access::Listed);
            if listed && task.status == Status::Active && !items.contains(id.as_str()) {
                task.status = Status::Unlisted;
            }
        }
    }

    // Tasks that were active in `self` and that `next` could not find any more.
    pub fn newly_unlisted(&self, next: &Self) -> BTreeSet<String> {
        next.tasks
            .iter()
            .filter(|(id, task)| {
                task.status == Status::Unlisted
                    && self
                        .tasks
                        .get(*id)
                        .is_some_and(|before| before.status == Status::Active)
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    // The projects that `next` has moved tasks into.
    pub fn moved_into(&self, next: &Self) -> BTreeSet<String> {
        next.tasks
            .iter()
            .filter(|(id, task)| {
                self.tasks
                    .get(*id)
                    .is_some_and(|before| before.project != task.project)
            })
            .map(|(_, task)| task.project.clone())
            .collect()
    }

    pub fn complete(&mut self, item: &ItemDto) {
        if let Some(task) = self.tasks.get_mut(&item.id) {
            task.status = Status::Done;
            task.completed_at = item.completed_at.clone();
            task.updated_at = item
                .updated_at
                .clone()
                .or_else(|| item.completed_at.clone());
        }
    }

    fn free_prefix(&self, name: &str) -> String {
        let letters: String = name
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(4)
            .collect();
        let base = if letters.chars().any(|c| c.is_ascii_alphabetic()) {
            letters.to_ascii_uppercase()
        } else {
            FALLBACK_PREFIX.to_string()
        };
        let taken: BTreeSet<&str> = self.projects.values().map(|p| p.prefix.as_str()).collect();
        std::iter::once(base.clone())
            .chain((2u32..).map(|n| format!("{base}{n}")))
            .find(|candidate| !taken.contains(candidate.as_str()))
            .unwrap_or(base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const ME: &str = "u-1";

    fn answer(full: bool, rest: Value) -> SyncAnswer {
        let mut value = json!({"sync_token": "c", "full_sync": full});
        for (key, part) in rest.as_object().unwrap() {
            value[key] = part.clone();
        }
        serde_json::from_value(value).unwrap()
    }

    fn item(id: &str, project: &str) -> Value {
        json!({"id": id, "project_id": project, "content": id, "priority": 1})
    }

    fn start() -> Mirror {
        let first = answer(
            true,
            json!({
                "projects": [{"id": "p-A", "name": "Home"}, {"id": "p-B", "name": "Garden"}],
                "items": [item("t-01", "p-A"), item("t-02", "p-A"), item("t-03", "p-B")],
            }),
        );
        Mirror::default().apply(&first, ME, None).unwrap()
    }

    fn after(mirror: &Mirror, full: bool, rest: Value) -> Mirror {
        let last = Some("2026-03-28T10:00:00Z".parse().unwrap());
        mirror.apply(&answer(full, rest), ME, last).unwrap()
    }

    fn status(mirror: &Mirror, id: &str) -> Option<Status> {
        mirror.tasks.get(id).map(|task| task.status)
    }

    fn access(mirror: &Mirror, id: &str) -> Option<Access> {
        mirror.projects.get(id).map(|project| project.access)
    }

    #[test]
    fn records_round_trip() {
        let mirror = start();
        let records = mirror.to_records().unwrap();
        assert_eq!(Mirror::from_records(&records), (mirror, true));
    }

    #[test]
    fn a_rename_keeps_the_prefix_the_keys_were_given() {
        let next = after(
            &start(),
            false,
            json!({"projects": [{"id": "p-A", "name": "House"}]}),
        );
        assert_eq!(next.projects["p-A"].name, "House");
        assert_eq!(next.projects["p-A"].prefix, "HOME");
    }

    #[test]
    fn similar_names_get_different_prefixes() {
        let next = after(
            &start(),
            false,
            json!({"projects": [{"id": "p-C", "name": "Homework"}, {"id": "p-D", "name": "Дом"}]}),
        );
        assert_eq!(next.projects["p-C"].prefix, "HOME2");
        assert_eq!(next.projects["p-D"].prefix, "TASK");
    }

    #[test]
    fn a_task_the_delta_does_not_name_is_unchanged() {
        let next = after(&start(), false, json!({"items": [item("t-01", "p-B")]}));
        assert_eq!(next.tasks["t-01"].project, "p-B");
        assert_eq!(next.tasks["t-02"], start().tasks["t-02"]);
    }

    #[test]
    fn a_completed_task_stays_as_done_and_a_deleted_one_goes() {
        let mut done = item("t-01", "p-A");
        done["checked"] = json!(true);
        let next = after(
            &start(),
            false,
            json!({"items": [done, {"id": "t-02", "is_deleted": true}]}),
        );
        assert_eq!(status(&next, "t-01"), Some(Status::Done));
        assert_eq!(status(&next, "t-02"), None);
    }

    #[test]
    fn a_completion_from_before_the_last_sync_is_not_imported() {
        let mut old = item("t-90", "p-A");
        old["checked"] = json!(true);
        old["completed_at"] = json!("2026-03-28T09:59:59Z");
        let mut new = item("t-91", "p-A");
        new["checked"] = json!(true);
        new["completed_at"] = json!("2026-03-28T10:00:01Z");
        let next = after(&start(), false, json!({"items": [old, new]}));
        assert_eq!(status(&next, "t-90"), None);
        assert_eq!(status(&next, "t-91"), Some(Status::Done));
    }

    #[test]
    fn leaving_a_shared_project_is_lost_access_even_when_tombstones_come_with_it() {
        let next = after(
            &start(),
            false,
            json!({
                "projects": [{"id": "p-A", "is_deleted": true}],
                "items": [{"id": "t-01", "is_deleted": true}],
                "collaborator_states": [
                    {"project_id": "p-A", "user_id": ME, "state": "active", "is_deleted": true}
                ],
            }),
        );
        assert_eq!(access(&next, "p-A"), Some(Access::Lost));
        assert_eq!(status(&next, "t-01"), Some(Status::Active));
    }

    #[test]
    fn another_collaborator_leaving_changes_nothing() {
        let next = after(
            &start(),
            false,
            json!({"collaborator_states": [
                {"project_id": "p-A", "user_id": "u-2", "state": "deleted", "is_deleted": true}
            ]}),
        );
        assert_eq!(next, start());
    }

    #[test]
    fn lost_access_is_not_taken_for_a_deletion_that_is_reported_later() {
        let left = after(
            &start(),
            false,
            json!({"collaborator_states": [
                {"project_id": "p-A", "user_id": ME, "state": "deleted", "is_deleted": true}
            ]}),
        );
        let next = after(
            &left,
            false,
            json!({
                "projects": [{"id": "p-A", "is_deleted": true}],
                "items": [{"id": "t-01", "is_deleted": true}],
            }),
        );
        assert_eq!(access(&next, "p-A"), Some(Access::Lost));
        assert_eq!(status(&next, "t-01"), Some(Status::Active));
    }

    #[test]
    fn a_deleted_project_keeps_what_was_not_moved_out_of_it() {
        let before = after(
            &start(),
            false,
            json!({"sections": [{"id": "s-1", "project_id": "p-A", "name": "Kitchen"}]}),
        );
        let next = after(
            &before,
            false,
            json!({
                "projects": [{"id": "p-A", "is_deleted": true}],
                "sections": [{"id": "s-1", "is_deleted": true}],
                "items": [item("t-01", "p-B"), {"id": "t-02", "is_deleted": true}],
            }),
        );
        assert_eq!(access(&next, "p-A"), Some(Access::Deleted));
        assert_eq!(next.tasks["t-01"].project, "p-B");
        assert_eq!(next.tasks["t-02"].project, "p-A");
        assert_eq!(next.sections["s-1"].name, "Kitchen");
    }

    #[test]
    fn a_new_project_does_not_get_the_prefix_of_a_deleted_one() {
        let gone = after(
            &start(),
            false,
            json!({"projects": [{"id": "p-A", "is_deleted": true}]}),
        );
        let next = after(
            &gone,
            false,
            json!({"projects": [{"id": "p-C", "name": "Home"}]}),
        );
        assert_eq!(next.projects["p-C"].prefix, "HOME2");
    }

    #[test]
    fn an_archived_project_is_unlisted_with_its_tasks_kept() {
        let next = after(
            &start(),
            false,
            json!({"projects": [{"id": "p-A", "name": "Home", "is_archived": true}]}),
        );
        assert_eq!(access(&next, "p-A"), Some(Access::Unlisted));
        assert_eq!(status(&next, "t-01"), Some(Status::Active));
    }

    #[test]
    fn a_task_missing_from_a_full_answer_is_unlisted_until_it_comes_back() {
        let full = json!({
            "projects": [{"id": "p-A", "name": "Home"}, {"id": "p-B", "name": "Garden"}],
            "items": [item("t-01", "p-A"), item("t-03", "p-B")],
        });
        let before = start();
        let next = after(&before, true, full);
        assert_eq!(status(&next, "t-02"), Some(Status::Unlisted));
        assert_eq!(
            before.newly_unlisted(&next),
            BTreeSet::from(["t-02".to_string()])
        );
        let back = after(&next, false, json!({"items": [item("t-02", "p-A")]}));
        assert_eq!(status(&back, "t-02"), Some(Status::Active));
    }

    #[test]
    fn a_project_missing_from_a_full_answer_keeps_its_tasks_unjudged() {
        let full = json!({
            "projects": [{"id": "p-B", "name": "Garden"}],
            "items": [item("t-03", "p-B")],
        });
        let next = after(&start(), true, full);
        assert_eq!(access(&next, "p-A"), Some(Access::Unlisted));
        assert_eq!(status(&next, "t-01"), Some(Status::Active));
    }

    #[test]
    fn a_task_without_its_content_is_refused() {
        let broken = answer(
            false,
            json!({"items": [{"id": "t-01", "project_id": "p-A"}]}),
        );
        let error = start().apply(&broken, ME, None).unwrap_err();
        assert!(
            error.to_string().contains("`t-01` without its `content`"),
            "{error}"
        );
    }
}
