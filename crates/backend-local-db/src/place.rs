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

fn follow(
    opened: &Folder,
    folder: &Path,
    named: &Path,
    resolve: impl Fn(&Path) -> PathBuf,
) -> PathBuf {
    let mut store = named.to_path_buf();
    // As many links in a row as Linux follows.
    for _ in 0..40 {
        let Some(target) = store.file_name().and_then(|name| opened.read_link(name)) else {
            break;
        };
        let target = folder.join(target);
        let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
            return resolve(&target);
        };
        let parent = resolve(parent);
        store = parent.join(name);
        if parent != folder {
            return resolve(&store);
        }
    }
    // The name as the filesystem spells it, which may differ in case.
    let spelled = resolve(&store);
    let same_name = spelled.parent() == store.parent()
        && spelled
            .file_name()
            .zip(store.file_name())
            .is_some_and(|(one, other)| one.eq_ignore_ascii_case(other));
    if same_name { spelled } else { store }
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
        let store = match &opened {
            Some(opened) => follow(opened, folder, &named, resolve),
            None => named.clone(),
        };
        let config_id = opened.as_ref().and_then(Folder::id);
        let store_id = match store.parent() {
            Some(parent) if parent != folder => FolderId::at(parent),
            _ => config_id.clone(),
        };
        Self {
            store,
            config: named.with_extension("toml"),
            folders: Some(Folders {
                store: store_id,
                config: config_id,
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
        folder.write(name, text)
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
        for (name, store) in [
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
}
