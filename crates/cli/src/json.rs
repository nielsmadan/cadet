use cadet_app::{CompletedParent, TaskHierarchy};
use cadet_core::{
    Dependency, FieldValue, ParentLink, Revision, SubTaskCounts, SubTaskItem, Task, TaskKey,
};
use cadet_sources::ProjectNames;
use cadet_store_sqlite::TaskSummary;
use serde::Serialize;
use std::collections::BTreeMap;

pub(crate) const SCHEMA_VERSION: u8 = 1;

#[derive(Serialize)]
pub struct ListOutput {
    schema_version: u8,
    tasks: Vec<TaskSummaryOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

impl ListOutput {
    pub fn new(tasks: Vec<TaskSummaryOutput>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            tasks,
            cached: None,
            as_of: None,
            warnings: Vec::new(),
        }
    }

    pub fn with_meta(mut self, cached: bool, as_of: Option<String>, warnings: Vec<String>) -> Self {
        self.cached = cached.then_some(true);
        self.as_of = if cached { as_of } else { None };
        self.warnings = warnings;
        self
    }
}

#[derive(Serialize)]
pub(crate) struct KeyOutput {
    pub(crate) key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) server_key: Option<String>,
}

impl KeyOutput {
    pub(crate) fn new(names: &ProjectNames, key: &TaskKey) -> Self {
        Self::in_project(names, &names.id, key)
    }

    fn in_project(names: &ProjectNames, project: &str, key: &TaskKey) -> Self {
        let client = names.client_key_in(project, key);
        Self {
            key: client.to_string(),
            server_key: (client.as_ref() != key).then(|| key.to_string()),
        }
    }

    pub(crate) fn from_text(names: &ProjectNames, project: Option<&str>, raw: &str) -> Self {
        let client = names.client_key_text(project, raw);
        Self {
            server_key: (client != raw).then(|| raw.to_string()),
            key: client.into_owned(),
        }
    }
}

#[derive(Serialize)]
pub struct MovedFromOutput {
    project: String,
    #[serde(flatten)]
    key: KeyOutput,
}

#[derive(Serialize)]
pub struct ShowOutput {
    schema_version: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    moved_from: Option<MovedFromOutput>,
    task: TaskOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

impl ShowOutput {
    pub fn new(task: TaskOutput) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            moved_from: None,
            task,
            revision: None,
            cached: None,
            as_of: None,
            warnings: Vec::new(),
        }
    }

    pub fn with_revision(mut self, revision: Revision) -> Self {
        self.revision = Some(revision.as_str().to_string());
        self
    }

    pub fn with_moved_from(mut self, names: &ProjectNames, key: &TaskKey) -> Self {
        self.moved_from = Some(MovedFromOutput {
            project: names.id.clone(),
            key: KeyOutput::new(names, key),
        });
        self
    }

    pub fn with_meta(mut self, cached: bool, as_of: Option<String>, warnings: Vec<String>) -> Self {
        self.cached = cached.then_some(true);
        self.as_of = if cached { as_of } else { None };
        self.warnings = warnings;
        self
    }
}

#[derive(Serialize)]
pub struct TaskSummaryOutput {
    project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_name: Option<String>,
    uid: String,
    #[serde(flatten)]
    key: KeyOutput,
    title: String,
    state: String,
    updated: Option<String>,
    priority: String,
    due: Option<String>,
    tags: Vec<String>,
    fields: BTreeMap<String, JsonFieldValue>,
    depends_on: Vec<DependencyOutput>,
    waits: Vec<DependencyOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sub_tasks: Option<SubTaskCountsOutput>,
}

impl TaskSummaryOutput {
    pub fn from_summary(
        names: &ProjectNames,
        task: &TaskSummary,
        dependencies: &[Dependency],
        counts: Option<SubTaskCounts>,
    ) -> Self {
        Self {
            project: names.id.clone(),
            project_name: names.name().map(str::to_string),
            uid: task.uid.clone(),
            key: KeyOutput::new(names, &task.key),
            title: task.title.clone(),
            state: task.state.clone(),
            updated: task.updated.clone(),
            priority: task.priority.as_str().to_string(),
            due: task.due.clone(),
            tags: task.tags.clone(),
            fields: fields(&task.fields),
            depends_on: dependencies
                .iter()
                .map(|d| DependencyOutput::new(names, d))
                .collect(),
            waits: dependencies
                .iter()
                .filter(|d| d.reason.is_some())
                .map(|d| DependencyOutput::new(names, d))
                .collect(),
            sub_tasks: counts
                .filter(|c| c.total > 0)
                .map(SubTaskCountsOutput::from),
        }
    }
}

#[derive(Serialize)]
pub struct TaskOutput {
    project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_name: Option<String>,
    uid: String,
    #[serde(flatten)]
    key: KeyOutput,
    title: String,
    state: String,
    priority: String,
    due: Option<String>,
    tags: Vec<String>,
    fields: BTreeMap<String, JsonFieldValue>,
    depends_on: Vec<DependencyOutput>,
    waits: Vec<DependencyOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<ParentOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sub_tasks: Option<SubTaskCountsOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<SubTaskOutput>,
    created: String,
    updated: String,
    renumbered_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_renumbered_from: Option<String>,
    possible_duplicate_of: Option<String>,
    body: String,
}

impl TaskOutput {
    pub fn from_task(
        names: &ProjectNames,
        task: &Task,
        dependencies: &[Dependency],
        hierarchy: Option<&TaskHierarchy>,
    ) -> Self {
        let from = task
            .renumbered_from
            .as_ref()
            .map(|key| KeyOutput::new(names, key));
        Self {
            project: names.id.clone(),
            project_name: names.name().map(str::to_string),
            uid: task.uid.as_str().to_string(),
            key: KeyOutput::new(names, &task.key),
            title: task.title.clone(),
            state: task.state.clone(),
            priority: task.priority.as_str().to_string(),
            due: task.due.clone(),
            tags: task.tags.clone(),
            fields: fields(&task.fields),
            depends_on: dependencies
                .iter()
                .map(|d| DependencyOutput::new(names, d))
                .collect(),
            waits: dependencies
                .iter()
                .filter(|d| d.reason.is_some())
                .map(|d| DependencyOutput::new(names, d))
                .collect(),
            parent: hierarchy
                .and_then(|h| h.parent.as_ref())
                .map(|parent| ParentOutput::new(names, parent)),
            sub_tasks: hierarchy
                .and_then(|h| h.counts)
                .filter(|c| c.total > 0)
                .map(SubTaskCountsOutput::from),
            children: hierarchy
                .map(|h| {
                    h.sub_tasks
                        .iter()
                        .map(|child| SubTaskOutput::new(names, child))
                        .collect()
                })
                .unwrap_or_default(),
            created: task.created.to_string(),
            updated: task.updated.to_string(),
            renumbered_from: from.as_ref().map(|k| k.key.clone()),
            server_renumbered_from: from.and_then(|k| k.server_key),
            possible_duplicate_of: task
                .possible_duplicate_of
                .as_ref()
                .map(|uid| uid.as_str().to_string()),
            body: task.body.clone(),
        }
    }
}

#[derive(Serialize)]
pub struct StateChangeOutput {
    schema_version: u8,
    tasks: Vec<StateChangeTask>,
    unblocked: Option<Vec<StateChangeTask>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parents_completed: Vec<CompletedParentOutput>,
}

impl StateChangeOutput {
    pub fn new(names: &ProjectNames, report: &cadet_app::StateChangeReport) -> Self {
        let task = |task: &Task| StateChangeTask {
            uid: task.uid.as_str().to_string(),
            key: KeyOutput::new(names, &task.key),
            title: task.title.clone(),
            state: task.state.clone(),
        };
        Self {
            schema_version: SCHEMA_VERSION,
            tasks: report.tasks.iter().map(task).collect(),
            unblocked: report
                .unblocked
                .as_ref()
                .map(|tasks| tasks.iter().map(task).collect()),
            parents_completed: report
                .completed_parents
                .iter()
                .map(|parent| CompletedParentOutput::new(names, parent))
                .collect(),
        }
    }
}

#[derive(Serialize)]
pub struct ParentOutput {
    uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_key: Option<String>,
    title: Option<String>,
    state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

impl ParentOutput {
    pub(crate) fn new(names: &ProjectNames, value: &ParentLink) -> Self {
        let key = value
            .key
            .as_deref()
            .map(|raw| KeyOutput::from_text(names, value.project.as_deref(), raw));
        Self {
            uid: value.uid.clone(),
            project: value.project.clone(),
            key: key.as_ref().map(|key| key.key.clone()),
            server_key: key.and_then(|key| key.server_key),
            title: value.title.clone(),
            state: value.state.clone(),
            reason: value.reason,
        }
    }
}

#[derive(Serialize)]
pub struct SubTaskCountsOutput {
    done: usize,
    total: usize,
    incomplete: bool,
}

impl From<SubTaskCounts> for SubTaskCountsOutput {
    fn from(value: SubTaskCounts) -> Self {
        Self {
            done: value.done,
            total: value.total,
            incomplete: value.incomplete,
        }
    }
}

#[derive(Serialize)]
struct SubTaskOutput {
    uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(flatten)]
    key: KeyOutput,
    title: String,
    state: String,
    is_terminal: bool,
}

impl SubTaskOutput {
    fn new(names: &ProjectNames, value: &SubTaskItem) -> Self {
        Self {
            uid: value.uid.clone(),
            project: value.project.clone(),
            key: KeyOutput::from_text(names, value.project.as_deref(), &value.key),
            title: value.title.clone(),
            state: value.state.clone(),
            is_terminal: value.is_terminal,
        }
    }
}

#[derive(Serialize)]
struct CompletedParentOutput {
    uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(flatten)]
    key: KeyOutput,
    title: String,
    state: String,
}

impl CompletedParentOutput {
    fn new(names: &ProjectNames, value: &CompletedParent) -> Self {
        Self {
            uid: value.uid.as_str().to_string(),
            project: value.project.clone(),
            key: KeyOutput::in_project(
                names,
                value.project.as_deref().unwrap_or(&names.id),
                &value.key,
            ),
            title: value.title.clone(),
            state: value.state.clone(),
        }
    }
}

#[derive(Serialize)]
struct StateChangeTask {
    uid: String,
    #[serde(flatten)]
    key: KeyOutput,
    title: String,
    state: String,
}

#[derive(Serialize)]
struct DependencyOutput {
    uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_key: Option<String>,
    title: Option<String>,
    state: Option<String>,
    reason: Option<&'static str>,
}

impl DependencyOutput {
    fn new(names: &ProjectNames, value: &Dependency) -> Self {
        let key = names.dependency_key(value);
        Self {
            uid: value.uid.clone(),
            project: value.project.clone(),
            server_key: (key != value.key).then(|| value.key.clone()).flatten(),
            key,
            title: value.title.clone(),
            state: value.state.clone(),
            reason: value.reason,
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum JsonFieldValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    List(Vec<String>),
}

fn fields(values: &BTreeMap<String, FieldValue>) -> BTreeMap<String, JsonFieldValue> {
    values
        .iter()
        .map(|(name, value)| {
            let value = match value {
                FieldValue::Str(value) | FieldValue::Date(value) => {
                    JsonFieldValue::Str(value.clone())
                }
                FieldValue::Int(value) => JsonFieldValue::Int(*value),
                FieldValue::Float(value) => JsonFieldValue::Float(*value),
                FieldValue::Bool(value) => JsonFieldValue::Bool(*value),
                FieldValue::List(value) => JsonFieldValue::List(value.clone()),
            };
            (name.clone(), value)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_list_output_omits_optional_metadata_fields() {
        let json = serde_json::to_string(&ListOutput::new(Vec::new())).unwrap();
        assert_eq!(json, r#"{"schema_version":1,"tasks":[]}"#);
    }

    #[test]
    fn cached_list_output_includes_cached_and_as_of_when_present() {
        let json = serde_json::to_string(&ListOutput::new(Vec::new()).with_meta(
            true,
            Some("2026-12-25T06:52:00Z".into()),
            Vec::new(),
        ))
        .unwrap();
        assert_eq!(
            json,
            r#"{"schema_version":1,"tasks":[],"cached":true,"as_of":"2026-12-25T06:52:00Z"}"#
        );

        let without_as_of =
            serde_json::to_string(&ListOutput::new(Vec::new()).with_meta(true, None, Vec::new()))
                .unwrap();
        assert_eq!(
            without_as_of,
            r#"{"schema_version":1,"tasks":[],"cached":true}"#
        );
    }

    #[test]
    fn partial_list_output_includes_warnings_without_cached() {
        let json = serde_json::to_string(&ListOutput::new(Vec::new()).with_meta(
            false,
            Some("2026-12-25T06:52:00Z".into()),
            vec!["scan incomplete: could not read bad.md".into()],
        ))
        .unwrap();
        assert_eq!(
            json,
            r#"{"schema_version":1,"tasks":[],"warnings":["scan incomplete: could not read bad.md"]}"#
        );
    }
}
