//! A folder herdr keeps, used only through a handle to it. Each file or folder in it is
//! opened, made, renamed, listed or removed relative to the folder herdr opened, never
//! through a link. A folder moved away and replaced by a link while herdr works (while a hook
//! runs, say) redirects nothing: herdr goes on with the folder it opened.
//!
//! On unix this is `openat` and its kin, with `O_NOFOLLOW`. Elsewhere it is path-based: each
//! path is checked not to be a link before it is used, and folders and files are made
//! owner-only through herdr's platform calls, as `.herdr` always was there; a folder swapped
//! while herdr works is not caught.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

/// What an entry of a folder is, not following links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    File,
    Folder,
    Other,
}

/// How [`Dir::open_file`] opens a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    /// To read; never waits on a FIFO.
    Read,
    /// To lock, made owner-only if it isn't there.
    Lock,
    /// To write, made new and owner-only; one that is there already is an error.
    CreateNew,
}

/// A folder herdr opened, and the path it was opened at (for messages and hooks only:
/// nothing is opened by it).
pub(super) struct Dir {
    path: PathBuf,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
}

fn plain(name: &str) -> io::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a plain file name"),
        ));
    }
    Ok(())
}

fn not_regular(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{name} is not a regular file"),
    )
}

impl Dir {
    /// Opens the folder `base`, following links (a source folder may be one), then each of
    /// `names` in turn inside it: a folder, not a link, made owner-only first when `create`.
    pub(super) fn open(base: &Path, names: &[&str], create: bool) -> io::Result<Dir> {
        let mut dir = Dir::base(base)?;
        for name in names {
            dir = dir.sub(name, create)?;
        }
        Ok(dir)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The bytes of the regular file `name` when it holds at most `max`; none when there is
    /// no `name`. Anything but a regular file (a link, a FIFO, a folder) or a larger file is
    /// an error.
    pub(super) fn read(&self, name: &str, max: u64) -> io::Result<Option<Vec<u8>>> {
        let file = match self.open_file(name, Open::Read) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut bytes = Vec::new();
        file.take(max + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{name} is larger than {max} bytes"),
            ));
        }
        Ok(Some(bytes))
    }

    /// Replaces `name` with `bytes`: written to a new owner-only temp file beside it
    /// (`.<name>.<pid>.tmp`), then renamed over it, so a reader sees all of it or none. The
    /// caller holds the lock that keeps writers apart.
    pub(super) fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        plain(name)?;
        let temp = format!(".{name}.{}.tmp", std::process::id());
        // What a write that died left behind: the temp file is made new.
        let _ = self.remove_file(&temp);
        let written = (|| {
            let mut file = self.open_file(&temp, Open::CreateNew)?;
            file.write_all(bytes)?;
            self.rename(&temp, name)
        })();
        if written.is_err() {
            let _ = self.remove_file(&temp);
        }
        written
    }

    /// The lock file `name`, made owner-only if it isn't there.
    pub(super) fn lock_file(&self, name: &str) -> io::Result<File> {
        self.open_file(name, Open::Lock)
    }

    /// Whether nothing is at `name`. An error other than "not there" is said, not taken for
    /// absence.
    pub(super) fn absent(&self, name: &str) -> io::Result<bool> {
        Ok(self.kind(name)?.is_none())
    }

    /// Every entry of this folder by name, with what it is, `.` and `..` left out. A name
    /// that is not UTF-8 or not a plain file name (on unix `\` is allowed in one) is none
    /// herdr wrote and is left out.
    pub(super) fn entries(&self) -> io::Result<Vec<(String, Kind)>> {
        let mut found = Vec::new();
        for name in self.names()? {
            if plain(&name).is_err() {
                continue;
            }
            // One removed since it was listed is no longer an entry.
            if let Some(kind) = self.kind(&name)? {
                found.push((name, kind));
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(found)
    }
}

#[cfg(unix)]
mod unix {
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::path::Path;

    use super::{not_regular, plain, Dir, Kind, Open};

    fn c_name(name: &str) -> io::Result<CString> {
        plain(name)?;
        CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    fn check(result: libc::c_int) -> io::Result<libc::c_int> {
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(result)
        }
    }

    /// Clears the calling thread's errno, so a `readdir` that returns nothing can say whether
    /// it failed. False where herdr doesn't know how; a listing there ends at the first
    /// nothing.
    #[cfg(target_os = "linux")]
    fn clear_errno() -> bool {
        // SAFETY: the calling thread's errno, always valid to write.
        unsafe { *libc::__errno_location() = 0 };
        true
    }

    #[cfg(target_os = "android")]
    fn clear_errno() -> bool {
        // SAFETY: the calling thread's errno, always valid to write.
        unsafe { *libc::__errno() = 0 };
        true
    }

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    fn clear_errno() -> bool {
        // SAFETY: the calling thread's errno, always valid to write.
        unsafe { *libc::__error() = 0 };
        true
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd"
    )))]
    fn clear_errno() -> bool {
        false
    }

    /// Closes a directory stream on every way out.
    struct Stream(*mut libc::DIR);

    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: a stream fdopendir returned, closed only here.
            unsafe { libc::closedir(self.0) };
        }
    }

    impl Dir {
        pub(super) fn base(path: &Path) -> io::Result<Dir> {
            use std::os::unix::fs::OpenOptionsExt as _;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(path)?;
            Ok(Dir {
                path: path.to_path_buf(),
                fd: file.into(),
            })
        }

        /// The folder `name` in this one, not through a link: made owner-only first when
        /// `create`.
        pub(in super::super) fn sub(&self, name: &str, create: bool) -> io::Result<Dir> {
            let c_name = c_name(name)?;
            let at = self.fd.as_raw_fd();
            if create {
                // SAFETY: a live descriptor and a NUL-terminated name.
                if unsafe { libc::mkdirat(at, c_name.as_ptr(), 0o700) } < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::AlreadyExists {
                        return Err(err);
                    }
                }
            }
            // SAFETY: as above; the descriptor returned is owned just below.
            let fd = check(unsafe {
                libc::openat(
                    at,
                    c_name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            })?;
            Ok(Dir {
                path: self.path.join(name),
                // SAFETY: a new descriptor openat returned, owned by nothing else.
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
            })
        }

        pub(super) fn open_file(&self, name: &str, how: Open) -> io::Result<File> {
            let c_name = c_name(name)?;
            let flags = match how {
                Open::Read => libc::O_RDONLY | libc::O_NONBLOCK,
                Open::Lock => libc::O_RDWR | libc::O_CREAT | libc::O_NONBLOCK,
                Open::CreateNew => libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            };
            // SAFETY: a live descriptor and a NUL-terminated name; the mode is read only
            // with O_CREAT. The descriptor returned is owned just below.
            let fd = check(unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            })?;
            // SAFETY: a new descriptor openat returned, owned by nothing else.
            let file = unsafe { File::from_raw_fd(fd) };
            if !file.metadata()?.is_file() {
                return Err(not_regular(name));
            }
            Ok(file)
        }

        pub(in super::super) fn rename(&self, from: &str, to: &str) -> io::Result<()> {
            let (from, to) = (c_name(from)?, c_name(to)?);
            let at = self.fd.as_raw_fd();
            // SAFETY: a live descriptor and NUL-terminated names.
            check(unsafe { libc::renameat(at, from.as_ptr(), at, to.as_ptr()) }).map(drop)
        }

        pub(in super::super) fn remove_file(&self, name: &str) -> io::Result<()> {
            let c_name = c_name(name)?;
            // SAFETY: a live descriptor and a NUL-terminated name.
            check(unsafe { libc::unlinkat(self.fd.as_raw_fd(), c_name.as_ptr(), 0) }).map(drop)
        }

        pub(in super::super) fn kind(&self, name: &str) -> io::Result<Option<Kind>> {
            self.stat(name, libc::AT_SYMLINK_NOFOLLOW)
        }

        pub(in super::super) fn kind_followed(&self, name: &str) -> io::Result<Option<Kind>> {
            self.stat(name, 0)
        }

        fn stat(&self, name: &str, flags: libc::c_int) -> io::Result<Option<Kind>> {
            let c_name = c_name(name)?;
            let mut stat = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: a live descriptor, a NUL-terminated name and room for one stat.
            let result = unsafe {
                libc::fstatat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    stat.as_mut_ptr(),
                    flags,
                )
            };
            if result < 0 {
                let err = io::Error::last_os_error();
                return match err.kind() {
                    io::ErrorKind::NotFound => Ok(None),
                    _ => Err(err),
                };
            }
            // SAFETY: fstatat filled it in.
            let mode = unsafe { stat.assume_init() }.st_mode & libc::S_IFMT;
            Ok(Some(match mode {
                libc::S_IFREG => Kind::File,
                libc::S_IFDIR => Kind::Folder,
                _ => Kind::Other,
            }))
        }

        pub(super) fn names(&self) -> io::Result<Vec<String>> {
            // fdopendir takes the descriptor it is given: the same folder opened again, with a
            // read position of its own, closed with the stream.
            // SAFETY: a live descriptor and a NUL-terminated name; the new descriptor is owned
            // by the stream or closed here.
            let again = check(unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    c".".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            })?;
            // SAFETY: a descriptor of a folder this call owns.
            let stream = unsafe { libc::fdopendir(again) };
            if stream.is_null() {
                let err = io::Error::last_os_error();
                // SAFETY: fdopendir failed, so the descriptor is still this call's to close.
                unsafe { libc::close(again) };
                return Err(err);
            }
            let stream = Stream(stream);
            let mut names = Vec::new();
            loop {
                let checked = clear_errno();
                // SAFETY: a live stream; the entry is read before the next call.
                let entry = unsafe { libc::readdir(stream.0) };
                if entry.is_null() {
                    let err = io::Error::last_os_error();
                    if checked && err.raw_os_error().is_some_and(|code| code != 0) {
                        return Err(err);
                    }
                    break;
                }
                // SAFETY: readdir's entry holds a NUL-terminated name.
                let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
                if let Ok(name) = name.to_str() {
                    if name != "." && name != ".." {
                        names.push(name.to_owned());
                    }
                }
            }
            Ok(names)
        }
    }
}

#[cfg(not(unix))]
mod other {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::path::Path;

    use super::{not_regular, plain, Dir, Kind, Open};

    fn not_a_folder(path: &Path) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a folder", path.display()),
        )
    }

    fn is_link(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
    }

    impl Dir {
        pub(super) fn base(path: &Path) -> io::Result<Dir> {
            if !std::fs::metadata(path)?.is_dir() {
                return Err(not_a_folder(path));
            }
            Ok(Dir {
                path: path.to_path_buf(),
            })
        }

        pub(in super::super) fn sub(&self, name: &str, create: bool) -> io::Result<Dir> {
            plain(name)?;
            let path = self.path.join(name);
            if create && !is_link(&path) {
                match crate::platform::create_remote_private_dir(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
            if !std::fs::symlink_metadata(&path)?.is_dir() {
                return Err(not_a_folder(&path));
            }
            Ok(Dir { path })
        }

        pub(super) fn open_file(&self, name: &str, how: Open) -> io::Result<File> {
            plain(name)?;
            let path = self.path.join(name);
            if is_link(&path) {
                return Err(not_regular(name));
            }
            let file = match how {
                Open::Read => OpenOptions::new().read(true).open(&path)?,
                Open::CreateNew => crate::platform::create_config_temporary(&path, true)?,
                Open::Lock => {
                    match crate::platform::create_config_temporary(&path, true) {
                        Ok(_) => {}
                        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(err) => return Err(err),
                    }
                    OpenOptions::new().read(true).write(true).open(&path)?
                }
            };
            if !file.metadata()?.is_file() {
                return Err(not_regular(name));
            }
            Ok(file)
        }

        pub(in super::super) fn rename(&self, from: &str, to: &str) -> io::Result<()> {
            plain(from)?;
            plain(to)?;
            crate::platform::replace_file(&self.path.join(from), &self.path.join(to))
        }

        pub(in super::super) fn remove_file(&self, name: &str) -> io::Result<()> {
            plain(name)?;
            std::fs::remove_file(self.path.join(name))
        }

        pub(in super::super) fn kind(&self, name: &str) -> io::Result<Option<Kind>> {
            plain(name)?;
            Self::of(std::fs::symlink_metadata(self.path.join(name)))
        }

        pub(in super::super) fn kind_followed(&self, name: &str) -> io::Result<Option<Kind>> {
            plain(name)?;
            Self::of(std::fs::metadata(self.path.join(name)))
        }

        fn of(meta: io::Result<std::fs::Metadata>) -> io::Result<Option<Kind>> {
            match meta {
                Ok(meta) if meta.file_type().is_symlink() => Ok(Some(Kind::Other)),
                Ok(meta) if meta.is_file() => Ok(Some(Kind::File)),
                Ok(meta) if meta.is_dir() => Ok(Some(Kind::Folder)),
                Ok(_) => Ok(Some(Kind::Other)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            }
        }

        pub(super) fn names(&self) -> io::Result<Vec<String>> {
            let mut names = Vec::new();
            for entry in std::fs::read_dir(&self.path)? {
                if let Ok(name) = entry?.file_name().into_string() {
                    names.push(name);
                }
            }
            Ok(names)
        }
    }
}

#[cfg(test)]
mod tests;
