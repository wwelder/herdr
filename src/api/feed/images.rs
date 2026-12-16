//! Images on Feed cards, kept by the server with the question they belong to.
//!
//! `herdr feed ask --image PATH` uploads each image through Gram's upload staging
//! (`gram.upload_chunk`: owner-only, budgeted, swept when abandoned) and asks with
//! `feed.ask_images`, a method an older server refuses, so a card is never posted with
//! images its server cannot show. On the API thread, [`claim`] takes each staged upload,
//! checks that it is an image (by its bytes) of at most [`MAX_IMAGE_BYTES`], and moves it
//! into a new folder of its own under `.herdr-pending`. The ask then renames that folder to
//! the question's `<source>/.herdr/images/<id>/` ([`attach`]) in the same step that writes
//! the card, whose `images` herdr sets alone: `[{sha256, mime, size, name}]`.
//!
//! The app fetches the bytes with `feed.image {source, id, sha256}`, which opens nothing but
//! that folder's `<64 hex digits>` file, and checks them against the hash. No path a caller
//! wrote is opened, and no card makes anyone fetch from the web.
//!
//! The folder lives as long as any record of its question does: the card, the waiting
//! question, a kept answer, a receipt record or its snapshot, all named by the question's
//! id ([`has_record`]). The Feed ticker removes it once none is left ([`prune`]).

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{error, is_name, names, private_dir, STATE_DIR};
use crate::api::schema::{ErrorBody, FeedImageUpload};

/// Images on one card.
pub(crate) const MAX_IMAGES: usize = 4;
/// Bytes in one image.
pub(crate) const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// Bytes `feed.image` returns at a time.
const CHUNK_BYTES: u64 = 512 * 1024;
/// A question's folder is never removed younger than this: its card is written just after.
const ATTACH_GRACE: Duration = Duration::from_secs(10 * 60);
/// A pending folder an ask that died left behind is removed after this.
const PENDING_KEEP: Duration = Duration::from_secs(60 * 60);
/// How often the ticker looks for folders whose question is gone.
const PRUNE_EVERY: Duration = Duration::from_secs(10 * 60);
const PENDING_DIR: &str = ".herdr-pending";
const IMAGES_DIR: &str = "images";

/// An ask's images, checked and moved out of staging, waiting for the ask's id. Travels
/// with `feed.ask`/`feed.ask_wait` from the API thread, never over the wire.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct PendingImages {
    pub(crate) dir: PathBuf,
    pub(crate) entries: Vec<Value>,
}

impl PendingImages {
    /// Removes what an ask that did not happen took.
    pub(crate) fn discard(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// A file's name without its folder and control characters, at most 200 characters.
fn plain_name(name: &str) -> String {
    name.rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|char| !char.is_control())
        .take(200)
        .collect()
}

/// Takes the staged uploads `images` names into a new pending folder, each checked: a
/// regular file, an image by its bytes, at most [`MAX_IMAGE_BYTES`]. Runs on the API thread.
/// Nothing is left behind when one is refused.
pub(crate) fn claim(feeds: &Path, images: &[FeedImageUpload]) -> Result<PendingImages, ErrorBody> {
    claim_with(
        feeds,
        images,
        crate::persist::gram_files::staged_upload_path,
    )
}

fn claim_with(
    feeds: &Path,
    images: &[FeedImageUpload],
    staged: impl Fn(&str) -> Option<PathBuf>,
) -> Result<PendingImages, ErrorBody> {
    let invalid = |message: String| error("invalid_params", format!("images: {message}"));
    if images.is_empty() || images.len() > MAX_IMAGES {
        return Err(invalid(format!("between 1 and {MAX_IMAGES}")));
    }
    let failed = |err: std::io::Error| error("feed_write_failed", err.to_string());
    std::fs::create_dir_all(feeds).map_err(failed)?;
    let pending_root = feeds.join(PENDING_DIR);
    private_dir(&pending_root).map_err(failed)?;
    if !is_real_dir(&pending_root) {
        return Err(failed(std::io::Error::other(
            "the pending folder is not a directory",
        )));
    }
    let dir = pending_root.join(format!(
        "pending-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos())
    ));
    // Created new: never a folder someone else made.
    crate::platform::create_remote_private_dir(&dir).map_err(failed)?;
    let mut pending = PendingImages {
        dir,
        entries: Vec::new(),
    };
    let mut take = |image: &FeedImageUpload| -> Result<(), ErrorBody> {
        let shown = plain_name(&image.name);
        let _claim = crate::api::UploadClaim::acquire(&image.upload_id)
            .ok_or_else(|| error("upload_in_progress", "another writer owns this upload_id"))?;
        let missing = || invalid(format!("no staged upload {}", image.upload_id));
        let path = staged(&image.upload_id).ok_or_else(missing)?;
        let meta = std::fs::symlink_metadata(&path).map_err(|_| missing())?;
        if !meta.is_file() {
            return Err(missing());
        }
        let too_big = || {
            invalid(format!(
                "{shown} is larger than {} MiB",
                MAX_IMAGE_BYTES / 1024 / 1024
            ))
        };
        if meta.len() > MAX_IMAGE_BYTES {
            return Err(too_big());
        }
        let mut bytes = Vec::new();
        File::open(&path)
            .and_then(|file| file.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut bytes))
            .map_err(failed)?;
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(too_big());
        }
        let mime = sniff(&bytes).ok_or_else(|| {
            invalid(format!(
                "{shown} is not a PNG, JPEG, GIF, WebP or HEIC image"
            ))
        })?;
        let sha256 = hex(&Sha256::digest(&bytes));
        let target = pending.dir.join(&sha256);
        if target.exists() {
            // The same image twice: listed once.
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        // Staging and feeds are both under the config folder: one filesystem.
        std::fs::rename(&path, &target).map_err(failed)?;
        pending.entries.push(json!({
            "sha256": sha256, "mime": mime, "size": bytes.len(), "name": shown,
        }));
        Ok(())
    };
    if let Err(refused) = images.iter().try_for_each(&mut take) {
        pending.discard();
        return Err(refused);
    }
    Ok(pending)
}

/// Moves `pending` into the folder of question `id` in `source_dir`. The caller writes the
/// card next and removes the folder ([`detach`]) when that fails.
pub(crate) fn attach(source_dir: &Path, id: &str, pending: &PendingImages) -> std::io::Result<()> {
    let state = source_dir.join(STATE_DIR);
    private_dir(&state)?;
    let images = state.join(IMAGES_DIR);
    private_dir(&images)?;
    if !is_real_dir(&images) {
        return Err(std::io::Error::other(
            "the images folder is not a directory",
        ));
    }
    std::fs::rename(&pending.dir, images.join(id))
}

pub(crate) fn detach(source_dir: &Path, id: &str) {
    let _ = std::fs::remove_dir_all(source_dir.join(STATE_DIR).join(IMAGES_DIR).join(id));
}

/// One chunk of image `sha256` of question `id` of `source`: its type, whole size, and the
/// bytes from `offset`, at most [`CHUNK_BYTES`].
pub(crate) fn chunk(
    feeds: &Path,
    source: &str,
    id: &str,
    sha256: &str,
    offset: u64,
) -> Result<(&'static str, u64, Vec<u8>), ErrorBody> {
    if !is_name(source) || !is_name(id) || !is_sha256(sha256) {
        return Err(error(
            "invalid_params",
            "source and id must be plain names, sha256 64 lowercase hex digits",
        ));
    }
    let gone = || error("not_found", "no such image on this machine");
    // The source folder may be a link, as `feed.list` takes it; herdr's own are not.
    let state = feeds.join(source).join(STATE_DIR);
    let folder = state.join(IMAGES_DIR).join(id);
    if ![&state, &state.join(IMAGES_DIR), &folder]
        .iter()
        .all(|dir| is_real_dir(dir))
    {
        return Err(gone());
    }
    let path = folder.join(sha256);
    if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return Err(gone());
    }
    let mut file = File::open(&path).map_err(|_| gone())?;
    let size = file.metadata().map_err(|_| gone())?.len();
    let mut head = [0u8; 16];
    let read = file.read(&mut head).map_err(|_| gone())?;
    let mime = sniff(&head[..read]).ok_or_else(gone)?;
    if size > MAX_IMAGE_BYTES {
        return Err(gone());
    }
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

/// Removes each question's image folder once no record of the question is left, and the
/// pending folders asks that died left behind. Only folders herdr made, by their names.
pub(crate) fn prune(feeds: &Path, now: SystemTime) {
    let older = |path: &Path, keep: Duration| {
        std::fs::symlink_metadata(path)
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| now.duration_since(at).unwrap_or_default() > keep)
    };
    for source in names(feeds) {
        let source_dir = feeds.join(&source);
        let images = source_dir.join(STATE_DIR).join(IMAGES_DIR);
        if !is_real_dir(&source_dir.join(STATE_DIR)) || !is_real_dir(&images) {
            continue;
        }
        for id in names(&images) {
            let folder = images.join(&id);
            if is_name(&id)
                && is_real_dir(&folder)
                && older(&folder, ATTACH_GRACE)
                && !has_record(&source_dir, &id)
            {
                let _ = std::fs::remove_dir_all(folder);
            }
        }
    }
    let pending = feeds.join(PENDING_DIR);
    if !is_real_dir(&pending) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&pending) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let ours = entry.file_name().to_string_lossy().starts_with("pending-");
        if ours && is_real_dir(&path) && older(&path, PENDING_KEEP) {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Whether any record of question `id` is left in `source_dir`: its card, its waiting
/// question, a kept answer (`<answer>@<id>.json`), a receipt record or its snapshot. A
/// folder that cannot be read counts as holding one, so nothing is removed on a doubt.
fn has_record(source_dir: &Path, id: &str) -> bool {
    let card = format!("{id}.json");
    let kept = format!("@{id}.json");
    let snapshot = format!("@{id}");
    let state = source_dir.join(STATE_DIR);
    let store = super::receipts::store(source_dir);
    let any = |dir: &Path, matches: &dyn Fn(&str) -> bool| match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .into_iter()
            .any(|entry| entry.map_or(true, |entry| matches(&entry.file_name().to_string_lossy()))),
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    };
    [
        source_dir.join(&card),
        super::receipts::waiting_dir(source_dir).join(&card),
    ]
    .iter()
    .any(|path| std::fs::symlink_metadata(path).is_ok())
        || any(&state, &|name| name.ends_with(&kept))
        || any(&store, &|name| name.ends_with(&kept))
        || any(&store.join(super::receipts::CARDS), &|name| {
            name.ends_with(&snapshot)
        })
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

    fn upload(id: &str, name: &str) -> FeedImageUpload {
        FeedImageUpload {
            upload_id: id.into(),
            name: name.into(),
        }
    }

    /// Gram's staging, stood in by a folder of the test's.
    fn staging(root: &Path) -> impl Fn(&str) -> Option<PathBuf> + '_ {
        move |id| Some(root.join("staging").join(id))
    }

    fn stage(root: &Path, id: &str, bytes: &[u8]) {
        std::fs::create_dir_all(root.join("staging")).unwrap();
        std::fs::write(root.join("staging").join(id), bytes).unwrap();
    }

    #[test]
    fn an_image_is_claimed_attached_served_and_removed_with_its_question() {
        let root = temp_dir("flow");
        let feeds = root.join("feeds");
        stage(&root, "u1", PNG);
        stage(&root, "u2", PNG);
        let pending = claim_with(
            &feeds,
            &[upload("u1", "/tmp/shot.png"), upload("u2", "again.png")],
            staging(&root),
        )
        .unwrap();
        let sha256 = hex(&Sha256::digest(PNG));
        assert_eq!(
            pending.entries,
            vec![
                json!({"sha256": sha256, "mime": "image/png", "size": PNG.len(), "name": "shot.png"})
            ],
            "the same image twice is listed once, by its plain name"
        );
        assert!(!root.join("staging/u1").exists(), "staging is taken");

        let source = feeds.join("kg");
        std::fs::create_dir_all(&source).unwrap();
        attach(&source, "ask-1", &pending).unwrap();
        assert!(!pending.dir.exists());
        let (mime, size, bytes) = chunk(&feeds, "kg", "ask-1", &sha256, 0).unwrap();
        assert_eq!(
            (mime, size, bytes.as_slice()),
            ("image/png", PNG.len() as u64, PNG)
        );
        assert_eq!(
            chunk(&feeds, "kg", "ask-1", &sha256, 4).unwrap().2,
            &PNG[4..]
        );
        assert_eq!(
            chunk(&feeds, "kg", "../kg", &sha256, 0).unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            chunk(&feeds, "kg", "ask-2", &sha256, 0).unwrap_err().code,
            "not_found"
        );

        // Kept while any record of the question is: here a kept answer copy.
        let later = SystemTime::now() + ATTACH_GRACE + Duration::from_secs(60);
        std::fs::write(source.join(".herdr/1797-ab@ask-1.json"), "{}").unwrap();
        prune(&feeds, later);
        assert!(chunk(&feeds, "kg", "ask-1", &sha256, 0).is_ok());
        std::fs::remove_file(source.join(".herdr/1797-ab@ask-1.json")).unwrap();
        prune(&feeds, SystemTime::now());
        assert!(
            chunk(&feeds, "kg", "ask-1", &sha256, 0).is_ok(),
            "a new folder waits for its card"
        );
        prune(&feeds, later);
        assert_eq!(
            chunk(&feeds, "kg", "ask-1", &sha256, 0).unwrap_err().code,
            "not_found"
        );
    }

    #[test]
    fn an_ask_with_images_lists_them_and_a_plain_ask_cannot() {
        let root = temp_dir("ask");
        let feeds = root.join("feeds");
        let now = time::OffsetDateTime::now_utc();
        let card = json!({"title": "Which?", "actions": [{"id": "a", "label": "A"}],
                          "images": [{"sha256": "0".repeat(64)}]});
        stage(&root, "ask-u1", PNG);
        let pending = claim_with(&feeds, &[upload("ask-u1", "shot.png")], staging(&root)).unwrap();
        let sha256 = hex(&Sha256::digest(PNG));
        let id = super::super::ask_with_images(
            &feeds,
            "kg",
            card.clone(),
            None,
            now,
            false,
            Some(pending),
        )
        .unwrap();
        let written: Value =
            serde_json::from_slice(&std::fs::read(feeds.join(format!("kg/{id}.json"))).unwrap())
                .unwrap();
        assert_eq!(written["images"][0]["sha256"], sha256.as_str());
        assert_eq!(chunk(&feeds, "kg", &id, &sha256, 0).unwrap().2, PNG);

        // A caller's own `images` are dropped: only `feed.ask_images` lists any.
        let plain =
            super::super::ask_with_images(&feeds, "kg", card.clone(), None, now, false, None)
                .unwrap();
        let written: Value =
            serde_json::from_slice(&std::fs::read(feeds.join(format!("kg/{plain}.json"))).unwrap())
                .unwrap();
        assert!(written.get("images").is_none());

        // A refused ask takes its images away with it.
        stage(&root, "ask-u2", PNG);
        let pending = claim_with(&feeds, &[upload("ask-u2", "shot.png")], staging(&root)).unwrap();
        let dir = pending.dir.clone();
        assert!(super::super::ask_with_images(
            &feeds,
            "kg",
            json!({"title": ""}),
            None,
            now,
            false,
            Some(pending)
        )
        .is_err());
        assert!(!dir.exists());
    }

    #[test]
    fn every_record_of_a_question_keeps_its_images() {
        let source = temp_dir("records");
        assert!(!has_record(&source, "ask-1"));
        let store = super::super::receipts::store(&source);
        let records = [
            source.join("ask-1.json"),
            super::super::receipts::waiting_dir(&source).join("ask-1.json"),
            source.join(".herdr/1797-ab@ask-1.json"),
            store.join("1797-ab@ask-1.json"),
            store
                .join(super::super::receipts::CARDS)
                .join("1797-ab@ask-1"),
        ];
        for record in &records {
            std::fs::create_dir_all(record.parent().unwrap()).unwrap();
            if record.extension().is_some_and(|ext| ext == "json") {
                std::fs::write(record, "{}").unwrap();
            } else {
                std::fs::create_dir_all(record).unwrap();
            }
            assert!(has_record(&source, "ask-1"), "{}", record.display());
            assert!(!has_record(&source, "ask-12"), "another question's record");
            let _ = std::fs::remove_file(record);
            let _ = std::fs::remove_dir_all(record);
        }
        assert!(!has_record(&source, "ask-1"));
    }

    #[test]
    fn a_refused_image_leaves_nothing_behind() {
        let root = temp_dir("refuse");
        let feeds = root.join("feeds");
        stage(&root, "good", PNG);
        stage(&root, "text", b"<html>not an image</html>");
        let refused = claim_with(
            &feeds,
            &[upload("good", "a.png"), upload("text", "b.png")],
            staging(&root),
        )
        .unwrap_err();
        assert!(
            refused.message.contains("b.png is not a PNG"),
            "{}",
            refused.message
        );
        assert_eq!(names(&feeds.join(PENDING_DIR)), Vec::<String>::new());

        let mut big = PNG.to_vec();
        big.resize(MAX_IMAGE_BYTES as usize + 1, 0);
        stage(&root, "big", &big);
        assert!(
            claim_with(&feeds, &[upload("big", "big.png")], staging(&root))
                .unwrap_err()
                .message
                .contains("larger than")
        );
        assert!(claim_with(&feeds, &[upload("missing", "x.png")], staging(&root)).is_err());
        assert!(claim_with(&feeds, &[], staging(&root)).is_err());
        assert!(claim_with(
            &feeds,
            &vec![upload("good", "a"); MAX_IMAGES + 1],
            staging(&root)
        )
        .is_err());
    }

    #[test]
    fn only_herdrs_pending_folders_are_swept() {
        let feeds = temp_dir("pending");
        let root = feeds.join(PENDING_DIR);
        std::fs::create_dir_all(root.join("pending-1-2")).unwrap();
        std::fs::create_dir_all(root.join("mine")).unwrap();
        prune(
            &feeds,
            SystemTime::now() + PENDING_KEEP + Duration::from_secs(60),
        );
        let left: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["mine".to_owned()]);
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
