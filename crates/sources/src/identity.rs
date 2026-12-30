use cadet_core::{BackendError, FieldValue, Priority, Task, TaskKey, TaskUid};
use cadet_store_sqlite::SqliteIndex;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProviderTaskId {
    AccountWide(String),
    ProjectScoped { project_id: String, task_id: String },
}

impl ProviderTaskId {
    pub fn account_wide(task_id: impl Into<String>) -> Self {
        Self::AccountWide(task_id.into())
    }

    pub fn project_scoped(project_id: impl Into<String>, task_id: impl Into<String>) -> Self {
        Self::ProjectScoped {
            project_id: project_id.into(),
            task_id: task_id.into(),
        }
    }

    pub fn storage_key(&self) -> String {
        match self {
            Self::AccountWide(id) => format!("v1:account:{}={id}", id.len()),
            Self::ProjectScoped {
                project_id,
                task_id,
            } => format!(
                "v1:project:{}={project_id}:{}={task_id}",
                project_id.len(),
                task_id.len()
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderTaskRecord {
    pub id: ProviderTaskId,
    pub title: String,
    pub state: String,
    pub created: jiff::Timestamp,
    pub updated: jiff::Timestamp,
    pub due: Option<String>,
    pub priority: Priority,
    pub tags: Vec<String>,
    pub parent_id: Option<ProviderTaskId>,
    pub depends_on: Vec<ProviderTaskId>,
    pub fields: BTreeMap<String, FieldValue>,
    pub body: String,
}

pub fn derive_task_uid(binding_key: &str, id: &ProviderTaskId) -> TaskUid {
    match id {
        ProviderTaskId::AccountWide(task_id) => {
            TaskUid::derived(&["account-wide", binding_key, task_id])
        }
        ProviderTaskId::ProjectScoped {
            project_id,
            task_id,
        } => TaskUid::derived(&["project-scoped", binding_key, project_id, task_id]),
    }
}

pub fn map_provider_tasks(
    index_path: Option<&Path>,
    binding_key: &str,
    project_id: &str,
    prefix: &str,
    records: Vec<ProviderTaskRecord>,
) -> Result<Vec<Task>, BackendError> {
    let path = index_path.ok_or_else(|| {
        BackendError::Io(
            "mapping external task display keys requires an index path to keep keys stable".into(),
        )
    })?;
    let pairs: Vec<(String, TaskUid)> = records
        .iter()
        .map(|rec| {
            let uid = derive_task_uid(binding_key, &rec.id);
            (rec.id.storage_key(), uid)
        })
        .collect();

    let index = SqliteIndex::open(path).map_err(|e| BackendError::Io(e.to_string()))?;
    let key_numbers: BTreeMap<String, u32> = index
        .resolve_source_task_keys(binding_key, project_id, &pairs)
        .map_err(|e| BackendError::Io(e.to_string()))?;

    records
        .into_iter()
        .zip(pairs)
        .map(|(rec, (storage_id, uid))| {
            let number = key_numbers.get(&storage_id).copied().ok_or_else(|| {
                BackendError::Io(format!(
                    "missing allocated display key for external task `{storage_id}`"
                ))
            })?;
            let parent = rec
                .parent_id
                .as_ref()
                .map(|parent_id| derive_task_uid(binding_key, parent_id));
            let depends_on = rec
                .depends_on
                .iter()
                .map(|dep_id| derive_task_uid(binding_key, dep_id).as_str().to_string())
                .collect();
            Ok(Task {
                uid,
                key: TaskKey::new(prefix.to_string(), number),
                title: rec.title,
                state: rec.state,
                created: rec.created,
                updated: rec.updated,
                due: rec.due,
                priority: rec.priority,
                tags: rec.tags,
                renumbered_from: None,
                possible_duplicate_of: None,
                depends_on,
                parent,
                fields: rec.fields,
                body: rec.body,
            })
        })
        .collect()
}
