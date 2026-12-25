use crate::reconcile::{App, AppError};
use cadet_core::{StoredTask, Task, TaskUid};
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

    pub(crate) fn read_listed(&self, uid: &TaskUid) -> Result<Option<Task>, AppError> {
        let files = self.stored(vec![uid.clone()])?.remove(uid);
        Ok(files.and_then(|files| files.into_iter().next().map(|file| file.task)))
    }

    pub(crate) fn read_to_change(&self, uid: &TaskUid) -> Result<Option<Task>, AppError> {
        let files = self.stored(vec![uid.clone()])?.remove(uid);
        files.map(only_file).transpose()
    }
}

// A change to one of two files that hold the same task could land in the wrong one.
pub(crate) fn only_file(mut files: Vec<StoredTask>) -> Result<Task, AppError> {
    let listed = files.remove(0);
    if files.is_empty() {
        return Ok(listed.task);
    }
    let copies: Vec<String> = files.iter().map(|f| format!("`{}`", f.path)).collect();
    Err(AppError::Refused(format!(
        "{} is in more than one file: `{}` and its copy {} — nothing was changed. Try again in \
         about a minute, when Cadet has given the copy a key of its own, or remove one of them",
        listed.task.key,
        listed.path,
        copies.join(", "),
    )))
}
