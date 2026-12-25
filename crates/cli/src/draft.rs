use cadet_core::{TaskText, TaskUid};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const ORIGINAL: &str = ".original";
const KEEP_UNCHANGED: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub(crate) struct Draft {
    dir: PathBuf,
    file: PathBuf,
}

impl Draft {
    pub(crate) fn create(home: &Path, original: &TaskText) -> std::io::Result<Self> {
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

    pub(crate) fn path(&self) -> &Path {
        &self.file
    }

    pub(crate) fn read(&self) -> std::io::Result<String> {
        std::fs::read_to_string(&self.file)
    }

    pub(crate) fn others(home: &Path, uid: &TaskUid) -> Vec<PathBuf> {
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

    // An editor may have returned while its window is still open, so an unchanged draft stays a while.
    pub(crate) fn sweep(home: &Path, now: SystemTime) {
        for dir in entries(&home.join("edits")) {
            let mut files = entries(&dir)
                .filter(|file| !file.ends_with(ORIGINAL))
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

    pub(crate) fn discard(&self) {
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
