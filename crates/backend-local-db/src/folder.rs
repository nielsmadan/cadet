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
    use std::path::Component;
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

    // Opens a folder that can be entered, even one whose files cannot be listed.
    fn folder_flags() -> OFlags {
        #[cfg(target_vendor = "apple")]
        let search = OFlags::from_bits_retain(0x4000_0000);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let search = OFlags::PATH;
        #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
        let search = OFlags::RDONLY;
        search | OFlags::DIRECTORY | OFlags::CLOEXEC
    }

    // The name as the filesystem spells it, which may differ from `name` in case.
    #[cfg(target_vendor = "apple")]
    fn spelled(handle: &File, name: &OsStr) -> OsString {
        let path = rustix::fs::getpath(handle).ok();
        path.and_then(|path| {
            let path = PathBuf::from(OsString::from_vec(path.into_bytes()));
            path.file_name().map(OsStr::to_os_string)
        })
        .unwrap_or_else(|| name.to_os_string())
    }

    #[cfg(not(target_vendor = "apple"))]
    fn spelled(_: &File, name: &OsStr) -> OsString {
        name.to_os_string()
    }

    impl Folder {
        fn new(path: PathBuf, handle: File) -> io::Result<Self> {
            let id = FolderId::of(&handle.metadata()?);
            Ok(Self { path, handle, id })
        }

        pub fn open(path: &Path, expected: Option<&FolderId>) -> io::Result<Self> {
            let handle = rustix::fs::open(path, folder_flags(), Mode::empty())?;
            let folder = Self::new(path.to_path_buf(), handle.into())?;
            match expected {
                Some(expected) if *expected != folder.id => Err(lost(path)),
                _ => Ok(folder),
            }
        }

        fn again(&self) -> io::Result<Self> {
            Self::new(self.path.clone(), self.handle.try_clone()?)
        }

        fn enter(&self, name: &OsStr) -> io::Result<Self> {
            let flags = folder_flags() | OFlags::NOFOLLOW;
            let handle = rustix::fs::openat(&self.handle, name, flags, Mode::empty())?.into();
            let path = match name == ".." {
                true => self.path.parent().unwrap_or(&self.path).to_path_buf(),
                false => self.path.join(spelled(&handle, name)),
            };
            Self::new(path, handle)
        }

        // Where the file `name` leads, and the folder it is in unless that is missing. Each step
        // starts from the folder opened before it, and a link back to this folder's path leads
        // to this folder, so one that takes its path meanwhile is never used.
        pub fn find(
            &self,
            name: &OsStr,
            resolve: impl Fn(&Path) -> PathBuf,
        ) -> io::Result<(PathBuf, Option<FolderId>)> {
            let mut here = self.again()?;
            let mut steps = vec![name.to_os_string()];
            // As many links in a row as Linux follows.
            let mut links = 40;
            while let Some(step) = steps.pop() {
                if step == "/" {
                    here = Self::open(Path::new("/"), None)?;
                } else if let Some(target) = here.read_link(&step) {
                    if links == 0 {
                        return Err(Errno::LOOP.into());
                    }
                    links -= 1;
                    let parts = target.components().rev();
                    steps.extend(
                        parts
                            .filter(|part| *part != Component::CurDir)
                            .map(|part| part.as_os_str().to_os_string()),
                    );
                    continue;
                } else if steps.is_empty() && step != ".." {
                    let named = here.path.join(&step);
                    let spelled = resolve(&named);
                    let spelled = spelled
                        .file_name()
                        .filter(|name| here.is_one_entry(&step, name));
                    let store = spelled.map_or(named, |name| here.path.join(name));
                    return Ok((store, Some(here.id)));
                } else {
                    here = match here.enter(&step) {
                        Ok(next) => next,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            let missing = here.path.join(step);
                            return Ok((
                                missing.join(steps.iter().rev().collect::<PathBuf>()),
                                None,
                            ));
                        }
                        Err(e) => return Err(e),
                    };
                }
                if here.path == self.path {
                    here = self.again()?;
                }
            }
            Ok((here.path, None))
        }

        // Whether both names are spellings of one entry. A file with a single link has only one
        // name, so two names that reach it can differ only in how the filesystem compares them.
        fn is_one_entry(&self, one: &OsStr, other: &OsStr) -> bool {
            let about = |name| {
                let about =
                    rustix::fs::statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
                (about.st_nlink == 1).then_some((about.st_dev, about.st_ino))
            };
            about(one).is_some_and(|found| about(other) == Some(found))
        }

        pub fn id(&self) -> Option<FolderId> {
            Some(self.id.clone())
        }

        fn read_link(&self, name: &OsStr) -> Option<PathBuf> {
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

        // Follows links, so they stay and the file they lead to is replaced.
        pub fn write(&self, name: &OsStr, text: &str, secret: bool) -> io::Result<()> {
            if self.read_link(name).is_none() {
                return self.replace(name, text, secret);
            }
            let (path, _) = self.find(name, |path| {
                path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
            })?;
            let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(Errno::ISDIR.into());
            };
            Self::open(folder, None)?.replace(name, text, secret)
        }

        // A write that fails halfway leaves the old text in place.
        fn replace(&self, name: &OsStr, text: &str, secret: bool) -> io::Result<()> {
            let private = Mode::RUSR | Mode::WUSR;
            let most = if secret { private } else { Mode::all() };
            let now = match rustix::fs::statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(about) => Some(Mode::from_raw_mode(about.st_mode & 0o7777) & most),
                Err(Errno::NOENT) => None,
                Err(e) => return Err(e.into()),
            };
            let mut tmp = OsString::from(".");
            tmp.push(name);
            tmp.push(format!(".tmp.{}", std::process::id()));
            let _ = rustix::fs::unlinkat(&self.handle, &tmp, AtFlags::empty());
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
            let mode = match secret || now.is_some() {
                true => private,
                false => Mode::from_raw_mode(0o666),
            };
            let mut file = File::from(rustix::fs::openat(&self.handle, &tmp, flags, mode)?);
            let written = file
                .write_all(text.as_bytes())
                .and_then(|()| Ok(now.map_or(Ok(()), |now| rustix::fs::fchmod(&file, now))?))
                .and_then(|()| {
                    Ok(rustix::fs::renameat(
                        &self.handle,
                        &tmp,
                        &self.handle,
                        name,
                    )?)
                });
            if written.is_err() {
                let _ = rustix::fs::unlinkat(&self.handle, &tmp, AtFlags::empty());
            }
            written
        }

        pub fn check_writable(&self, name: &OsStr) -> io::Result<()> {
            let flags = OFlags::WRONLY | OFlags::CLOEXEC;
            match rustix::fs::openat(&self.handle, name, flags, Mode::empty()) {
                Ok(_) | Err(Errno::NOENT) => Ok(()),
                Err(e) => Err(e.into()),
            }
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

    pub fn find(
        &self,
        name: &std::ffi::OsStr,
        resolve: impl Fn(&Path) -> PathBuf,
    ) -> io::Result<(PathBuf, Option<FolderId>)> {
        Ok((resolve(&self.0.join(name)), None))
    }

    pub fn check(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn read(&self, name: &std::ffi::OsStr) -> io::Result<String> {
        std::fs::read_to_string(self.0.join(name))
    }

    pub fn write(&self, name: &std::ffi::OsStr, text: &str, _secret: bool) -> io::Result<()> {
        let path = self.0.join(name);
        let path = path.canonicalize().unwrap_or(path);
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        let written = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    pub fn check_writable(&self, _name: &std::ffi::OsStr) -> io::Result<()> {
        Ok(())
    }

    pub fn create_if_missing(&self, name: &std::ffi::OsStr) -> io::Result<()> {
        match std::fs::File::create_new(self.0.join(name)) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        }
    }
}
