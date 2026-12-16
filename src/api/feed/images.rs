//! Images on Feed cards. `herdr feed ask --image PATH` copies each image the asker names,
//! after checking it is one (by its bytes, not its name) and small enough, into the feeds
//! folder's hidden `.images/<sha256>`, and lists it in the card's `images` as
//! `{sha256, mime, size, name}`. The app fetches the bytes with `feed.image`, which reads
//! nothing but `.images/<64 hex digits>`: no path a caller wrote is ever opened by the
//! server, and no card makes anyone fetch from the web.
//!
//! The answered copies of a card keep its JSON, so its images stay in the owner's history.
//! An image no card mentions any more is removed by the Feed ticker a day after it was
//! staged ([`prune`]).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::{error, CARD_MAX_BYTES};
use crate::api::schema::ErrorBody;

/// Images on one card.
pub(crate) const MAX_IMAGES: usize = 4;
/// Bytes in one image.
pub(crate) const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// Bytes `feed.image` returns at a time.
const CHUNK_BYTES: u64 = 512 * 1024;
/// How long an image no card mentions is kept: a staged image's ask may still be on its way.
const UNUSED_KEEP: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the ticker looks for unused images.
const PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);
/// How many folders deep [`prune`] looks for cards (`<source>/.herdr/<waiting>/…`).
const CARD_DEPTH: usize = 4;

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

/// Copies the image at `path` into the feeds folder `feeds` and returns its `images` entry.
/// Runs in the asker's own process (the CLI), so it reads only what the asker can read.
pub(crate) fn stage(feeds: &Path, path: &Path) -> Result<Value, String> {
    let shown = path.display();
    let file = std::fs::File::open(path).map_err(|open| format!("{shown}: {open}"))?;
    if !file
        .metadata()
        .map_err(|meta| format!("{shown}: {meta}"))?
        .is_file()
    {
        return Err(format!("{shown}: not a file"));
    }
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
    let dir = images_dir(feeds);
    std::fs::create_dir_all(&dir).map_err(|create| format!("{}: {create}", dir.display()))?;
    store(&dir.join(&sha256), &bytes).map_err(|write| format!("{}: {write}", dir.display()))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(json!({"sha256": sha256, "mime": mime, "size": bytes.len(), "name": name}))
}

/// Writes `bytes` to `path` unless it is there: the name is the bytes' hash, so a file
/// already there holds them. Atomic, so a reader never sees half an image.
fn store(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if path.exists() {
        // Touched, so pruning counts the day from this ask.
        return std::fs::File::options()
            .append(true)
            .open(path)
            .and_then(|file| file.set_modified(SystemTime::now()));
    }
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let temp = path.with_file_name(format!(".{}.{nanos}.tmp", std::process::id()));
    std::fs::write(&temp, bytes)?;
    let linked = std::fs::hard_link(&temp, path);
    let _ = std::fs::remove_file(&temp);
    match linked {
        Err(link) if link.kind() != std::io::ErrorKind::AlreadyExists => Err(link),
        _ => Ok(()),
    }
}

/// `feed.ask`'s check of a card's `images`: at most [`MAX_IMAGES`], each one staged in the
/// feeds folder. Each entry is rewritten from the stored file (type by its bytes, its real
/// size, a plain name), so the app never trusts what the card claims.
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

/// A staged image's type and size, from the file itself.
fn describe(feeds: &Path, sha256: &str) -> Option<(&'static str, u64)> {
    let path = images_dir(feeds).join(sha256);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let mut head = [0u8; 16];
    let read = std::fs::File::open(&path).ok()?.read(&mut head).ok()?;
    Some((sniff(&head[..read])?, meta.len()))
}

/// One chunk of a staged image for `feed.image`: its type, whole size, and the bytes from
/// `offset`, at most [`CHUNK_BYTES`].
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
    let (mime, size) = describe(feeds, sha256)
        .ok_or_else(|| error("not_found", "no such image on this machine"))?;
    if offset > size {
        return Err(error("invalid_params", "offset exceeds the image's size"));
    }
    let mut file = std::fs::File::open(images_dir(feeds).join(sha256))
        .map_err(|open| error("feed_image_error", open.to_string()))?;
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(offset))
        .map_err(|seek| error("feed_image_error", seek.to_string()))?;
    let mut bytes = Vec::new();
    file.take(CHUNK_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|read| error("feed_image_error", read.to_string()))?;
    Ok((mime, size, bytes))
}

/// Removes the staged images no card under `feeds` mentions, once they are a day old. At most
/// once per [`PRUNE_EVERY`] per process: it reads every card.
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

pub(crate) fn prune(feeds: &Path, now: SystemTime) {
    let Ok(staged) = std::fs::read_dir(images_dir(feeds)) else {
        return;
    };
    let mut used = std::collections::HashSet::new();
    mentioned(feeds, CARD_DEPTH, &mut used);
    for entry in staged.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| now.duration_since(at).unwrap_or_default() > UNUSED_KEEP);
        // Leftover temp files (".<pid>.<nanos>.tmp") are pruned the same way.
        if old && !used.contains(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The sha256 of every image a card file (`*.json`) under `dir` lists, `depth` folders down.
fn mentioned(dir: &Path, depth: usize, used: &mut std::collections::HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() && depth > 0 && entry.file_name() != ".images" {
            mentioned(&path, depth - 1, used);
        } else if kind.is_file()
            && path.extension().is_some_and(|ext| ext == "json")
            && entry
                .metadata()
                .is_ok_and(|meta| meta.len() <= CARD_MAX_BYTES)
        {
            let Ok(card) =
                std::fs::read(&path).map(|bytes| serde_json::from_slice::<Value>(&bytes))
            else {
                continue;
            };
            let Ok(card) = card else { continue };
            for image in card["images"].as_array().into_iter().flatten() {
                if let Some(sha256) = image["sha256"].as_str() {
                    used.insert(sha256.to_owned());
                }
            }
        }
    }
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
    fn an_image_is_staged_checked_served_and_pruned() {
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

        // Kept while a card lists it, gone a day after none does.
        let later = SystemTime::now() + UNUSED_KEEP + Duration::from_secs(60);
        std::fs::create_dir_all(feeds.join("src/.herdr")).unwrap();
        std::fs::write(feeds.join("src/.herdr/a@b.json"), card.to_string()).unwrap();
        prune(&feeds, later);
        assert!(chunk(&feeds, &sha256, 0).is_ok());
        std::fs::remove_file(feeds.join("src/.herdr/a@b.json")).unwrap();
        prune(&feeds, SystemTime::now());
        assert!(
            chunk(&feeds, &sha256, 0).is_ok(),
            "a fresh image waits a day"
        );
        prune(&feeds, later);
        assert_eq!(chunk(&feeds, &sha256, 0).unwrap_err().code, "not_found");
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
