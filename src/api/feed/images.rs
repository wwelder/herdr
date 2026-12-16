//! Images on Feed cards. `herdr feed ask --image PATH` copies each image the asker names,
//! after checking it is one (by its bytes, not its name) and small enough, into the feeds
//! folder's hidden, owner-only `.images/<sha256>`, and lists it in the card's `images` as
//! `{sha256, mime, size, name}`. The app fetches the bytes with `feed.image`, which reads
//! nothing but `.images/<64 hex digits>`: no path a caller wrote is ever opened by the
//! server, and no card makes anyone fetch from the web.
//!
//! The answered copies of a card keep its JSON, so its images stay in the owner's history.
//! An image is kept [`KEEP`] after the last ask that listed it, longer than an answered
//! card's history ([`super::ANSWERED_KEEP`]); the Feed ticker then removes it. Nothing reads
//! the cards for this: they live in several stores (receipt records hold them inside), and a
//! scan that missed one would delete an image a card still shows.
//! ponytail: a card older than KEEP that is still open shows its images as gone.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::{error, private_dir, write_private};
use crate::api::schema::ErrorBody;

/// Images on one card.
pub(crate) const MAX_IMAGES: usize = 4;
/// Bytes in one image.
pub(crate) const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// Bytes `feed.image` returns at a time.
const CHUNK_BYTES: u64 = 512 * 1024;
/// How long an image is kept after the last ask that listed it.
const KEEP: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// How long a temp file a staging that died left behind is kept.
const TEMP_KEEP: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the ticker looks for expired images.
const PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);

fn images_dir(feeds: &Path) -> PathBuf {
    feeds.join(".images")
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

/// The image store, held: an owner-only directory (never a symlink) and its lock, which keeps
/// staging, an ask's check and pruning apart, in every process that shares the folder.
struct Store {
    dir: PathBuf,
    _lock: File,
}

impl Store {
    fn open(feeds: &Path, create: bool) -> std::io::Result<Self> {
        let dir = images_dir(feeds);
        if create {
            std::fs::create_dir_all(feeds)?;
            private_dir(&dir)?;
        }
        if !std::fs::symlink_metadata(&dir)?.is_dir() {
            return Err(std::io::Error::other(format!(
                "{} is not a directory",
                dir.display()
            )));
        }
        let lock_path = dir.join(".lock");
        let lock = match crate::platform::create_private_file(&lock_path) {
            Err(exists) if exists.kind() == std::io::ErrorKind::AlreadyExists => {
                File::options().write(true).open(&lock_path)?
            }
            created => created?,
        };
        lock.lock()?;
        Ok(Self { dir, _lock: lock })
    }

    /// The image stored under `sha256`, whole, when it is a file that holds those bytes.
    fn read(&self, sha256: &str) -> Option<Vec<u8>> {
        let path = self.dir.join(sha256);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > MAX_IMAGE_BYTES {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        (hex(&Sha256::digest(&bytes)) == sha256).then_some(bytes)
    }

    /// Marks the image as just asked with, which restarts its [`KEEP`].
    fn touch(&self, sha256: &str) -> std::io::Result<()> {
        File::options()
            .append(true)
            .open(self.dir.join(sha256))?
            .set_modified(SystemTime::now())
    }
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
    let store =
        Store::open(feeds, true).map_err(|open| format!("the Feed's image store: {open}"))?;
    // A stored file that no longer holds these bytes is replaced, atomically.
    let stored = if store.read(&sha256).is_some() {
        store.touch(&sha256)
    } else {
        write_private(&store.dir.join(&sha256), &bytes)
    };
    stored.map_err(|write| format!("the Feed's image store: {write}"))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(json!({"sha256": sha256, "mime": mime, "size": bytes.len(), "name": name}))
}

/// `feed.ask`'s check of a card's `images`: at most [`MAX_IMAGES`], each one staged in the
/// feeds folder with the bytes its sha256 names. Each entry is rewritten from the stored
/// file (type by its bytes, its real size, a plain name), so the app never trusts what the
/// card claims, and each image's [`KEEP`] restarts.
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
    if images.is_empty() {
        return Ok(());
    }
    let store = Store::open(feeds, false)
        .map_err(|_| invalid("none is staged on this machine (`herdr feed ask --image`)".into()))?;
    let mut checked = Vec::with_capacity(images.len());
    for image in images {
        let sha256 = image["sha256"].as_str().unwrap_or_default();
        if !is_sha256(sha256) {
            return Err(invalid(
                "each needs the sha256 of an image staged by `herdr feed ask --image`".into(),
            ));
        }
        let bytes = store
            .read(sha256)
            .ok_or_else(|| invalid(format!("{sha256} is not staged on this machine")))?;
        let mime = sniff(&bytes).ok_or_else(|| invalid(format!("{sha256} is not an image")))?;
        store
            .touch(sha256)
            .map_err(|touch| error("feed_write_failed", touch.to_string()))?;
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
        checked.push(json!({"sha256": sha256, "mime": mime, "size": bytes.len(), "name": name}));
    }
    card.insert("images".into(), Value::Array(checked));
    Ok(())
}

/// One chunk of a staged image for `feed.image`: its type, whole size, and the bytes from
/// `offset`, at most [`CHUNK_BYTES`]. Only `.images/<64 hex digits>` is ever opened.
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
    let gone = || error("not_found", "no such image on this machine");
    let dir = images_dir(feeds);
    if !std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
        return Err(gone());
    }
    let path = dir.join(sha256);
    if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return Err(gone());
    }
    let mut file = File::open(&path).map_err(|_| gone())?;
    let size = file.metadata().map_err(|_| gone())?.len();
    if size > MAX_IMAGE_BYTES {
        return Err(gone());
    }
    let mut head = [0u8; 16];
    let read = file.read(&mut head).map_err(|_| gone())?;
    let mime = sniff(&head[..read]).ok_or_else(gone)?;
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

/// Runs [`prune`] at most once per [`PRUNE_EVERY`] per process.
pub(crate) fn prune_now_and_then(feeds: &Path) {
    static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.is_some_and(|at| at.elapsed() < PRUNE_EVERY) {
            return;
        }
        *last = Some(Instant::now());
    }
    prune(feeds, SystemTime::now());
}

/// Removes the images last asked with more than [`KEEP`] ago, and staging temp files older
/// than [`TEMP_KEEP`]. Only names herdr gives: anything else in the folder is left alone.
pub(crate) fn prune(feeds: &Path, now: SystemTime) {
    let Ok(store) = Store::open(feeds, false) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&store.dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let keep = if is_sha256(&name) {
            KEEP
        } else if is_staging_temp(&name) {
            TEMP_KEEP
        } else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let expired = meta
            .modified()
            .is_ok_and(|at| now.duration_since(at).unwrap_or_default() > keep);
        if meta.is_file() && expired {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// `.<sha256>.<pid>.tmp`, what [`write_private`] stages an image through.
fn is_staging_temp(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix('.')
        .and_then(|rest| rest.strip_suffix(".tmp"))
    else {
        return false;
    };
    rest.split_once('.').is_some_and(|(sha256, pid)| {
        is_sha256(sha256) && !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit())
    })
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
    fn an_image_is_staged_checked_served_and_expires() {
        let feeds = temp_dir("flow");
        let shot = feeds.join("shot.png");
        std::fs::write(&shot, PNG).unwrap();
        let entry = stage(&feeds, &shot).unwrap();
        assert_eq!(entry["mime"], "image/png");
        assert_eq!(entry["name"], "shot.png");
        let sha256 = entry["sha256"].as_str().unwrap().to_owned();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&images_dir(&feeds)), 0o700);
            assert_eq!(mode(&images_dir(&feeds).join(&sha256)), 0o600);
        }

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

        // Kept until KEEP after its last ask; files herdr did not name are left alone.
        std::fs::write(images_dir(&feeds).join("notes.txt"), b"mine").unwrap();
        prune(&feeds, SystemTime::now() + KEEP / 2);
        assert!(chunk(&feeds, &sha256, 0).is_ok());
        prune(&feeds, SystemTime::now() + KEEP + Duration::from_secs(60));
        assert_eq!(chunk(&feeds, &sha256, 0).unwrap_err().code, "not_found");
        assert!(images_dir(&feeds).join("notes.txt").exists());
    }

    #[test]
    fn a_damaged_stored_image_is_replaced_not_trusted() {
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
        let mut card = json!({"images": [{"sha256": sha256}]});
        assert!(
            check(&feeds, card.as_object_mut().unwrap()).is_err(),
            "bytes that are not the hash"
        );
        stage(&feeds, &shot).unwrap();
        assert_eq!(chunk(&feeds, &sha256, 0).unwrap().2, PNG);
        let mut card = json!({"images": [{"sha256": sha256}]});
        assert!(check(&feeds, card.as_object_mut().unwrap()).is_ok());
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
    fn only_herdrs_temp_names_count_as_temp() {
        let sha256 = "a".repeat(64);
        assert!(is_staging_temp(&format!(".{sha256}.123.tmp")));
        assert!(!is_staging_temp(".lock"));
        assert!(!is_staging_temp(&format!(".{sha256}.x.tmp")));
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
