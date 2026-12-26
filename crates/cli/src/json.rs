use cadet_app::{CompletedParent, TaskHierarchy};
use cadet_core::{Dependency, FieldValue, ParentLink, SubTaskCounts, SubTaskItem, Task};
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
pub struct MovedFromOutput {
    pub project: String,
    pub key: String,
}

#[derive(Serialize)]
pub struct ShowOutput {
    schema_version: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    moved_from: Option<MovedFromOutput>,
    task: TaskOutput,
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
            cached: None,
            as_of: None,
            warnings: Vec::new(),
        }
    }

    pub fn with_moved_from(mut self, project: String, key: String) -> Self {
        self.moved_from = Some(MovedFromOutput { project, key });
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
    uid: String,
    key: String,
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
        project: &str,
        task: &TaskSummary,
        dependencies: &[Dependency],
        counts: Option<SubTaskCounts>,
    ) -> Self {
        Self {
            project: project.to_string(),
            uid: task.uid.clone(),
            key: task.key.to_string(),
            title: task.title.clone(),
            state: task.state.clone(),
            updated: task.updated.clone(),
            priority: task.priority.as_str().to_string(),
            due: task.due.clone(),
            tags: task.tags.clone(),
            fields: fields(&task.fields),
            depends_on: dependencies.iter().map(DependencyOutput::from).collect(),
            waits: dependencies
                .iter()
                .filter(|d| d.reason.is_some())
                .map(DependencyOutput::from)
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
    uid: String,
    key: String,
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
    possible_duplicate_of: Option<String>,
    body: String,
}

impl TaskOutput {
    pub fn from_task(
        project: &str,
        task: &Task,
        dependencies: &[Dependency],
        hierarchy: Option<&TaskHierarchy>,
    ) -> Self {
        Self {
            project: project.to_string(),
            uid: task.uid.as_str().to_string(),
            key: task.key.to_string(),
            title: task.title.clone(),
            state: task.state.clone(),
            priority: task.priority.as_str().to_string(),
            due: task.due.clone(),
            tags: task.tags.clone(),
            fields: fields(&task.fields),
            depends_on: dependencies.iter().map(DependencyOutput::from).collect(),
            waits: dependencies
                .iter()
                .filter(|d| d.reason.is_some())
                .map(DependencyOutput::from)
                .collect(),
            parent: hierarchy
                .and_then(|h| h.parent.as_ref())
                .map(ParentOutput::from),
            sub_tasks: hierarchy
                .and_then(|h| h.counts)
                .filter(|c| c.total > 0)
                .map(SubTaskCountsOutput::from),
            children: hierarchy
                .map(|h| h.sub_tasks.iter().map(SubTaskOutput::from).collect())
                .unwrap_or_default(),
            created: task.created.to_string(),
            updated: task.updated.to_string(),
            renumbered_from: task.renumbered_from.as_ref().map(ToString::to_string),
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
    pub fn new(report: &cadet_app::StateChangeReport) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            tasks: report.tasks.iter().map(StateChangeTask::from).collect(),
            unblocked: report
                .unblocked
                .as_ref()
                .map(|tasks| tasks.iter().map(StateChangeTask::from).collect()),
            parents_completed: report
                .completed_parents
                .iter()
                .map(CompletedParentOutput::from)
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
    title: Option<String>,
    state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

impl From<&ParentLink> for ParentOutput {
    fn from(value: &ParentLink) -> Self {
        Self {
            uid: value.uid.clone(),
            project: value.project.clone(),
            key: value.key.clone(),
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
    key: String,
    title: String,
    state: String,
    is_terminal: bool,
}

impl From<&SubTaskItem> for SubTaskOutput {
    fn from(value: &SubTaskItem) -> Self {
        Self {
            uid: value.uid.clone(),
            project: value.project.clone(),
            key: value.key.clone(),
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
    key: String,
    title: String,
    state: String,
}

impl From<&CompletedParent> for CompletedParentOutput {
    fn from(value: &CompletedParent) -> Self {
        Self {
            uid: value.uid.as_str().to_string(),
            project: value.project.clone(),
            key: value.key.to_string(),
            title: value.title.clone(),
            state: value.state.clone(),
        }
    }
}

#[derive(Serialize)]
struct StateChangeTask {
    uid: String,
    key: String,
    title: String,
    state: String,
}

impl From<&Task> for StateChangeTask {
    fn from(task: &Task) -> Self {
        Self {
            uid: task.uid.as_str().to_string(),
            key: task.key.to_string(),
            title: task.title.clone(),
            state: task.state.clone(),
        }
    }
}

#[derive(Serialize)]
struct DependencyOutput {
    uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    key: Option<String>,
    title: Option<String>,
    state: Option<String>,
    reason: Option<&'static str>,
}

impl From<&Dependency> for DependencyOutput {
    fn from(value: &Dependency) -> Self {
        Self {
            uid: value.uid.clone(),
            project: value.project.clone(),
            key: value.key.clone(),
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
