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

impl Place {
    pub fn new(store: PathBuf, config: PathBuf) -> Self {
        Self {
            store,
            config,
            folders: None,
        }
    }

    // Also remembers which folders these are, so that others taking their paths are noticed.
    pub fn bound(store: PathBuf, config: PathBuf) -> Self {
        let id = |path: &Path| path.parent().and_then(FolderId::at);
        let folders = Some(Folders {
            store: id(&store),
            config: id(&config),
        });
        Self {
            store,
            config,
            folders,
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
