use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub(crate) use unix::{Folder, FolderId};

#[cfg(unix)]
mod unix {
    use super::{Path, PathBuf, io, lost};
    use rustix::fs::{AtFlags, Mode, OFlags};
    use rustix::io::Errno;
    use std::ffi::{OsStr, OsString};
    use std::fs::{File, Metadata};
    use std::io::{Read, Write};
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::MetadataExt;
    use std::time::SystemTime;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct FolderId {
        device: u64,
        number: u64,
        created: Option<SystemTime>,
    }

    impl FolderId {
        fn of(about: &Metadata) -> Self {
            Self {
                device: about.dev(),
                number: about.ino(),
                created: about.created().ok(),
            }
        }

        pub fn at(path: &Path) -> Option<Self> {
            path.metadata().ok().map(|about| Self::of(&about))
        }
    }

    // An open folder: its files stay reachable even if another folder takes its path.
    pub(crate) struct Folder {
        path: PathBuf,
        handle: File,
        id: FolderId,
    }

    impl Folder {
        pub fn open(path: &Path, expected: Option<&FolderId>) -> io::Result<Self> {
            let handle = File::open(path)?;
            let id = FolderId::of(&handle.metadata()?);
            if expected.is_some_and(|expected| *expected != id) {
                return Err(lost(path));
            }
            let path = path.to_path_buf();
            Ok(Self { path, handle, id })
        }

        pub fn id(&self) -> Option<FolderId> {
            Some(self.id.clone())
        }

        pub fn read_link(&self, name: &OsStr) -> Option<PathBuf> {
            let target = rustix::fs::readlinkat(&self.handle, name, Vec::new()).ok()?;
            Some(OsString::from_vec(target.into_bytes()).into())
        }

        pub fn check(&self) -> io::Result<()> {
            match FolderId::at(&self.path) {
                Some(id) if id == self.id => Ok(()),
                _ => Err(lost(&self.path)),
            }
        }

        pub fn read(&self, name: &OsStr) -> io::Result<String> {
            let flags = OFlags::RDONLY | OFlags::CLOEXEC;
            let file = rustix::fs::openat(&self.handle, name, flags, Mode::empty())?;
            let mut text = String::new();
            File::from(file).read_to_string(&mut text)?;
            Ok(text)
        }

        pub fn write(&self, name: &OsStr, text: &str) -> io::Result<()> {
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::CLOEXEC;
            let mode = Mode::from_raw_mode(0o666);
            let file = rustix::fs::openat(&self.handle, name, flags, mode)?;
            File::from(file).write_all(text.as_bytes())
        }

        // Never opens a file that exists: closing it again would drop the locks that SQLite
        // may hold on it elsewhere in this process.
        pub fn create_if_missing(&self, name: &OsStr) -> io::Result<()> {
            match rustix::fs::statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::NOENT) => {}
                found => return Ok(found.map(|_| ())?),
            }
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
            match rustix::fs::openat(&self.handle, name, flags, Mode::from_raw_mode(0o644)) {
                Ok(_) | Err(Errno::EXIST) => Ok(()),
                Err(e) => Err(e.into()),
            }
        }
    }
}

#[cfg(unix)]
fn lost(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::StaleNetworkFileHandle,
        format!(
            "{} was moved or replaced while this command ran, so it stopped — run it again",
            path.display()
        ),
    )
}

#[cfg(not(unix))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FolderId;

#[cfg(not(unix))]
impl FolderId {
    pub fn at(_: &Path) -> Option<Self> {
        None
    }
}

#[cfg(not(unix))]
pub(crate) struct Folder(PathBuf);

#[cfg(not(unix))]
impl Folder {
    pub fn open(path: &Path, _: Option<&FolderId>) -> io::Result<Self> {
        path.metadata().map(|_| Self(path.to_path_buf()))
    }

    pub fn id(&self) -> Option<FolderId> {
        None
    }

    pub fn read_link(&self, name: &std::ffi::OsStr) -> Option<PathBuf> {
        std::fs::read_link(self.0.join(name)).ok()
    }

    pub fn check(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn read(&self, name: &std::ffi::OsStr) -> io::Result<String> {
        std::fs::read_to_string(self.0.join(name))
    }

    pub fn write(&self, name: &std::ffi::OsStr, text: &str) -> io::Result<()> {
        std::fs::write(self.0.join(name), text)
    }

    pub fn create_if_missing(&self, name: &std::ffi::OsStr) -> io::Result<()> {
        match std::fs::File::create_new(self.0.join(name)) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        }
    }
}
