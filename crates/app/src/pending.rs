use cadet_core::TaskUid;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

// A change to task files, written down before the first of them changes. It outlives a command
// that is killed, so the next one can tell that a change may be missing from the history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mark {
    pub id: String,
    pub at: i64,
    pub what: String,
    // The commit the history ended with, unless there was none or Git could not say.
    pub head: Option<String>,
    files: BTreeMap<String, String>,
    // The files alone cannot show whether the change happened: it makes a new one, or the paths
    // are unknown.
    pub open_ended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pending {
    pub writing: Option<Mark>,
    pub unrecorded: Vec<Mark>,
}

impl Pending {
    pub fn add_unrecorded(&mut self, mark: Mark) {
        self.unrecorded.retain(|older| {
            !(older.head == mark.head && older.actor == mark.actor && older.command == mark.command)
        });
        self.unrecorded.push(mark);
    }

    // Every write asks for the head, so nothing was recorded since the marks that lack one.
    pub fn place(&mut self, head: &str) {
        let marks = std::mem::take(&mut self.unrecorded);
        for mut mark in marks {
            mark.head.get_or_insert_with(|| head.to_owned());
            self.add_unrecorded(mark);
        }
    }
}

// Read through links, because Markdown writes follow them.
fn fingerprint(path: &str) -> String {
    match std::fs::read(path) {
        Ok(bytes) => blake3::hash(&bytes).to_hex().to_string(),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound) => "absent".into(),
        Err(_) => "unreadable".into(),
    }
}

impl Mark {
    #[cfg(test)]
    pub fn new(what: &str, head: Option<String>, paths: &[String], open_ended: bool) -> Self {
        Self::new_attributed(what, head, paths, open_ended, None, None)
    }

    pub fn new_attributed(
        what: &str,
        head: Option<String>,
        paths: &[String],
        open_ended: bool,
        actor: Option<String>,
        command: Option<String>,
    ) -> Self {
        Self {
            id: TaskUid::generate().as_str().to_owned(),
            at: jiff::Timestamp::now().as_second(),
            what: what.to_owned(),
            head,
            files: paths
                .iter()
                .map(|path| (path.clone(), fingerprint(path)))
                .collect(),
            open_ended,
            actor,
            command,
        }
    }

    fn unknown(at: i64) -> Self {
        Self {
            id: String::new(),
            at,
            what: "a change that was cut off".into(),
            head: None,
            files: BTreeMap::new(),
            open_ended: true,
            actor: None,
            command: None,
        }
    }

    pub fn files_changed(&self) -> bool {
        self.files
            .iter()
            .any(|(path, before)| fingerprint(path) != *before)
    }

    pub fn covers(&self, path: &str) -> bool {
        self.open_ended || self.files.contains_key(path)
    }

    pub fn may_have_happened(&self) -> bool {
        self.open_ended || self.files_changed()
    }
}

// Only the holder of the project lock reads or writes it, so whatever it finds was left behind.
pub(crate) struct PendingFile {
    primary: PathBuf,
    // For a repository that cannot be written to, which is when a mark matters most.
    fallback: PathBuf,
}

fn load(path: &Path) -> Option<Pending> {
    let read = match std::fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        read => read,
    };
    let parsed = read
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok());
    let changed = || {
        let changed = path.metadata().and_then(|about| about.modified()).ok()?;
        Some(jiff::Timestamp::try_from(changed).ok()?.as_second())
    };
    Some(parsed.unwrap_or_else(|| Pending {
        writing: None,
        unrecorded: vec![Mark::unknown(changed().unwrap_or_default())],
    }))
}

fn store(path: &Path, text: &[u8]) -> io::Result<()> {
    let new = path.with_extension("tmp");
    std::fs::write(&new, text)
        .and_then(|()| std::fs::rename(&new, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&new);
        })
}

impl PendingFile {
    pub fn new(primary: PathBuf, fallback: PathBuf) -> Self {
        Self { primary, fallback }
    }

    pub fn has_repository(&self) -> bool {
        self.primary.parent().is_some_and(Path::exists)
    }

    pub fn load(&self) -> Pending {
        load(&self.fallback)
            .or_else(|| load(&self.primary))
            .unwrap_or_default()
    }

    pub fn save(&self, pending: &Pending) -> io::Result<()> {
        if *pending == Pending::default() {
            return self.clear();
        }
        let text = serde_json::to_vec(pending)?;
        match store(&self.primary, &text) {
            Ok(()) => remove(&self.fallback),
            Err(_) => {
                if let Some(folder) = self.fallback.parent() {
                    std::fs::create_dir_all(folder)?;
                }
                store(&self.fallback, &text)
            }
        }
    }

    pub fn clear(&self) -> io::Result<()> {
        remove(&self.primary).and(remove(&self.fallback))
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> (tempfile::TempDir, PendingFile) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("repo")).unwrap();
        let pending = PendingFile::new(
            dir.path().join("repo/cadet-pending"),
            dir.path().join("unrecorded/repo"),
        );
        (dir, pending)
    }

    fn writing(what: &str) -> Pending {
        Pending {
            writing: Some(Mark::new(what, None, &[], false)),
            unrecorded: vec![],
        }
    }

    #[test]
    fn a_mark_is_kept_elsewhere_while_the_repository_cannot_hold_it() {
        let (dir, file) = files();
        let repo = dir.path().join("repo");
        std::fs::remove_dir(&repo).unwrap();
        std::fs::write(&repo, "not a folder").unwrap();
        let first = writing("first");
        file.save(&first).unwrap();
        assert_eq!(file.load(), first);

        std::fs::remove_file(&repo).unwrap();
        std::fs::create_dir(&repo).unwrap();
        assert_eq!(file.load(), first);
        let second = writing("second");
        file.save(&second).unwrap();
        assert_eq!(file.load(), second);
        file.clear().unwrap();
        assert_eq!(file.load(), Pending::default());
    }

    #[test]
    fn a_mark_that_cannot_be_read_counts_as_an_unrecorded_change() {
        let (dir, file) = files();
        std::fs::write(dir.path().join("repo/cadet-pending"), "{\"writ").unwrap();
        let unrecorded = file.load().unrecorded;
        assert_eq!(unrecorded.len(), 1);
        assert!(unrecorded[0].at > 0);
    }

    #[test]
    fn a_change_shows_in_the_files_it_named() {
        let dir = tempfile::tempdir().unwrap();
        let [kept, gone, new] = ["kept.md", "gone.md", "new.md"].map(|n| dir.path().join(n));
        std::fs::write(&kept, "a").unwrap();
        std::fs::write(&gone, "a").unwrap();
        let mark = |path: &Path| Mark::new("change", None, &[path.display().to_string()], false);
        let marks = [&kept, &gone, &new].map(|path| mark(path));
        assert_eq!(marks.each_ref().map(Mark::files_changed), [false; 3]);
        std::fs::remove_file(&gone).unwrap();
        std::fs::write(&new, "a").unwrap();
        assert_eq!(
            marks.each_ref().map(Mark::files_changed),
            [false, true, true]
        );
    }

    #[test]
    fn pending_preserves_distinct_actor_and_command_marks_at_same_head() {
        let mut pending = Pending::default();
        pending.add_unrecorded(Mark::new_attributed(
            "alice cmd1 first",
            Some("h1".into()),
            &[],
            true,
            Some("alice".into()),
            Some("cmd1".into()),
        ));
        pending.add_unrecorded(Mark::new_attributed(
            "bob cmd2",
            Some("h1".into()),
            &[],
            true,
            Some("bob".into()),
            Some("cmd2".into()),
        ));
        pending.add_unrecorded(Mark::new_attributed(
            "alice cmd1 newer",
            Some("h1".into()),
            &[],
            true,
            Some("alice".into()),
            Some("cmd1".into()),
        ));
        pending.add_unrecorded(Mark::new("local", Some("h1".into()), &[], true));
        assert_eq!(pending.unrecorded.len(), 3);
        assert!(
            pending
                .unrecorded
                .iter()
                .any(|m| m.actor.as_deref() == Some("alice") && m.what == "alice cmd1 newer")
        );
        assert!(
            pending
                .unrecorded
                .iter()
                .any(|m| m.actor.as_deref() == Some("bob") && m.command.as_deref() == Some("cmd2"))
        );
        assert!(
            pending
                .unrecorded
                .iter()
                .any(|m| m.actor.is_none() && m.command.is_none())
        );

        let legacy_json = r#"{"writing":null,"unrecorded":[{"id":"u1","at":10,"what":"old","head":"h1","files":{},"open_ended":true}]}"#;
        let parsed: Pending = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.unrecorded.len(), 1);
        assert_eq!(parsed.unrecorded[0].actor, None);
        assert_eq!(parsed.unrecorded[0].command, None);
    }
}
