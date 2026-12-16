//! Images on Feed cards. `herdr feed ask --image PATH` copies each image the asker names,
//! after checking it is one (by its bytes, not its name) and small enough, into the feeds
//! folder's owner-only `.herdr-images/<sha256>`, and lists it in the card's `images` as
//! `{sha256, mime, size, name}`. The app fetches the bytes with `feed.image`, which reads
//! nothing but `.herdr-images/<64 hex digits>`, and checks them against the sha256: no path a
//! caller wrote is ever opened by the server, and no card makes anyone fetch from the web.
//!
//! herdr never removes a stored image, so a card shows its images for as long as any of its
//! copies is listed (the answered ones, receipt records), wherever they are kept. The store
//! has a quota ([`STORE_MAX_BYTES`]) instead: staging is refused once it is full.
//! ponytail: no automatic cleanup; when the quota is reached in practice, remove an image
//! together with the last card record that lists it (in `receipts` and the legacy copies).

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::{error, write_private};
use crate::api::schema::ErrorBody;

/// Images on one card.
pub(crate) const MAX_IMAGES: usize = 4;
/// Bytes in one image.
pub(crate) const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// Bytes of all stored images on this machine.
const STORE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Bytes `feed.image` returns at a time.
const CHUNK_BYTES: u64 = 512 * 1024;

fn images_dir(feeds: &Path) -> PathBuf {
    feeds.join(".herdr-images")
}

/// The image type of `bytes`, by their first bytes; nil when they are no image the app shows.
pub(crate) fn sniff(bytes: &[u8]) -> Option<&'static str> {
    let at = |offset: usize, magic: &[u8]| bytes.get(offset..offset + magic.len()) == Some(magic);
    if at(0, b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if at(0, b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if at(0, b"GIF87a") || at(0, b"GIF89a") {
        Some("image/gif")
    } else if at(0, b"RIFF") && at(8, b"WEBP") {
        Some("image/webp")
    } else if at(4, b"ftyp")
        && ["heic", "heix", "mif1", "msf1"]
            .iter()
            .any(|brand| at(8, brand.as_bytes()))
    {
        Some("image/heic")
    } else {
        None
    }
}

fn is_sha256(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The store, made owner-only: created 0700, or, when it is there, a real directory of this
/// user's that is set to 0700 again (a restored copy may have come back readable).
fn private_store(feeds: &Path) -> std::io::Result<PathBuf> {
    let dir = images_dir(feeds);
    std::fs::create_dir_all(feeds)?;
    match crate::platform::create_remote_private_dir(&dir) {
        Err(exists) if exists.kind() == std::io::ErrorKind::AlreadyExists => {}
        created => created?,
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    owner_only(&dir, &meta, 0o700)?;
    Ok(dir)
}

/// Sets `path` to `mode` when it belongs to this user; refuses one that belongs to another.
#[cfg(unix)]
fn owner_only(path: &Path, meta: &std::fs::Metadata, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // SAFETY: getuid has no preconditions and cannot fail.
    if meta.uid() != unsafe { libc::getuid() } {
        return Err(std::io::Error::other(format!(
            "{} belongs to another user",
            path.display()
        )));
    }
    if meta.mode() & 0o777 != mode {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Windows: the store inherits the private ACL of the account's config folder.
#[cfg(not(unix))]
fn owner_only(_path: &Path, _meta: &std::fs::Metadata, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

/// The bytes stored under `sha256` in `dir`, when it is a file that holds exactly those.
fn read_verified(dir: &Path, sha256: &str) -> Option<Vec<u8>> {
    let path = dir.join(sha256);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    (hex(&Sha256::digest(&bytes)) == sha256).then_some(bytes)
}

/// Copies the image at `path` into the feeds folder `feeds` and returns its `images` entry.
/// Runs in the asker's own process (the CLI), so it reads only what the asker can read.
pub(crate) fn stage(feeds: &Path, path: &Path) -> Result<Value, String> {
    let shown = path.display();
    // Before opening: a FIFO would block the open, a folder fails it on some systems.
    let is_file = |meta: std::io::Result<std::fs::Metadata>| -> Result<(), String> {
        match meta {
            Ok(meta) if meta.is_file() => Ok(()),
            Ok(_) => Err(format!("{shown}: not a file")),
            Err(err) => Err(format!("{shown}: {err}")),
        }
    };
    is_file(std::fs::metadata(path))?;
    let file = File::open(path).map_err(|open| format!("{shown}: {open}"))?;
    is_file(file.metadata())?;
    let mut bytes = Vec::new();
    file.take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|read| format!("{shown}: {read}"))?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(format!(
            "{shown}: larger than {} MiB",
            MAX_IMAGE_BYTES / 1024 / 1024
        ));
    }
    let mime = sniff(&bytes)
        .ok_or_else(|| format!("{shown}: not a PNG, JPEG, GIF, WebP or HEIC image"))?;
    let sha256 = hex(&Sha256::digest(&bytes));
    let store_error = |err: std::io::Error| format!("the Feed's image store: {err}");
    let dir = private_store(feeds).map_err(store_error)?;
    let target = dir.join(&sha256);
    if read_verified(&dir, &sha256).is_some() {
        let meta = std::fs::symlink_metadata(&target).map_err(store_error)?;
        owner_only(&target, &meta, 0o600).map_err(store_error)?;
    } else {
        let used: u64 = std::fs::read_dir(&dir)
            .map_err(store_error)?
            .flatten()
            .filter_map(|entry| entry.metadata().ok())
            .map(|meta| meta.len())
            .sum();
        if used + bytes.len() as u64 > STORE_MAX_BYTES {
            return Err(format!(
                "the Feed's image store {} is full ({} GiB)",
                dir.display(),
                STORE_MAX_BYTES / 1024 / 1024 / 1024
            ));
        }
        // New, or damaged: written whole, owner-only, in one rename.
        write_private(&target, &bytes).map_err(store_error)?;
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(json!({"sha256": sha256, "mime": mime, "size": bytes.len(), "name": name}))
}

/// `feed.ask`'s check of a card's `images`: at most [`MAX_IMAGES`], each one stored on this
/// machine. Each entry is rewritten from the stored file (type by its bytes, its size, a
/// plain name), so the app never trusts what the card claims. Cheap (no hashing): it runs
/// on the app's loop; staging checked the bytes, and the app checks them again.
pub(crate) fn check(feeds: &Path, card: &mut Map<String, Value>) -> Result<(), ErrorBody> {
    let Some(images) = card.get("images") else {
        return Ok(());
    };
    let invalid = |message: String| error("invalid_params", format!("images: {message}"));
    let Some(images) = images.as_array() else {
        return Err(invalid("must be a list".into()));
    };
    if images.len() > MAX_IMAGES {
        return Err(invalid(format!("at most {MAX_IMAGES}")));
    }
    let mut checked = Vec::with_capacity(images.len());
    for image in images {
        let sha256 = image["sha256"].as_str().unwrap_or_default();
        if !is_sha256(sha256) {
            return Err(invalid(
                "each needs the sha256 of an image staged by `herdr feed ask --image`".into(),
            ));
        }
        let (mime, size) = describe(feeds, sha256)
            .ok_or_else(|| invalid(format!("{sha256} is not staged on this machine")))?;
        let name: String = image["name"]
            .as_str()
            .unwrap_or_default()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|char| !char.is_control())
            .take(200)
            .collect();
        checked.push(json!({"sha256": sha256, "mime": mime, "size": size, "name": name}));
    }
    card.insert("images".into(), Value::Array(checked));
    Ok(())
}

/// A stored image's type (by its first bytes) and size, and the open file; nil unless it is
/// a regular file in a real store directory.
fn open_stored(feeds: &Path, sha256: &str) -> Option<(&'static str, u64, File)> {
    let dir = images_dir(feeds);
    if !is_sha256(sha256) || !std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let path = dir.join(sha256);
    if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let mut file = File::open(&path).ok()?;
    let size = file.metadata().ok()?.len();
    let mut head = [0u8; 16];
    let read = file.read(&mut head).ok()?;
    let mime = sniff(&head[..read])?;
    (size <= MAX_IMAGE_BYTES).then_some((mime, size, file))
}

fn describe(feeds: &Path, sha256: &str) -> Option<(&'static str, u64)> {
    open_stored(feeds, sha256).map(|(mime, size, _)| (mime, size))
}

/// One chunk of a stored image for `feed.image`: its type, whole size, and the bytes from
/// `offset`, at most [`CHUNK_BYTES`]. Only `.herdr-images/<64 hex digits>` is ever opened.
pub(crate) fn chunk(
    feeds: &Path,
    sha256: &str,
    offset: u64,
) -> Result<(&'static str, u64, Vec<u8>), ErrorBody> {
    if !is_sha256(sha256) {
        return Err(error(
            "invalid_params",
            "sha256 must be 64 lowercase hex digits",
        ));
    }
    let (mime, size, mut file) = open_stored(feeds, sha256)
        .ok_or_else(|| error("not_found", "no such image on this machine"))?;
    if offset > size {
        return Err(error("invalid_params", "offset exceeds the image's size"));
    }
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(offset))
        .map_err(|seek| error("feed_image_error", seek.to_string()))?;
    let mut bytes = Vec::new();
    file.take(CHUNK_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|read| error("feed_image_error", read.to_string()))?;
    Ok((mime, size, bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("herdr-feed-images-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    #[test]
    fn an_image_is_staged_checked_and_served() {
        let feeds = temp_dir("flow");
        let shot = feeds.join("shot.png");
        std::fs::write(&shot, PNG).unwrap();
        let entry = stage(&feeds, &shot).unwrap();
        assert_eq!(entry["mime"], "image/png");
        assert_eq!(entry["name"], "shot.png");
        let sha256 = entry["sha256"].as_str().unwrap().to_owned();

        // The card's claims are replaced with the file's facts; a path in the name is cut.
        let mut card = json!({"images": [{"sha256": sha256, "mime": "text/html", "size": 1, "name": "/etc/x.png"}]});
        check(&feeds, card.as_object_mut().unwrap()).unwrap();
        assert_eq!(
            card["images"][0],
            json!({"sha256": sha256, "mime": "image/png", "size": PNG.len(), "name": "x.png"})
        );

        let (mime, size, bytes) = chunk(&feeds, &sha256, 0).unwrap();
        assert_eq!(
            (mime, size, bytes.as_slice()),
            ("image/png", PNG.len() as u64, PNG)
        );
        assert_eq!(chunk(&feeds, &sha256, 4).unwrap().2, &PNG[4..]);
        assert_eq!(
            chunk(&feeds, "../shot.png", 0).unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            chunk(&feeds, &"0".repeat(64), 0).unwrap_err().code,
            "not_found"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_store_is_owner_only_even_when_restored_readable() {
        use std::os::unix::fs::PermissionsExt;
        let feeds = temp_dir("private");
        let shot = feeds.join("shot.png");
        std::fs::write(&shot, PNG).unwrap();
        let sha256 = stage(&feeds, &shot).unwrap()["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let dir = images_dir(&feeds);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&dir.join(&sha256))), (0o700, 0o600));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(dir.join(&sha256), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        stage(&feeds, &shot).unwrap();
        assert_eq!((mode(&dir), mode(&dir.join(&sha256))), (0o700, 0o600));
    }

    #[test]
    fn a_damaged_stored_image_is_replaced_when_staged_again() {
        let feeds = temp_dir("damaged");
        let shot = feeds.join("shot.png");
        std::fs::write(&shot, PNG).unwrap();
        let sha256 = stage(&feeds, &shot).unwrap()["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut other = PNG.to_vec();
        other.push(1);
        std::fs::write(images_dir(&feeds).join(&sha256), &other).unwrap();
        stage(&feeds, &shot).unwrap();
        assert_eq!(chunk(&feeds, &sha256, 0).unwrap().2, PNG);
    }

    #[test]
    fn only_small_images_are_staged_and_only_staged_ones_pass() {
        let feeds = temp_dir("refuse");
        let text = feeds.join("notes.png");
        std::fs::write(&text, b"<html>not an image</html>").unwrap();
        assert!(stage(&feeds, &text).unwrap_err().contains("not a PNG"));
        let big = feeds.join("big.png");
        let mut bytes = PNG.to_vec();
        bytes.resize(MAX_IMAGE_BYTES as usize + 1, 0);
        std::fs::write(&big, bytes).unwrap();
        assert!(stage(&feeds, &big).unwrap_err().contains("larger than"));
        assert!(stage(&feeds, &feeds).unwrap_err().contains("not a file"));

        let missing = "0".repeat(64);
        let mut card = json!({"images": [{"sha256": missing}]});
        assert_eq!(
            check(&feeds, card.as_object_mut().unwrap())
                .unwrap_err()
                .code,
            "invalid_params"
        );
        let mut card = json!({"images": [{"sha256": "../../x"}]});
        assert!(check(&feeds, card.as_object_mut().unwrap()).is_err());
        let mut card = json!({"images": vec![json!({}); MAX_IMAGES + 1]});
        assert!(check(&feeds, card.as_object_mut().unwrap())
            .unwrap_err()
            .message
            .contains("at most"));
        let mut card = json!({"title": "no images"});
        assert!(check(&feeds, card.as_object_mut().unwrap()).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_without_blocking() {
        let feeds = temp_dir("fifo");
        let fifo = feeds.join("pipe.png");
        let path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(stage(&feeds, &fifo).unwrap_err().contains("not a file"));
    }

    #[test]
    fn types_are_told_by_their_bytes() {
        assert_eq!(sniff(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(sniff(b"GIF89a..."), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"\0\0\0\x18ftypheic\0\0"), Some("image/heic"));
        assert_eq!(
            sniff(b"\0\0\0\x18ftypisom\0\0"),
            None,
            "an MP4 is not an image"
        );
        assert_eq!(sniff(b"%PDF-1.7"), None);
    }
}
