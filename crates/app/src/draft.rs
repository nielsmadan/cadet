use cadet_core::{TaskText, TaskUid};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const ORIGINAL: &str = ".original";
const ORIGINAL_TMP: &str = ".original.tmp";
const KEEP_UNCHANGED: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Clone)]
pub struct Draft {
    dir: PathBuf,
    file: PathBuf,
}

impl Draft {
    pub fn create(home: &Path, original: &TaskText) -> std::io::Result<Self> {
        let edit = TaskUid::generate();
        let dir = home
            .join("edits")
            .join(format!("{}-{}", original.uid.as_str(), edit.as_str()));
        let name = Path::new(&original.path)
            .file_name()
            .unwrap_or("task.md".as_ref());
        let draft = Self {
            file: dir.join(name),
            dir,
        };
        create_private_dir(&draft.dir)?;
        let written = [&draft.dir.join(ORIGINAL), &draft.file]
            .into_iter()
            .try_for_each(|path| private_file(path)?.write_all(original.text.as_bytes()));
        if written.is_err() {
            draft.discard();
        }
        written.map(|()| draft)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    pub fn read(&self) -> std::io::Result<String> {
        std::fs::read_to_string(&self.file)
    }

    pub fn read_original(&self) -> std::io::Result<String> {
        std::fs::read_to_string(self.dir.join(ORIGINAL))
    }

    pub fn update_original(&self, text: &str) -> std::io::Result<()> {
        let tmp = self.dir.join(ORIGINAL_TMP);
        let _ = std::fs::remove_file(&tmp);
        let mut file = private_file(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, self.dir.join(ORIGINAL))
    }

    pub fn others(home: &Path, uid: &TaskUid) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = entries(&home.join("edits"))
            .filter(|dir| {
                let name = dir.file_name().unwrap_or_default().to_string_lossy();
                name.starts_with(uid.as_str())
            })
            .flat_map(|dir| entries(&dir))
            .filter(|file| file.extension().is_some_and(|e| e == "md") && !unchanged(file))
            .collect();
        files.sort();
        files
    }

    pub fn pending_edits(home: &Path) -> Vec<(TaskUid, PathBuf)> {
        let mut found: Vec<(TaskUid, PathBuf)> = entries(&home.join("edits"))
            .filter_map(|dir| {
                let name = dir.file_name()?.to_string_lossy().into_owned();
                let (uid_part, _) = name.split_once('-')?;
                let uid = TaskUid::parse(uid_part)?;
                Some((uid, dir))
            })
            .flat_map(|(uid, dir)| {
                entries(&dir)
                    .filter(|file| file.extension().is_some_and(|e| e == "md") && !unchanged(file))
                    .map(move |file| (uid.clone(), file))
            })
            .collect();
        found.sort_by(|a, b| a.1.cmp(&b.1));
        found
    }

    // An editor may have returned while its window is still open, so an unchanged draft stays a while.
    pub fn sweep(home: &Path, now: SystemTime) {
        Self::sweep_excluding(home, now, &[]);
    }

    pub fn sweep_excluding(home: &Path, now: SystemTime, keep_dirs: &[PathBuf]) {
        for dir in entries(&home.join("edits")) {
            if keep_dirs.iter().any(|k| k == &dir) {
                continue;
            }
            let mut files = entries(&dir)
                .filter(|file| {
                    file.file_name()
                        .is_none_or(|n| n != ORIGINAL && n != ORIGINAL_TMP)
                })
                .peekable();
            let stale = files.peek().is_some()
                && files.all(|file| {
                    let modified = file.metadata().and_then(|meta| meta.modified());
                    let age = modified.ok().and_then(|at| now.duration_since(at).ok());
                    age.is_some_and(|age| age > KEEP_UNCHANGED) && unchanged(&file)
                });
            if stale {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    pub fn discard(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn unchanged(draft: &Path) -> bool {
    match (
        std::fs::read(draft),
        std::fs::read(draft.with_file_name(ORIGINAL)),
    ) {
        (Ok(text), Ok(original)) => text == original,
        _ => false,
    }
}

fn entries(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|entry| entry.path())
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_text(uid: &TaskUid) -> TaskText {
        TaskText {
            uid: uid.clone(),
            path: "/tmp/proj/T-1.md".to_string(),
            text: "---\nstate: todo\n---\n\nhello\n".to_string(),
        }
    }

    #[test]
    fn update_original_clears_others_and_pending_edits() {
        let dir = tempfile::tempdir().unwrap();
        let uid = TaskUid::generate();
        let original = sample_text(&uid);
        let draft = Draft::create(dir.path(), &original).unwrap();
        assert!(Draft::others(dir.path(), &uid).is_empty());
        assert!(Draft::pending_edits(dir.path()).is_empty());

        let edited = "---\nstate: todo\n---\n\nhello world\n";
        std::fs::write(draft.path(), edited).unwrap();
        assert_eq!(
            Draft::others(dir.path(), &uid),
            vec![draft.path().to_path_buf()]
        );
        assert_eq!(
            Draft::pending_edits(dir.path()),
            vec![(uid.clone(), draft.path().to_path_buf())]
        );

        draft.update_original(edited).unwrap();
        assert_eq!(draft.read_original().unwrap(), edited);
        assert!(Draft::others(dir.path(), &uid).is_empty());
        assert!(Draft::pending_edits(dir.path()).is_empty());
    }

    #[test]
    fn sweep_cleans_unchanged_draft_even_with_leftover_tmp_and_keeps_changed() {
        let dir = tempfile::tempdir().unwrap();
        let uid1 = TaskUid::generate();
        let uid2 = TaskUid::generate();
        let d1 = Draft::create(dir.path(), &sample_text(&uid1)).unwrap();
        let d2 = Draft::create(dir.path(), &sample_text(&uid2)).unwrap();

        std::fs::write(d1.dir().join(ORIGINAL_TMP), b"stale temp").unwrap();
        std::fs::write(d2.path(), "changed\n").unwrap();

        let future = SystemTime::now() + KEEP_UNCHANGED + Duration::from_secs(60);
        Draft::sweep(dir.path(), future);

        assert!(!d1.dir().exists());
        assert!(d2.path().exists());
    }
}
