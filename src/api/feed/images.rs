//! Images on Feed cards, kept by the server with the question they belong to.
//!
//! `herdr feed ask --image PATH` uploads each image through Gram's upload staging
//! (`gram.upload_chunk`: owner-only, budgeted, swept when abandoned) and asks with
//! `feed.ask_images`, a method an older server refuses, so a card is never posted with
//! images its server cannot show. On the API thread, [`claim`] takes each staged upload,
//! checks that it is a whole PNG or JPEG of at most [`MAX_IMAGE_BYTES`] ([`whole_image`]:
//! decoded to its last row, and ending as such a file ends), and writes the
//! checked bytes into a new owner-only folder `.pending-<pid>-<nanos>` beside the question
//! folders, so the last step never crosses a volume. The ask then renames that folder to the
//! question's `<source>/.herdr/images/<id>/` ([`attach`]) in the same step that writes the
//! card, whose `images` herdr sets: `[{sha256, mime, size, name}]`. An ask without images is
//! written exactly as before.
//!
//! `feed.list` gives each card the images herdr holds for its question ([`held`],
//! `FeedCardInfo::images`); a card's own `images` field, or a copy of the card under another
//! id, names no image herdr holds and lists none.
//!
//! The app fetches the bytes with `feed.image {source, id, sha256}`, which opens nothing but
//! that folder's `<64 hex digits>` file and serves it only when it still hashes to that. No path a caller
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
use crate::api::schema::{ErrorBody, FeedCardImage, FeedCardInfo, FeedImageUpload};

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
const PENDING_PREFIX: &str = ".pending-";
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

/// The image type of `bytes`, PNG or JPEG, by their first bytes: the types herdr can decode.
pub(crate) fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else {
        None
    }
}

/// The type of `bytes` when they are a whole PNG or JPEG: they end as one ends (a PNG with
/// its `IEND` chunk, a JPEG with its end-of-image marker) and decode to the last row, within
/// Gram's thumbnail limits. A cut-off or damaged file is refused.
// ponytail: a full decode on the API thread, bounded by 5 MiB and 50 MP; a render permit
// if asks with images ever come in bursts.
fn whole_image(bytes: &[u8]) -> Option<&'static str> {
    let mime = sniff(bytes)?;
    let ends = match mime {
        "image/png" => bytes.ends_with(b"\0\0\0\0IEND\xaeB`\x82"),
        _ => bytes.ends_with(b"\xff\xd9"),
    };
    (ends && crate::gram_thumbnail::render(bytes, crate::gram_thumbnail::MIN_MAX_PX).is_ok())
        .then_some(mime)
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

pub(super) fn is_real_dir(path: &Path) -> bool {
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

/// Takes the staged uploads `images` names into a new pending folder of `source`, each
/// checked: a regular file, an image by its bytes, at most [`MAX_IMAGE_BYTES`]. Runs on the
/// API thread. Nothing is left behind when one is refused.
pub(crate) fn claim(
    feeds: &Path,
    source: &str,
    images: &[FeedImageUpload],
) -> Result<PendingImages, ErrorBody> {
    claim_with(
        feeds,
        source,
        images,
        crate::persist::gram_files::staged_upload_path,
    )
}

/// `<source_dir>/.herdr/images`, made owner-only, every folder of it a real one: a link
/// there would let an ask write where `feed.image` and pruning never look.
fn images_dir(source_dir: &Path) -> std::io::Result<PathBuf> {
    let state = source_dir.join(STATE_DIR);
    let images = state.join(IMAGES_DIR);
    for dir in [&state, &images] {
        private_dir(dir)?;
        if !is_real_dir(dir) {
            return Err(std::io::Error::other(format!(
                "{} is not a directory",
                dir.display()
            )));
        }
    }
    Ok(images)
}

pub(super) fn claim_with(
    feeds: &Path,
    source: &str,
    images: &[FeedImageUpload],
    staged: impl Fn(&str) -> Option<PathBuf>,
) -> Result<PendingImages, ErrorBody> {
    let invalid = |message: String| error("invalid_params", format!("images: {message}"));
    if !is_name(source) {
        return Err(error("invalid_params", "source must be a plain file name"));
    }
    if images.is_empty() || images.len() > MAX_IMAGES {
        return Err(invalid(format!("between 1 and {MAX_IMAGES}")));
    }
    let failed = |err: std::io::Error| error("feed_write_failed", err.to_string());
    let source_dir = feeds.join(source);
    std::fs::create_dir_all(&source_dir).map_err(failed)?;
    let dir = images_dir(&source_dir).map_err(failed)?.join(format!(
        "{PENDING_PREFIX}{}-{}",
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
        let mime = whole_image(&bytes)
            .ok_or_else(|| invalid(format!("{shown} is not a whole PNG or JPEG image")))?;
        let sha256 = hex(&Sha256::digest(&bytes));
        let target = pending.dir.join(&sha256);
        // The same image twice is listed once. Otherwise the bytes just checked are written
        // to a new owner-only file: nothing of the staged file (its mode, its volume) carries
        // over, and what is stored is what was checked.
        if !target.exists() {
            let mut file = crate::platform::create_private_file(&target).map_err(failed)?;
            std::io::Write::write_all(&mut file, &bytes).map_err(failed)?;
            pending.entries.push(json!({
                "sha256": sha256, "mime": mime, "size": bytes.len(), "name": shown,
            }));
        }
        let _ = std::fs::remove_file(&path);
        Ok(())
    };
    if let Err(refused) = images.iter().try_for_each(&mut take) {
        pending.discard();
        return Err(refused);
    }
    Ok(pending)
}

/// Moves `pending` into the folder of question `id` in `source_dir`, beside it in the same
/// folder. The caller writes the card next and removes the folder ([`detach`]) when that
/// fails.
pub(crate) fn attach(source_dir: &Path, id: &str, pending: &PendingImages) -> std::io::Result<()> {
    let images = images_dir(source_dir)?;
    if pending.dir.parent() != Some(images.as_path()) {
        return Err(std::io::Error::other(
            "the images were taken for another source",
        ));
    }
    std::fs::rename(&pending.dir, images.join(id))
}

/// Moves `pending` to `target`, a new folder in the same `.herdr` of `source_dir` (an owner
/// message's, [`super::messages`]). `target` must not exist yet.
pub(super) fn attach_to(
    source_dir: &Path,
    pending: &PendingImages,
    target: &Path,
) -> std::io::Result<()> {
    let images = images_dir(source_dir)?;
    if pending.dir.parent() != Some(images.as_path()) {
        return Err(std::io::Error::other(
            "the images were taken for another source",
        ));
    }
    if std::fs::symlink_metadata(target).is_ok() {
        return Err(std::io::Error::other("the message's folder already exists"));
    }
    std::fs::rename(&pending.dir, target)
}

pub(crate) fn detach(source_dir: &Path, id: &str) {
    let _ = std::fs::remove_dir_all(source_dir.join(STATE_DIR).join(IMAGES_DIR).join(id));
}

/// One chunk of image `sha256` of question `id` of `source`, or of the owner's message
/// `message` about it: its type, whole size, and the bytes from `offset`, at most
/// [`CHUNK_BYTES`].
pub(crate) fn chunk(
    feeds: &Path,
    source: &str,
    id: &str,
    message: Option<&str>,
    sha256: &str,
    offset: u64,
) -> Result<(&'static str, u64, Vec<u8>), ErrorBody> {
    if !is_name(source)
        || !is_name(id)
        || !is_sha256(sha256)
        || message.is_some_and(|message| !super::messages::is_token(message))
    {
        return Err(error(
            "invalid_params",
            "source and id must be plain names, message a message token, sha256 64 lowercase hex digits",
        ));
    }
    let gone = || error("not_found", "no such image on this machine");
    // The source folder may be a link, as `feed.list` takes it; herdr's own are not.
    let state = feeds.join(source).join(STATE_DIR);
    let (store, folder) = match message {
        None => (state.join(IMAGES_DIR), state.join(IMAGES_DIR).join(id)),
        Some(message) => (
            super::messages::store(&feeds.join(source)),
            super::messages::image_folder(&feeds.join(source), source, id, message, sha256)
                .ok_or_else(gone)?,
        ),
    };
    if ![&state, &store, &folder].iter().all(|dir| is_real_dir(dir)) {
        return Err(gone());
    }
    let path = folder.join(sha256);
    if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return Err(gone());
    }
    if std::fs::symlink_metadata(&path).map_or(true, |meta| meta.len() > MAX_IMAGE_BYTES) {
        return Err(gone());
    }
    // Served only while it is still the image the card lists.
    let mut bytes = Vec::new();
    File::open(&path)
        .and_then(|file| file.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| gone())?;
    if hex(&Sha256::digest(&bytes)) != sha256 {
        return Err(gone());
    }
    let mime = sniff(&bytes).ok_or_else(gone)?;
    let size = bytes.len() as u64;
    if offset > size {
        return Err(error("invalid_params", "offset exceeds the image's size"));
    }
    let start = offset as usize;
    let end = (start + CHUNK_BYTES as usize).min(bytes.len());
    Ok((mime, size, bytes[start..end].to_vec()))
}

/// The images herdr holds for `card`'s question, for [`FeedCardInfo::images`], read from
/// herdr's folder for the question alone: the hash is the file's name, the size the file's,
/// the type its first bytes'. The card's `images` gives only each one's shown name and order.
/// The folder counts only while the card is still the question herdr wrote: herdr mints an
/// ask's id as its `receipt_generation`, and a card asked again under the same id has
/// another. A kept answer's id is `<question>/<answer>`. So a card's own `images` field, a
/// copied card, or a card asked again lists none. The bytes are checked when they are
/// served ([`chunk`]).
pub(crate) fn held(feeds: &Path, card: &FeedCardInfo) -> Vec<FeedCardImage> {
    let id = match &card.question {
        Some(question) => question.id.as_str(),
        None => card.id.split('/').next().unwrap_or_default(),
    };
    let Some(text) = card
        .card
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
    else {
        return Vec::new();
    };
    if !is_name(&card.source)
        || !is_name(id)
        || text.get("receipt_generation").and_then(Value::as_str) != Some(id)
    {
        return Vec::new();
    }
    let state = feeds.join(&card.source).join(STATE_DIR);
    let folder = state.join(IMAGES_DIR).join(id);
    if ![&state, &state.join(IMAGES_DIR), &folder]
        .iter()
        .all(|dir| is_real_dir(dir))
    {
        return Vec::new();
    }
    // Shown names and order, from the card: display only.
    let listed: Vec<(String, String)> = text
        .get("images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some((
                entry.get("sha256")?.as_str()?.to_owned(),
                plain_name(entry.get("name")?.as_str()?),
            ))
        })
        .collect();
    let Ok(files) = std::fs::read_dir(&folder) else {
        return Vec::new();
    };
    let mut held: Vec<FeedCardImage> = files
        .flatten()
        .filter_map(|file| {
            let sha256 = file
                .file_name()
                .to_str()
                .filter(|name| is_sha256(name))?
                .to_owned();
            let meta = std::fs::symlink_metadata(file.path()).ok()?;
            if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMAGE_BYTES {
                return None;
            }
            let mut head = Vec::new();
            File::open(file.path())
                .ok()?
                .take(8)
                .read_to_end(&mut head)
                .ok()?;
            let mime = sniff(&head)?;
            let name = listed
                .iter()
                .find(|(listed, _)| *listed == sha256)
                .map_or_else(|| "image".to_owned(), |(_, name)| name.clone());
            Some(FeedCardImage {
                sha256,
                mime: mime.into(),
                size: meta.len(),
                name,
            })
        })
        .collect();
    held.sort_by_key(|image| {
        let at = listed
            .iter()
            .position(|(sha256, _)| *sha256 == image.sha256);
        (at.unwrap_or(usize::MAX), image.sha256.clone())
    });
    held.truncate(MAX_IMAGES);
    held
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
/// pending folders asks that died left behind. Only the names herdr gives (`ask-…` and
/// `.pending-<pid>-<nanos>`), in herdr's own real folders.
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
        let Ok(entries) = std::fs::read_dir(&images) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let folder = entry.path();
            if !is_real_dir(&folder) {
                continue;
            }
            let remove = if is_pending_name(&name) {
                older(&folder, PENDING_KEEP)
            } else {
                is_question_name(&name)
                    && older(&folder, ATTACH_GRACE)
                    && !has_record(&source_dir, &name)
            };
            if remove {
                let _ = std::fs::remove_dir_all(folder);
            }
        }
    }
}

/// An id `feed.ask` mints: `ask-` and the rest of a plain name.
fn is_question_name(name: &str) -> bool {
    name.starts_with("ask-") && is_name(name)
}

/// `.pending-<pid>-<nanos>`, as [`claim`] names a pending folder.
fn is_pending_name(name: &str) -> bool {
    name.strip_prefix(PENDING_PREFIX)
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(pid, nanos)| {
            [pid, nanos]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        })
}

/// Whether any record of question `id` is left in `source_dir`: its card, its waiting
/// question, a kept answer (`<answer>@<id>.json`), a receipt record or its snapshot. A
/// folder that cannot be read counts as holding one, so nothing is removed on a doubt.
pub(super) fn has_record(source_dir: &Path, id: &str) -> bool {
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
    // Only "not there" is no record: any other error keeps the images.
    .any(|path| {
        std::fs::symlink_metadata(path)
            .map_or_else(|err| err.kind() != std::io::ErrorKind::NotFound, |_| true)
    }) || any(&state, &|name| name.ends_with(&kept))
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

    /// A whole 2x2 PNG.
    const PNG: &[u8] = b"\x89PNG\x0d\x0a\x1a\x0a\x00\x00\x00\x0dIHDR\x00\x00\x00\x02\x00\x00\x00\x02\x08\x02\x00\x00\x00\xfd\xd4\x9as\x00\x00\x00\x11IDATx\xdac\xf8\xcf\xc0\x00D\x0c`\xf2?\x00\x1b\xf2\x03\xfd\x8e\x08\xd4\xaf\x00\x00\x00\x00IEND\xaeB`\x82";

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
            "kg",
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
        assert_eq!(
            pending.dir.parent(),
            Some(feeds.join("kg/.herdr/images").as_path())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                (mode(&pending.dir), mode(&pending.dir.join(&sha256))),
                (0o700, 0o600)
            );
        }

        let source = feeds.join("kg");
        attach(&source, "ask-1", &pending).unwrap();
        assert!(!pending.dir.exists());
        let (mime, size, bytes) = chunk(&feeds, "kg", "ask-1", None, &sha256, 0).unwrap();
        assert_eq!(
            (mime, size, bytes.as_slice()),
            ("image/png", PNG.len() as u64, PNG)
        );
        assert_eq!(
            chunk(&feeds, "kg", "ask-1", None, &sha256, 4).unwrap().2,
            &PNG[4..]
        );
        assert_eq!(
            chunk(&feeds, "kg", "../kg", None, &sha256, 0)
                .unwrap_err()
                .code,
            "invalid_params"
        );
        assert_eq!(
            chunk(&feeds, "kg", "ask-2", None, &sha256, 0)
                .unwrap_err()
                .code,
            "not_found"
        );

        // Kept while any record of the question is: here a kept answer copy.
        let later = SystemTime::now() + ATTACH_GRACE + Duration::from_secs(60);
        std::fs::write(source.join(".herdr/1797-ab@ask-1.json"), "{}").unwrap();
        std::fs::create_dir_all(source.join(".herdr/images/thumbnails")).unwrap();
        prune(&feeds, later);
        assert!(chunk(&feeds, "kg", "ask-1", None, &sha256, 0).is_ok());
        std::fs::remove_file(source.join(".herdr/1797-ab@ask-1.json")).unwrap();
        prune(&feeds, SystemTime::now());
        assert!(
            chunk(&feeds, "kg", "ask-1", None, &sha256, 0).is_ok(),
            "a new folder waits for its card"
        );
        prune(&feeds, later);
        assert_eq!(
            chunk(&feeds, "kg", "ask-1", None, &sha256, 0)
                .unwrap_err()
                .code,
            "not_found"
        );
        assert!(
            source.join(".herdr/images/thumbnails").exists(),
            "not a name herdr gives"
        );
    }

    #[test]
    fn an_image_changed_after_its_ask_is_not_served() {
        let root = temp_dir("changed");
        let feeds = root.join("feeds");
        stage(&root, "c1", PNG);
        let pending = claim_with(&feeds, "kg", &[upload("c1", "a.png")], staging(&root)).unwrap();
        attach(&feeds.join("kg"), "ask-1", &pending).unwrap();
        let sha256 = hex(&Sha256::digest(PNG));
        let mut other = PNG.to_vec();
        other.push(1);
        std::fs::write(feeds.join("kg/.herdr/images/ask-1").join(&sha256), other).unwrap();
        assert_eq!(
            chunk(&feeds, "kg", "ask-1", None, &sha256, 0)
                .unwrap_err()
                .code,
            "not_found"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_state_folder_is_refused_before_anything_is_written() {
        let root = temp_dir("linked");
        let feeds = root.join("feeds");
        std::fs::create_dir_all(feeds.join("kg")).unwrap();
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), feeds.join("kg/.herdr")).unwrap();
        stage(&root, "l1", PNG);
        assert!(claim_with(&feeds, "kg", &[upload("l1", "a.png")], staging(&root)).is_err());
        assert!(std::fs::read_dir(root.join("elsewhere"))
            .unwrap()
            .next()
            .is_none());
    }

    #[test]
    fn the_listing_names_only_images_herdr_holds_for_the_question() {
        let root = temp_dir("held");
        let feeds = root.join("feeds");
        let now = time::OffsetDateTime::now_utc();
        let card = json!({"title": "Which?", "actions": [{"id": "a", "label": "A"}]});
        let sha256 = hex(&Sha256::digest(PNG));
        stage(&root, "held-u1", PNG);
        let pending = claim_with(
            &feeds,
            "kg",
            &[upload("held-u1", "shot.png")],
            staging(&root),
        )
        .unwrap();
        let asked = super::super::ask_with_images(
            &feeds,
            "kg",
            card.clone(),
            None,
            now,
            false,
            Some(pending),
        )
        .unwrap();
        // A plain ask whose card brings a well-formed `images` field of its own.
        let mut own = card.clone();
        own["images"] =
            json!([{"sha256": sha256, "mime": "image/png", "size": 10, "name": "own.png"}]);
        let plain =
            super::super::ask_with_images(&feeds, "kg", own, None, now, false, None).unwrap();
        // A publisher's copy of the asked card under another id, written straight to disk.
        let copied = std::fs::read(feeds.join(format!("kg/{asked}.json"))).unwrap();
        std::fs::write(feeds.join("kg/copied.json"), copied).unwrap();

        let listed = super::super::list(&feeds, now);
        let images = |id: &str| {
            let card = listed.iter().find(|card| card.id == id).expect("listed");
            card.images
                .iter()
                .map(|image| image.sha256.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(images(&asked), vec![sha256.clone()]);
        assert_eq!(
            listed.iter().find(|card| card.id == asked).unwrap().images[0].name,
            "shot.png"
        );
        assert!(
            images(&plain).is_empty(),
            "a card's own field is not herdr's"
        );
        assert!(
            images("copied").is_empty(),
            "a copy has no folder of its own"
        );
        // What is listed is the file's, not what the card says of it.
        let path = feeds.join(format!("kg/{asked}.json"));
        let mut written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        written["images"][0]["size"] = json!(1);
        written["images"][0]["mime"] = json!("image/jpeg");
        std::fs::write(&path, serde_json::to_vec(&written).unwrap()).unwrap();
        let listed = super::super::list(&feeds, now);
        let image = &listed.iter().find(|card| card.id == asked).unwrap().images[0];
        assert_eq!(
            (image.mime.as_str(), image.size),
            ("image/png", PNG.len() as u64)
        );
        // A kept answer (`<question>/<answer>`) still lists its question's images.
        let kept = FeedCardInfo {
            source: "kg".into(),
            id: format!("{asked}/1111-aa"),
            card: Some(serde_json::to_string(&written).unwrap()),
            ..Default::default()
        };
        assert_eq!(held(&feeds, &kept).len(), 1);
        // The card asked again under the same id is another question: none of the old images.
        written["receipt_generation"] = json!("ask-again");
        std::fs::write(&path, serde_json::to_vec(&written).unwrap()).unwrap();
        let listed = super::super::list(&feeds, now);
        assert!(listed
            .iter()
            .find(|card| card.id == asked)
            .unwrap()
            .images
            .is_empty());
        // An image whose file is gone is no longer listed.
        std::fs::remove_file(feeds.join("kg/.herdr/images").join(&asked).join(&sha256)).unwrap();
        assert!(held(&feeds, &kept).is_empty());
        // Always sent, so a client can tell this server from an older one.
        assert_eq!(
            serde_json::to_value(FeedCardInfo::default()).unwrap()["images"],
            json!([])
        );
    }

    #[test]
    fn an_ask_with_images_lists_them_and_a_card_cannot_bring_its_own() {
        let root = temp_dir("ask");
        let feeds = root.join("feeds");
        let now = time::OffsetDateTime::now_utc();
        let card = json!({"title": "Which?", "actions": [{"id": "a", "label": "A"}]});
        stage(&root, "ask-u1", PNG);
        let pending = claim_with(
            &feeds,
            "kg",
            &[upload("ask-u1", "shot.png")],
            staging(&root),
        )
        .unwrap();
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
        assert_eq!(chunk(&feeds, "kg", &id, None, &sha256, 0).unwrap().2, PNG);

        // An ask without images is written as it always was, `images` field and all; with
        // images, herdr's list takes the place of the card's.
        let mut own = card.clone();
        own["images"] = json!([{"sha256": "0".repeat(64)}, "anything"]);
        let plain =
            super::super::ask_with_images(&feeds, "kg", own.clone(), None, now, false, None)
                .unwrap();
        let written: Value =
            serde_json::from_slice(&std::fs::read(feeds.join(format!("kg/{plain}.json"))).unwrap())
                .unwrap();
        assert_eq!(written["images"], own["images"]);
        assert!(!feeds.join("kg/.herdr/images").join(&plain).exists());
        stage(&root, "ask-u3", PNG);
        let pending = claim_with(
            &feeds,
            "kg",
            &[upload("ask-u3", "shot.png")],
            staging(&root),
        )
        .unwrap();
        let replaced =
            super::super::ask_with_images(&feeds, "kg", own, None, now, false, Some(pending))
                .unwrap();
        let written: Value = serde_json::from_slice(
            &std::fs::read(feeds.join(format!("kg/{replaced}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(written["images"].as_array().map(Vec::len), Some(1));
        assert_eq!(written["images"][0]["sha256"], sha256.as_str());

        // A refused ask takes its images away with it.
        stage(&root, "ask-u2", PNG);
        let pending = claim_with(
            &feeds,
            "kg",
            &[upload("ask-u2", "shot.png")],
            staging(&root),
        )
        .unwrap();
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
        stage(&root, "cut", &PNG[..PNG.len() - 12]);
        let refused = claim_with(
            &feeds,
            "kg",
            &[upload("good", "a.png"), upload("text", "b.png")],
            staging(&root),
        )
        .unwrap_err();
        assert!(
            refused.message.contains("b.png is not a whole PNG or JPEG"),
            "{}",
            refused.message
        );
        let images = feeds.join("kg/.herdr/images");
        assert!(std::fs::read_dir(&images).unwrap().next().is_none());
        stage(&root, "good", PNG);
        assert!(claim_with(
            &feeds,
            "kg",
            &[upload("good", "a.png"), upload("cut", "c.png")],
            staging(&root)
        )
        .unwrap_err()
        .message
        .contains("c.png is not a whole"));
        assert!(std::fs::read_dir(&images).unwrap().next().is_none());

        let mut big = PNG.to_vec();
        big.resize(MAX_IMAGE_BYTES as usize + 1, 0);
        stage(&root, "big", &big);
        assert!(
            claim_with(&feeds, "kg", &[upload("big", "big.png")], staging(&root))
                .unwrap_err()
                .message
                .contains("larger than")
        );
        assert!(claim_with(&feeds, "kg", &[upload("missing", "x.png")], staging(&root)).is_err());
        assert!(claim_with(&feeds, "kg", &[], staging(&root)).is_err());
        assert!(claim_with(&feeds, "../x", &[upload("good", "a")], staging(&root)).is_err());
        assert!(claim_with(
            &feeds,
            "kg",
            &vec![upload("good", "a"); MAX_IMAGES + 1],
            staging(&root)
        )
        .is_err());
    }

    #[test]
    fn only_herdrs_pending_folders_are_swept() {
        let feeds = temp_dir("pending");
        let images = feeds.join("kg/.herdr/images");
        for name in [".pending-1-2", ".pending-export", "mine"] {
            std::fs::create_dir_all(images.join(name)).unwrap();
        }
        prune(
            &feeds,
            SystemTime::now() + PENDING_KEEP + Duration::from_secs(60),
        );
        let mut left: Vec<String> = std::fs::read_dir(&images)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, vec![".pending-export".to_owned(), "mine".to_owned()]);
    }

    #[test]
    fn only_a_whole_png_or_jpeg_is_taken() {
        assert_eq!(whole_image(PNG), Some("image/png"));
        let jpeg = crate::gram_thumbnail::tests::jpeg_of(8, 8);
        assert_eq!(whole_image(&jpeg), Some("image/jpeg"));
        // Cut off anywhere, or its pixel data damaged: refused.
        for cut in [PNG.len() - 1, PNG.len() - 12, PNG.len() / 2] {
            assert_eq!(whole_image(&PNG[..cut]), None, "PNG cut at {cut}");
        }
        for cut in [jpeg.len() - 1, jpeg.len() / 2] {
            assert_eq!(whole_image(&jpeg[..cut]), None, "JPEG cut at {cut}");
        }
        let idat = PNG.windows(4).position(|w| w == b"IDAT").unwrap();
        let mut damaged = PNG.to_vec();
        damaged[idat + 6] ^= 0xff;
        assert_eq!(whole_image(&damaged), None, "damaged pixel data");
        let mut header_only = PNG[..idat - 4].to_vec();
        header_only.extend_from_slice(&PNG[PNG.len() - 12..]);
        assert_eq!(whole_image(&header_only), None, "no pixel data");
        for other in [
            &b"GIF89a..."[..],
            b"RIFF\0\0\0\0WEBPVP8 ",
            b"\0\0\0\x18ftypheic\0\0",
            b"%PDF-1.7",
        ] {
            assert_eq!(whole_image(other), None);
        }
    }
}
