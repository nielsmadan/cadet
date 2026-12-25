#[cfg(not(unix))]
use std::io;

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    File { executable: bool },
    Link,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Content {
    pub kind: Kind,
    pub bytes: Vec<u8>,
}

pub(crate) enum Found {
    Nothing,
    Folder,
    Other,
}

#[cfg(unix)]
pub(crate) use unix::Folder;

#[cfg(unix)]
mod unix {
    use super::{Content, Found, Kind};
    use cadet_core::TaskUid;
    use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags};
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::fs::{File, Metadata};
    use std::io::{self, Read, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    // An open folder. Everything below it is reached from the open handle and never through a
    // link, so it stays the same folder whatever happens to its path.
    pub(crate) struct Folder(File);

    fn open_folder(at: impl std::os::fd::AsFd, name: &Path) -> Result<File, Errno> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        rustix::fs::openat(at, name, flags, Mode::empty()).map(File::from)
    }

    fn name_of(path: &Path) -> io::Result<&OsStr> {
        path.file_name()
            .ok_or_else(|| io::Error::other("not a file name"))
    }

    fn temporary() -> String {
        format!(".cadet-{}.tmp", TaskUid::generate().as_str())
    }

    impl Folder {
        pub fn open(path: &Path) -> io::Result<Self> {
            Ok(Self(open_folder(CWD, path)?))
        }

        pub fn metadata(&self) -> io::Result<Metadata> {
            self.0.metadata()
        }

        // The deepest existing folder on the way to `path`, and what of the way is missing.
        fn descend(&self, path: &Path) -> io::Result<(File, PathBuf)> {
            let mut folder = self.0.try_clone()?;
            let mut way = path.parent().unwrap_or(Path::new("")).components();
            loop {
                let rest = way.as_path().to_path_buf();
                let Some(part) = way.next() else {
                    return Ok((folder, rest));
                };
                let std::path::Component::Normal(part) = part else {
                    return Err(io::Error::other("the path leads out of the folder"));
                };
                match open_folder(&folder, Path::new(part)) {
                    Ok(next) => folder = next,
                    Err(Errno::NOENT) => return Ok((folder, rest)),
                    Err(Errno::NOTDIR | Errno::LOOP) => {
                        let part = part.to_string_lossy();
                        return Err(io::Error::other(format!("`{part}` is not a folder")));
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }

        fn parent_of(&self, path: &Path) -> io::Result<Option<File>> {
            let (folder, missing) = self.descend(path)?;
            Ok(missing.as_os_str().is_empty().then_some(folder))
        }

        pub fn find(&self, path: &Path) -> io::Result<Found> {
            let Some(parent) = self.parent_of(path)? else {
                return Ok(Found::Nothing);
            };
            match rustix::fs::statat(&parent, name_of(path)?, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(about) if FileType::from_raw_mode(about.st_mode) == FileType::Directory => {
                    Ok(Found::Folder)
                }
                Ok(_) => Ok(Found::Other),
                Err(Errno::NOENT) => Ok(Found::Nothing),
                Err(e) => Err(e.into()),
            }
        }

        // `None` if nothing is there.
        pub fn read(&self, path: &Path) -> io::Result<Option<Content>> {
            match self.parent_of(path)? {
                Some(parent) => read_at(&parent, name_of(path)?),
                None => Ok(None),
            }
        }

        // Whether a file can be created where `path` is, or in the nearest folder above it.
        pub fn try_writing(&self, path: &Path) -> io::Result<()> {
            let (folder, _) = self.descend(path)?;
            let probe = temporary();
            create(&folder, &probe, false)?;
            Ok(rustix::fs::unlinkat(&folder, &probe, AtFlags::empty())?)
        }

        pub fn write(&self, path: &Path, content: &Content) -> io::Result<()> {
            let (mut parent, missing) = self.descend(path)?;
            for part in &missing {
                match rustix::fs::mkdirat(&parent, part, Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => return Err(e.into()),
                }
                parent = open_folder(&parent, Path::new(part))?;
            }
            let name = name_of(path)?;
            // A file that already matches is left alone, so its modification time stays as it was.
            if read_at(&parent, name).is_ok_and(|found| found.as_ref() == Some(content)) {
                return Ok(());
            }
            let new = temporary();
            let written = match content.kind {
                Kind::Link => {
                    let target = OsStr::from_bytes(&content.bytes);
                    rustix::fs::symlinkat(target, &parent, &new).map_err(io::Error::from)
                }
                Kind::File { executable } => create(&parent, &new, executable)
                    .and_then(|mut file| file.write_all(&content.bytes)),
            };
            let placed =
                written.and_then(|()| Ok(rustix::fs::renameat(&parent, &new, &parent, name)?));
            if placed.is_err() {
                let _ = rustix::fs::unlinkat(&parent, &new, AtFlags::empty());
            }
            placed
        }

        pub fn remove(&self, path: &Path) -> io::Result<()> {
            let Some(parent) = self.parent_of(path)? else {
                return Ok(());
            };
            match rustix::fs::unlinkat(&parent, name_of(path)?, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => Ok(()),
                Err(e) => Err(e.into()),
            }
        }
    }

    fn create(folder: &File, name: &str, executable: bool) -> io::Result<File> {
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mode = if executable { 0o777 } else { 0o666 };
        Ok(rustix::fs::openat(folder, name, flags, Mode::from_raw_mode(mode))?.into())
    }

    fn read_at(folder: &File, name: &OsStr) -> io::Result<Option<Content>> {
        let about = match rustix::fs::statat(folder, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => return Ok(None),
            about => about?,
        };
        if FileType::from_raw_mode(about.st_mode) == FileType::Symlink {
            let target = rustix::fs::readlinkat(folder, name, Vec::new())?;
            return Ok(Some(Content {
                kind: Kind::Link,
                bytes: target.into_bytes(),
            }));
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mut file = File::from(rustix::fs::openat(folder, name, flags, Mode::empty())?);
        let about = file.metadata()?;
        if !about.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        let executable = std::os::unix::fs::MetadataExt::mode(&about) & 0o100 != 0;
        let mut bytes = vec![];
        file.read_to_end(&mut bytes)?;
        Ok(Some(Content {
            kind: Kind::File { executable },
            bytes,
        }))
    }
}

// Without folder handles nothing can be restored safely, so undo is refused at the first step.
#[cfg(not(unix))]
pub(crate) enum Folder {}

#[cfg(not(unix))]
impl Folder {
    pub fn open(_: &std::path::Path) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "undo is not supported on this system",
        ))
    }

    pub fn metadata(&self) -> io::Result<std::fs::Metadata> {
        match *self {}
    }

    pub fn find(&self, _: &std::path::Path) -> io::Result<Found> {
        match *self {}
    }

    pub fn read(&self, _: &std::path::Path) -> io::Result<Option<Content>> {
        match *self {}
    }

    pub fn try_writing(&self, _: &std::path::Path) -> io::Result<()> {
        match *self {}
    }

    pub fn write(&self, _: &std::path::Path, _: &Content) -> io::Result<()> {
        match *self {}
    }

    pub fn remove(&self, _: &std::path::Path) -> io::Result<()> {
        match *self {}
    }
}
