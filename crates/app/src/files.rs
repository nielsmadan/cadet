use crate::reconcile::{App, AppError};
use cadet_core::{StoredTask, Task, TaskKey, TaskUid};
use std::collections::BTreeMap;

// Where a file was copied, the one the list shows comes first.
pub(crate) type Stored = BTreeMap<TaskUid, Vec<StoredTask>>;

impl App {
    pub(crate) fn stored(&self, uids: Vec<TaskUid>) -> Result<Stored, AppError> {
        let mut found = Stored::new();
        for stored in self.backend.find_all(uids)? {
            let files = found.entry(stored.task.uid.clone()).or_default();
            files.push(stored);
        }
        if found.values().any(|files| files.len() > 1) {
            let entries = self.index.view(&self.project)?.entries;
            for (uid, files) in &mut found {
                if let Some(listed) = entries.iter().find(|entry| &entry.uid == uid) {
                    files.sort_by_key(|file| file.path != listed.path);
                }
            }
        }
        Ok(found)
    }

    pub(crate) fn unreadable_task_error(
        &self,
        uid: &TaskUid,
    ) -> Result<Option<AppError>, AppError> {
        let (unreadable, unmaterialised) = self
            .last_incomplete_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if unreadable.is_empty() && unmaterialised.is_empty() {
            return Ok(None);
        }
        let view = self.index.view(&self.project)?;
        let Some(entry) = view.entries.iter().find(|e| &e.uid == uid) else {
            return Ok(None);
        };
        let detail = if unreadable.iter().any(|p| p == &entry.path) {
            "could not be read"
        } else if unmaterialised.iter().any(|p| p == &entry.path) {
            "is not downloaded yet"
        } else {
            return Ok(None);
        };
        let key = self.index.get_cached_task(&self.project, uid)?.map_or_else(
            || uid.as_str().to_string(),
            |t| self.display_key(&t.key).to_string(),
        );
        Ok(Some(AppError::Refused(format!(
            "{key}: `{}` {detail}",
            entry.path
        ))))
    }

    pub(crate) fn read_listed(&self, uid: &TaskUid) -> Result<Option<Task>, AppError> {
        if let Some(err) = self.unreadable_task_error(uid)? {
            return Err(err);
        }
        if let Some(path) = self.index.entry_path(&self.project, uid)?
            && let Some(task) = self.backend.get_at(path, uid.clone())?
        {
            return Ok(Some(task));
        }
        let files = self.stored(vec![uid.clone()])?.remove(uid);
        Ok(files.and_then(|files| files.into_iter().next().map(|file| file.task)))
    }

    pub(crate) fn read_to_change(&self, uid: &TaskUid) -> Result<Option<Task>, AppError> {
        self.check_no_open_prefix_migration()?;
        self.check_no_open_transfer(uid)?;
        if let Some(err) = self.unreadable_task_error(uid)? {
            return Err(err);
        }
        let files = self.stored(vec![uid.clone()])?.remove(uid);
        files.map(|files| self.only_file(files)).transpose()
    }

    // A change to one of two files that hold the same task could land in the wrong one.
    pub(crate) fn only_file(&self, mut files: Vec<StoredTask>) -> Result<Task, AppError> {
        let listed = files.remove(0);
        if files.is_empty() {
            return Ok(listed.task);
        }
        let copies: Vec<String> = files.iter().map(|f| format!("`{}`", f.path)).collect();
        Err(AppError::Refused(format!(
            "{} is in more than one file: `{}` and its copy {} — nothing was changed. Try again \
             in about a minute, when Cadet has given the copy a key of its own, or remove one of \
             them",
            self.listed_key(&listed.task)?,
            listed.path,
            copies.join(", "),
        )))
    }

    // The file of a task that is waiting to be renumbered still has the old key.
    pub(crate) fn listed_key(&self, task: &Task) -> Result<TaskKey, AppError> {
        let listed = self.index.get_cached_task(&self.project, &task.uid)?;
        Ok(listed.map_or_else(|| task.key.clone(), |listed| listed.key))
    }

    pub(crate) fn listed_keys(&self, tasks: &[Task]) -> Result<Vec<TaskKey>, AppError> {
        tasks.iter().map(|task| self.listed_key(task)).collect()
    }

    pub(crate) fn waiting_keys(&self) -> Result<BTreeMap<TaskUid, TaskKey>, AppError> {
        let mut keys = BTreeMap::new();
        for uid in self.index.shown_keys(&self.project)?.into_keys() {
            if let Some(listed) = self.index.get_cached_task(&self.project, &uid)? {
                keys.insert(uid, listed.key);
            }
        }
        Ok(keys)
    }
}
