//! A folder herdr keeps, used only through a handle to it. Each file or folder in it is
//! opened, made, renamed, listed or removed relative to the folder herdr opened, never
//! through a link, with `openat` and its kin and `O_NOFOLLOW`. A folder moved away and
//! replaced by a link while herdr works redirects nothing: herdr goes on with the folder it
//! opened. A folder herdr makes is owner-only and passes no other access on to what is made
//! in it ([`crate::platform::make_folder_private`]).
//!
//! Unix only: Windows has no such calls in std, and a path-based store would look its paths
//! up again after checking them.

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
    /// To write, made new and owner-only; one that is there already is an error.
    CreateNew,
}

/// How [`Dir::lock`] locks a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lock {
    /// Shared with other readers, waiting for a writer to finish.
    Read,
    /// Alone, waiting for the others to finish.
    Write,
    /// Alone, or not at all when another holds it.
    TryWrite,
}

/// A folder herdr opened, and the path it was opened at (for messages only: nothing is
/// opened by it).
pub(super) struct Dir {
    path: PathBuf,
    fd: std::os::fd::OwnedFd,
}

/// A name of one entry of a folder: not empty, `.` or `..`, and without `/` or NUL.
fn plain(name: &str) -> io::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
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

    /// Every entry of this folder by name, with what it is, `.` and `..` left out. A name
    /// that is not UTF-8 or not a plain file name is none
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

mod unix {
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::path::Path;

    use super::{not_regular, plain, Dir, Kind, Lock, Open};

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

        /// The folder `name` in this one, not through a link: made first when `create`,
        /// owner-only and passing no other access on ([`Dir::keep_private`]).
        pub(in super::super) fn sub(&self, name: &str, create: bool) -> io::Result<Dir> {
            let c_name = c_name(name)?;
            let at = self.fd.as_raw_fd();
            let mut made = false;
            if create {
                // SAFETY: a live descriptor and a NUL-terminated name.
                if unsafe { libc::mkdirat(at, c_name.as_ptr(), 0o700) } < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::AlreadyExists {
                        return Err(err);
                    }
                } else {
                    made = true;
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
            let sub = Dir {
                path: self.path.join(name),
                // SAFETY: a new descriptor openat returned, owned by nothing else.
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
            };
            if made {
                sub.keep_private()?;
            }
            Ok(sub)
        }

        /// Makes this folder owner-only, passing no other access on to what is made in it
        /// afterwards ([`crate::platform::make_folder_private`]).
        pub(in super::super) fn keep_private(&self) -> io::Result<()> {
            crate::platform::make_folder_private(self.fd.as_fd())
        }

        /// Locks this folder itself (`flock` on its handle), so locking makes nothing in it.
        /// Held until this handle is dropped; false when `how` is [`Lock::TryWrite`] and
        /// another holds it.
        pub(in super::super) fn lock(&self, how: Lock) -> io::Result<bool> {
            let operation = match how {
                Lock::Read => libc::LOCK_SH,
                Lock::Write => libc::LOCK_EX,
                Lock::TryWrite => libc::LOCK_EX | libc::LOCK_NB,
            };
            loop {
                // SAFETY: a live descriptor.
                if unsafe { libc::flock(self.fd.as_raw_fd(), operation) } == 0 {
                    return Ok(true);
                }
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock if how == Lock::TryWrite => return Ok(false),
                    _ => return Err(err),
                }
            }
        }

        pub(super) fn open_file(&self, name: &str, how: Open) -> io::Result<File> {
            let c_name = c_name(name)?;
            let flags = match how {
                Open::Read => libc::O_RDONLY | libc::O_NONBLOCK,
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

#[cfg(test)]
mod tests;
