//! The detached host owns the attach executable for exactly as long as it
//! accepts connections. A later update may remove the host's original path.
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::{ensure_dir, locked_call, validate_id};

const PREFIX: &str = "herdr-";

pub(crate) fn path(dir: &Path, id: &str) -> PathBuf {
    dir.join("bin").join(format!("{PREFIX}{id}"))
}

pub(crate) struct AttachExecutable(PathBuf);

impl AttachExecutable {
    /// Called by the selected host under active.lock, before publishing
    /// "starting". Resolve symlinks so the link pins the executable itself.
    pub(crate) fn create(dir: &Path, id: &str) -> io::Result<Self> {
        let source = std::env::current_exe()?.canonicalize()?;
        Self::pin(dir, id, &source, |from, to| fs::hard_link(from, to))
    }

    fn pin(
        dir: &Path,
        id: &str,
        source: &Path,
        link: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> io::Result<Self> {
        validate_id(id)?;
        ensure_dir(&dir.join("bin"))?;
        let path = path(dir, id);
        if link(source, &path).is_ok() {
            return Ok(Self(path));
        }
        // Separate filesystems or a protected system install. Create the
        // copy exclusively and guard even a partial write against failure.
        let mut input = fs::File::open(source)?;
        let mut output = crate::platform::create_private_file(&path)?;
        let pinned = Self(path);
        io::copy(&mut input, &mut output)?;
        output.set_permissions(fs::Permissions::from_mode(0o700))?;
        Ok(pinned)
    }
}

impl Drop for AttachExecutable {
    fn drop(&mut self) {
        remove(&self.0);
    }
}

fn remove(path: &Path) {
    if let Err(err) = fs::remove_file(path) {
        if err.kind() != io::ErrorKind::NotFound {
            tracing::warn!(%err, path = %path.display(), "could not remove voice attach executable");
        }
    }
}

/// A killed host can leave a link or partial copy even before its first
/// status. Check the lock *after* finding each candidate so a concurrent
/// start cannot publish a new link behind a stale snapshot of the lock.
pub(crate) fn cleanup(dir: &Path) -> io::Result<()> {
    let bin = dir.join("bin");
    if !bin.try_exists()? {
        return Ok(());
    }
    ensure_dir(&bin)?;
    for entry in fs::read_dir(bin)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_prefix(PREFIX)) else {
            continue;
        };
        if validate_id(id).is_ok() && locked_call(dir)?.as_deref() != Some(id) {
            remove(&entry.path());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guest::store::tests::TempDir;
    use std::os::unix::fs::{symlink, MetadataExt};

    #[test]
    fn voice_attach_hard_link_and_cross_device_copy_survive_update_cleanup() {
        for cross_device in [false, true] {
            let dir = TempDir::new("voice-link");
            let build = dir.0.join("updates/build");
            fs::create_dir_all(&build).unwrap();
            let source = build.join("herdr");
            fs::write(&source, b"serving build").unwrap();
            fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
            let voice = dir.0.join("voice");
            ensure_dir(&voice).unwrap();
            let pinned = AttachExecutable::pin(&voice, "id", &source, |from, to| {
                if cross_device {
                    Err(io::ErrorKind::CrossesDevices.into())
                } else {
                    fs::hard_link(from, to)
                }
            })
            .unwrap();
            let attach = path(&voice, "id");
            let meta = fs::metadata(&attach).unwrap();
            assert_eq!(
                meta.ino() == fs::metadata(&source).unwrap().ino(),
                !cross_device
            );
            assert_ne!(meta.mode() & 0o100, 0);
            assert_eq!(
                fs::metadata(voice.join("bin")).unwrap().mode() & 0o777,
                0o700
            );
            fs::remove_dir_all(build).unwrap();
            assert_eq!(fs::read(&attach).unwrap(), b"serving build");
            drop(pinned);
            assert!(!attach.exists());
        }
    }

    #[test]
    fn voice_attach_failed_copy_removes_partial_output() {
        let dir = TempDir::new("voice-copy");
        ensure_dir(&dir.0).unwrap();
        // A directory opens on Unix but cannot be read as a regular file.
        assert!(AttachExecutable::pin(&dir.0, "failed", &dir.0, |_, _| {
            Err(io::ErrorKind::CrossesDevices.into())
        })
        .is_err());
        assert!(!path(&dir.0, "failed").exists());
    }

    #[test]
    fn voice_attach_never_overwrites_existing_files_or_follows_a_bin_symlink() {
        let dir = TempDir::new("voice-link");
        let outside = dir.0.join("outside");
        ensure_dir(&outside).unwrap();
        let bin = dir.0.join("bin");
        symlink(&outside, &bin).unwrap();
        fs::write(outside.join("herdr-id"), b"untouched").unwrap();
        assert!(cleanup(&dir.0).is_err());
        assert!(AttachExecutable::create(&dir.0, "other").is_err());
        assert!(AttachExecutable::create(&dir.0, "id").is_err());
        assert_eq!(fs::read(outside.join("herdr-id")).unwrap(), b"untouched");
        fs::remove_file(&bin).unwrap();
        fs::rename(outside, bin).unwrap();
        assert!(AttachExecutable::create(&dir.0, "id").is_err());
        assert_eq!(fs::read(path(&dir.0, "id")).unwrap(), b"untouched");
    }
}
