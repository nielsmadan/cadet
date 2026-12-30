use crate::folder::{Folder, FolderId};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

// A project's store and its config, chosen together so that one never belongs to another place.
#[derive(Debug, Clone)]
pub struct Place {
    pub store: PathBuf,
    pub config: PathBuf,
    folders: Option<Folders>,
}

// The folders of the two files when the place was chosen; `None` is one that did not exist.
#[derive(Debug, Clone)]
struct Folders {
    store: Option<FolderId>,
    config: Option<FolderId>,
}

pub(crate) struct OpenPlace {
    store: Folder,
    config: Folder,
    config_name: PathBuf,
}

fn split(path: &Path) -> io::Result<(&Path, &OsStr)> {
    path.parent()
        .zip(path.file_name())
        .ok_or_else(|| io::Error::other(format!("{} does not name a file", path.display())))
}

fn may_match(one: &Option<FolderId>, other: &Option<FolderId>) -> bool {
    one.is_none() || other.is_none() || one == other
}

// Replaces a file in one step, through a link if it is one. Its mode stays, except that a secret
// file is never readable to others, not even while it is written.
pub fn replace_file(path: &Path, text: &str, secret: bool) -> io::Result<()> {
    let (folder, name) = split(path)?;
    Folder::open(folder, None)
        .and_then(|folder| folder.write(name, text, secret))
        .map_err(|e| io::Error::new(e.kind(), format!("could not write {}: {e}", path.display())))
}

impl Place {
    pub fn new(store: PathBuf, config: PathBuf) -> Self {
        Self {
            store,
            config,
            folders: None,
        }
    }

    // The database `name` in `folder` and the config next to that name. The folder is opened
    // first and links in it are read through it, so both files are chosen from one folder even
    // if another takes its path meanwhile. The folders are remembered for later checks.
    pub fn select(folder: &Path, name: &OsStr, resolve: impl Fn(&Path) -> PathBuf) -> Self {
        let named = folder.join(name);
        let opened = Folder::open(folder, None).ok();
        // A link that cannot be followed stays in the path, and is refused when it is opened.
        let (store, store_id) = opened
            .as_ref()
            .and_then(|opened| opened.find(name, resolve).ok())
            .unwrap_or_else(|| (named.clone(), None));
        Self {
            store,
            config: named.with_extension("toml"),
            folders: Some(Folders {
                store: store_id,
                config: opened.as_ref().and_then(Folder::id),
            }),
        }
    }

    pub fn is_same(&self, other: &Self) -> bool {
        let same_folders = match (&self.folders, &other.folders) {
            (Some(one), Some(other)) => {
                may_match(&one.store, &other.store) && may_match(&one.config, &other.config)
            }
            _ => true,
        };
        self.store == other.store && self.config == other.config && same_folders
    }

    fn config_folder(&self) -> io::Result<(Folder, &OsStr)> {
        let (folder, name) = split(&self.config)?;
        let expected = self.folders.as_ref().and_then(|f| f.config.as_ref());
        Ok((Folder::open(folder, expected)?, name))
    }

    pub fn read_config(&self) -> io::Result<String> {
        let (folder, name) = self.config_folder()?;
        folder.read(name)
    }

    pub fn write_config(&self, text: &str) -> io::Result<()> {
        let (folder, name) = self.config_folder()?;
        folder.check_writable(name)?;
        folder.write(name, text, false)
    }

    pub fn check_config_writable(&self) -> io::Result<()> {
        let (folder, name) = self.config_folder()?;
        folder.check_writable(name)?;
        let target = std::fs::canonicalize(&self.config).unwrap_or_else(|_| self.config.clone());
        let dir = split(&target)?.0;
        let probe = dir.join(format!(
            ".cadet-prefix-probe-{}-{}.tmp",
            std::process::id(),
            cadet_core::TaskUid::generate().as_str()
        ));
        let mut open = std::fs::OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        open.open(&probe)?;
        let _ = std::fs::remove_file(&probe);
        Ok(())
    }

    pub(crate) fn open(&self) -> io::Result<OpenPlace> {
        let (config, config_name) = self.config_folder()?;
        let expected = self.folders.as_ref().and_then(|f| f.store.as_ref());
        Ok(OpenPlace {
            store: Folder::open(split(&self.store)?.0, expected)?,
            config,
            config_name: config_name.into(),
        })
    }
}

impl OpenPlace {
    pub fn check(&self) -> io::Result<()> {
        self.store.check().and_then(|()| self.config.check())
    }

    pub fn read_config(&self) -> io::Result<String> {
        self.config.read(self.config_name.as_os_str())
    }

    pub fn create_store(&self, path: &Path) -> io::Result<()> {
        self.store.create_if_missing(split(path)?.1)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn resolve(path: &Path) -> PathBuf {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    }

    #[test]
    fn links_lead_to_the_database_and_the_config_keeps_the_configured_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let [home, data] = ["home", "data"].map(|name| root.join(name));
        for folder in [&home, &data] {
            std::fs::create_dir(folder).unwrap();
        }
        symlink("beside.db", home.join("chain.db")).unwrap();
        symlink("../home/chain.db", home.join("back.db")).unwrap();
        symlink("../data/work.db", home.join("relative.db")).unwrap();
        symlink(data.join("work.db"), home.join("absolute.db")).unwrap();
        std::fs::create_dir(home.join("inner")).unwrap();
        symlink("inner/deep.db", home.join("inner.db")).unwrap();
        symlink("../data", home.join("sub")).unwrap();
        symlink("sub/work.db", home.join("sub.db")).unwrap();
        symlink("./sub/../data/new/work.db", home.join("new.db")).unwrap();
        for (name, store) in [
            ("inner.db", home.join("inner/deep.db")),
            ("sub.db", data.join("work.db")),
            ("new.db", data.join("new/work.db")),
            ("plain.db", home.join("plain.db")),
            ("chain.db", home.join("beside.db")),
            ("back.db", home.join("beside.db")),
            ("relative.db", data.join("work.db")),
            ("absolute.db", data.join("work.db")),
        ] {
            let place = Place::select(&home, name.as_ref(), resolve);
            assert_eq!(place.store, store, "{name}");
            assert_eq!(place.config, home.join(name).with_extension("toml"));
        }
    }

    #[test]
    fn links_are_followed_from_the_opened_folder_after_another_takes_its_path() {
        for target in [
            "../ONE/tasks.db",
            "sub/tasks.db",
            "chain.db",
            "inner/tasks.db",
            "../home/sub/tasks.db",
            "ABSOLUTE/home/sub/tasks.db",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            for (folder, data) in [("home", "ONE"), ("other", "TWO")] {
                let target = target.replace("ABSOLUTE", root.to_str().unwrap());
                let folder = root.join(folder);
                std::fs::create_dir(root.join(data)).unwrap();
                std::fs::create_dir_all(folder.join("inner")).unwrap();
                symlink(format!("../{data}"), folder.join("sub")).unwrap();
                symlink("sub/tasks.db", folder.join("chain.db")).unwrap();
                symlink(
                    root.join(data).join("tasks.db"),
                    folder.join("inner/tasks.db"),
                )
                .unwrap();
                symlink(target.replace("ONE", data), folder.join("work.db")).unwrap();
            }
            let home = root.join("home");
            let opened = Folder::open(&home, None).unwrap();
            std::fs::rename(&home, root.join("aside")).unwrap();
            std::fs::rename(root.join("other"), &home).unwrap();
            let (store, id) = opened.find("work.db".as_ref(), resolve).unwrap();
            assert_eq!(store, root.join("ONE/tasks.db"), "{target}");
            assert_eq!(id, FolderId::at(&root.join("ONE")), "{target}");
        }
    }

    #[test]
    fn only_another_spelling_of_the_same_file_is_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let select = |name: &str, found: &str| {
            let place = Place::select(&home, name.as_ref(), |_| home.join(found));
            assert_eq!(place.config, home.join(name).with_extension("toml"));
            place.store
        };
        std::fs::write(home.join("work.db"), "").unwrap();
        let ignores_case = home.join("WORK.db").exists();
        if ignores_case {
            assert_eq!(select("WORK.db", "work.db"), home.join("work.db"));
            assert_eq!(
                Place::select(&home, "WORK.db".as_ref(), resolve).store,
                home.join("work.db")
            );
        } else {
            assert_eq!(select("WORK.db", "work.db"), home.join("WORK.db"));
            std::fs::write(home.join("WORK.db"), "").unwrap();
            assert_eq!(select("WORK.db", "work.db"), home.join("WORK.db"));
            std::fs::hard_link(home.join("work.db"), home.join("Work.db")).unwrap();
            assert_eq!(select("Work.db", "work.db"), home.join("Work.db"));
            symlink("Linked.db", home.join("linked.db")).unwrap();
            std::fs::write(home.join("Linked.db"), "").unwrap();
            assert_eq!(select("Linked.db", "linked.db"), home.join("Linked.db"));
        }
        std::fs::write(home.join("other.db"), "").unwrap();
        assert_eq!(select("other.db", "work.db"), home.join("other.db"));
    }

    #[test]
    fn a_folder_that_does_not_exist_yet_can_be_selected_and_used_once_made() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap().join("home");
        let place = Place::select(&home, "work.db".as_ref(), resolve);
        assert_eq!(place.store, home.join("work.db"));
        std::fs::create_dir(&home).unwrap();
        place.write_config("made").unwrap();
        assert_eq!(place.read_config().unwrap(), "made");
        assert!(place.is_same(&Place::select(&home, "work.db".as_ref(), resolve)));
    }

    #[test]
    fn writing_the_config_keeps_its_mode_and_a_link_to_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let [notes, shared] = ["notes", "shared"].map(|name| root.join(name));
        for folder in [&notes, &shared] {
            std::fs::create_dir(folder).unwrap();
        }
        let target = shared.join("work.toml");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        symlink("../shared/work.toml", notes.join("project.toml")).unwrap();
        let place = Place::new(notes.clone(), notes.join("project.toml"));

        place.write_config("new").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        let mode = target.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert!(notes.join("project.toml").is_symlink());
        for folder in [&notes, &shared] {
            assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_config_write_that_fails_leaves_the_old_text() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("project.toml");
        let place = Place::new(dir.path().into(), config.clone());
        place.write_config("old").unwrap();
        let blocked = format!(".project.toml.tmp.{}", std::process::id());
        std::fs::create_dir(dir.path().join(blocked)).unwrap();
        place.write_config("new").unwrap_err();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "old");
    }
}
