//! The owner's images: those the owner sends with an answer (`feed.act`), a message
//! (`feed.discuss`) or a request (`feed.create`).
//!
//! Like everything else the owner writes, they live in herdr's own state folder, never in a
//! source's, and never in Gram's staging:
//!
//! - **Staging** ([`super::uploads_dir`]): a client uploads each image in chunks with
//!   `feed.upload_chunk`, as it does with `gram.upload_chunk`. `offset` is the size staged so
//!   far, `offset: 0` starts the upload again, and a chunk resent exactly as it was committed is
//!   taken once ([`append`]). One upload is at most [`MAX_IMAGE_BYTES`], one chunk at most
//!   [`CHUNK_MAX_BYTES`], and all of them together at most [`STAGED_MAX_BYTES`]. One left
//!   for [`STAGED_KEEP`] goes on the tick, and `feed.upload_discard` takes one away now. The
//!   store has one lock, taken as the message store's is ([`lock_of`]): an append or a discard
//!   holds it alone; an action that takes uploads shares it.
//! - **Taking them** ([`claim`]): an action checks each upload it names (a regular file of the
//!   owner's, a whole PNG or JPEG of at most [`MAX_IMAGE_BYTES`]) and copies the checked bytes,
//!   named by their SHA-256, into a new pending folder of the image store
//!   ([`super::owner_images_dir`]), with a note of what they are for (`.of.json`). The uploads
//!   stay staged, so an action refused (a card changed since it was shown, say) can be sent
//!   again as it was.
//! - **Keeping them** ([`Claimed::attach`]): once the action has its token (the answer's, the
//!   message's or the request's), the pending folder becomes `<store>/<token>`, before the
//!   record that names the images is written, so no record names images that aren't there.
//!   When the record can't be written, the folder goes ([`detach`]). Once the action is done,
//!   the uploads it took go too ([`Claimed::consume`]), each only while it is still what was
//!   taken.
//! - **Serving them** ([`chunk`]): `feed.image` with `token` serves `<store>/<token>/<sha256>`
//!   only for the source and card its note names, and only while it still hashes to its name.
//!
//! A token's images are kept as long as a record names the token ([`named`]): an answer's
//! receipt record or wake copy, herdr's kept copy of an answered card, a reply file whose
//! `answer` it is, a message's or a request's record. However long that is (an answer still
//! waiting for its receipt is kept until it is done), and no longer (a message or request
//! past its store's limits takes its images with it). The tick removes them once no record
//! names them, after [`ATTACH_GRACE`] for the record to be written, and a pending folder an
//! action that died left once it is [`STAGED_KEEP`] old.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use super::images::{hex, is_sha256, plain_name, whole_image, MAX_IMAGES, MAX_IMAGE_BYTES};
use super::messages::{is_token, lock_by, lock_of, own_store, LOCK, LOCK_WAIT};
use super::{error, is_name};
use crate::api::schema::{ErrorBody, FeedCardImage, FeedImageUpload};

/// The most bytes of one chunk.
pub(super) const CHUNK_MAX_BYTES: usize = 512 * 1024;
/// The most bytes staged in all.
const STAGED_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// An upload left this long is removed, and so is a pending folder.
const STAGED_KEEP: Duration = Duration::from_secs(60 * 60);
/// The bytes `feed.image` serves at a time.
const SERVE_BYTES: usize = 512 * 1024;
/// How long a token's images wait for the record that names them, written right after them.
const ATTACH_GRACE: Duration = Duration::from_secs(10 * 60);
const PENDING_PREFIX: &str = ".pending-";
/// In a token's folder: what its images are for.
const NOTE: &str = ".of.json";
const UPLOADS_GONE: &str = "the upload store is gone";
const IMAGES_GONE: &str = "the image store is gone";

/// What a token's images are for: the card (or, for a request, the request) they go with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Of {
    /// `answer`, `message` or `request`.
    pub(super) kind: String,
    pub(super) source: String,
    /// The card's id; a request's own token.
    pub(super) id: String,
}

/// An upload's id, as a client names it: a plain name of at most 128 bytes,
/// `[A-Za-z0-9._-]`, never starting with a dot.
fn is_upload_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

fn invalid(message: impl Into<String>) -> ErrorBody {
    error("invalid_params", message)
}

/// An upload's size, time and version, as it was taken: one changed since is not removed.
type Stamp = (u64, Option<SystemTime>, (u64, i64, i64));

fn stamp_of(meta: &std::fs::Metadata) -> Stamp {
    (
        meta.len(),
        meta.modified().ok(),
        crate::platform::file_version(meta),
    )
}

/// The upload `id` in `store`, opened to read: none when there is none; an error for one that
/// is not a regular file of the owner's.
fn open_upload(store: &Path, id: &str) -> std::io::Result<Option<File>> {
    match crate::platform::open_own_file(&store.join(id), false) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// The bytes staged in all in `store`, its uploads' sizes.
fn staged_bytes(store: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    for item in std::fs::read_dir(store)? {
        let item = item?;
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if is_upload_id(&name) {
            let meta = std::fs::symlink_metadata(item.path())?;
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

/// `feed.upload_chunk`: adds `bytes` to upload `id` in `store` at `offset`, the size staged so
/// far (`0` starts it again). Returns the size staged now. A chunk resent exactly as it was
/// committed is taken once.
pub(super) fn append(store: &Path, id: &str, offset: u64, bytes: &[u8]) -> Result<u64, ErrorBody> {
    if !is_upload_id(id) {
        return Err(invalid(
            "upload_id must be a plain name of [A-Za-z0-9._-], at most 128 bytes",
        ));
    }
    if bytes.len() > CHUNK_MAX_BYTES {
        return Err(invalid(format!(
            "a chunk is at most {} KiB",
            CHUNK_MAX_BYTES / 1024
        )));
    }
    own_store(store, UPLOADS_GONE).map_err(write_failed)?;
    let lock = lock_of(store, true).map_err(write_failed)?;
    lock_by(Instant::now() + LOCK_WAIT, || lock.try_lock()).map_err(write_failed)?;
    let path = store.join(id);
    let staged = open_upload(store, id).map_err(write_failed)?;
    let current = match &staged {
        Some(file) => file.metadata().map_err(write_failed)?.len(),
        None => 0,
    };
    let end = offset.saturating_add(bytes.len() as u64);
    // An acknowledgement lost on the way may make a client send a committed chunk again:
    // the same bytes again are taken once, never added twice.
    if let Some(mut file) = staged.filter(|_| !bytes.is_empty() && current >= end) {
        let mut was = vec![0u8; bytes.len()];
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(&mut was))
            .map_err(write_failed)?;
        if was == bytes {
            return Ok(current);
        }
    }
    if offset != 0 && offset != current {
        return Err(invalid(format!(
            "offset {offset} is not the {current} bytes staged; send it again from offset 0"
        )));
    }
    if end > MAX_IMAGE_BYTES {
        return Err(invalid(format!(
            "an image is at most {} MiB",
            MAX_IMAGE_BYTES / 1024 / 1024
        )));
    }
    let others = staged_bytes(store)
        .map_err(write_failed)?
        .saturating_sub(current);
    if others.saturating_add(end) > STAGED_MAX_BYTES {
        return Err(error(
            "feed_write_failed",
            "the upload store is full; send it again once others are taken",
        ));
    }
    let written = if offset == 0 {
        // Started again: a new file, never one written through.
        match std::fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
            _ => crate::platform::create_private_file(&path),
        }
        .and_then(|mut file| file.write_all(bytes))
    } else {
        crate::platform::open_own_file(&path, true).and_then(|mut file| {
            file.seek(SeekFrom::Start(current))?;
            file.write_all(bytes)
        })
    };
    written.map_err(write_failed)?;
    Ok(end)
}

/// `feed.upload_discard`: removes upload `id` from `store` now. Whether there was one.
pub(super) fn discard(store: &Path, id: &str) -> Result<bool, ErrorBody> {
    if !is_upload_id(id) {
        return Err(invalid(
            "upload_id must be a plain name of [A-Za-z0-9._-], at most 128 bytes",
        ));
    }
    if !crate::platform::own_folder(store).map_err(write_failed)? {
        return Ok(false);
    }
    let lock = lock_of(store, true).map_err(write_failed)?;
    lock_by(Instant::now() + LOCK_WAIT, || lock.try_lock()).map_err(write_failed)?;
    if open_upload(store, id).map_err(write_failed)?.is_none() {
        return Ok(false);
    }
    std::fs::remove_file(store.join(id)).map_err(write_failed)?;
    Ok(true)
}

/// Whether `images` are as herdr lists the owner's images in a record: at most
/// [`MAX_IMAGES`], each named by a SHA-256, a PNG or a JPEG of at most [`MAX_IMAGE_BYTES`],
/// each once.
pub(super) fn are_images(images: &[FeedCardImage]) -> bool {
    images.len() <= MAX_IMAGES
        && images.iter().enumerate().all(|(n, image)| {
            is_sha256(&image.sha256)
                && matches!(image.mime.as_str(), "image/png" | "image/jpeg")
                && image.size <= MAX_IMAGE_BYTES
                && images[..n].iter().all(|other| other.sha256 != image.sha256)
        })
}

/// The images an action took, in a pending folder of the image store until it is kept.
#[derive(Debug)]
pub(crate) struct Claimed {
    dir: PathBuf,
    store: PathBuf,
    /// The images, as a record lists them.
    pub(super) images: Vec<FeedCardImage>,
    /// Each upload taken and what it was then.
    taken: Vec<(String, Stamp)>,
}

/// Takes the uploads `images` names from `uploads` for `of`: each checked and copied into a
/// new pending folder of the image store `kept`, the uploads left as they are. None for no
/// images. Nothing is left behind when one is refused.
pub(super) fn claim(
    uploads: &Path,
    kept: &Path,
    of: &Of,
    images: Option<&[FeedImageUpload]>,
) -> Result<Option<Claimed>, ErrorBody> {
    let Some(images) = images.filter(|images| !images.is_empty()) else {
        return Ok(None);
    };
    if images.len() > MAX_IMAGES {
        return Err(invalid(format!("images: at most {MAX_IMAGES}")));
    }
    if let Some(bad) = images.iter().find(|image| !is_upload_id(&image.upload_id)) {
        return Err(invalid(format!("images: no upload {}", bad.upload_id)));
    }
    let missing = |id: &str| invalid(format!("images: no upload {id}"));
    if !crate::platform::own_folder(uploads).map_err(write_failed)? {
        return Err(missing(&images[0].upload_id));
    }
    let lock = lock_of(uploads, false).map_err(write_failed)?;
    lock_by(Instant::now() + LOCK_WAIT, || lock.try_lock_shared()).map_err(write_failed)?;
    own_store(kept, IMAGES_GONE).map_err(write_failed)?;
    let dir = kept.join(format!(
        "{PENDING_PREFIX}{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos())
    ));
    // Created new: never a folder someone else made.
    crate::platform::create_remote_private_dir(&dir).map_err(write_failed)?;
    let mut claimed = Claimed {
        dir,
        store: kept.to_path_buf(),
        images: Vec::new(),
        taken: Vec::new(),
    };
    let mut take = |image: &FeedImageUpload| -> Result<(), ErrorBody> {
        let id = image.upload_id.as_str();
        let shown = plain_name(&image.name);
        let file = open_upload(uploads, id)
            .map_err(|_| missing(id))?
            .ok_or_else(|| missing(id))?;
        let meta = file.metadata().map_err(write_failed)?;
        let too_big = || {
            invalid(format!(
                "images: {shown} is larger than {} MiB",
                MAX_IMAGE_BYTES / 1024 / 1024
            ))
        };
        if meta.len() > MAX_IMAGE_BYTES {
            return Err(too_big());
        }
        let mut bytes = Vec::new();
        file.take(MAX_IMAGE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(write_failed)?;
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(too_big());
        }
        let mime = whole_image(&bytes)
            .ok_or_else(|| invalid(format!("images: {shown} is not a whole PNG or JPEG image")))?;
        let sha256 = hex(&Sha256::digest(&bytes));
        let target = claimed.dir.join(&sha256);
        // The same image twice is listed once. Otherwise the bytes just checked are written
        // to a new file of the owner's: what is kept is what was checked.
        if !target.exists() {
            let mut copy = crate::platform::create_private_file(&target).map_err(write_failed)?;
            copy.write_all(&bytes).map_err(write_failed)?;
            claimed.images.push(FeedCardImage {
                sha256,
                mime: mime.to_owned(),
                size: bytes.len() as u64,
                name: shown,
            });
        }
        claimed.taken.push((id.to_owned(), stamp_of(&meta)));
        Ok(())
    };
    let noted = images.iter().try_for_each(&mut take).and_then(|()| {
        let note = serde_json::to_vec(of).map_err(write_failed)?;
        crate::platform::create_private_file(&claimed.dir.join(NOTE))
            .and_then(|mut file| file.write_all(&note))
            .map_err(write_failed)
    });
    if let Err(refused) = noted {
        claimed.discard();
        return Err(refused);
    }
    Ok(Some(claimed))
}

impl Claimed {
    /// Keeps the images as `token`'s: the pending folder becomes `<store>/<token>`. The caller
    /// writes the record that names them next, and removes them ([`detach`]) when it can't.
    pub(super) fn attach(&self, token: &str) -> std::io::Result<()> {
        std::fs::rename(&self.dir, self.store.join(token))
    }

    /// Where `token`'s image `sha256` is kept once attached, for an agent on this machine.
    pub(super) fn path(&self, token: &str, sha256: &str) -> PathBuf {
        self.store.join(token).join(sha256)
    }

    /// Removes the images kept as `token`'s: the record that would have named them wasn't
    /// written.
    pub(super) fn detach(&self, token: &str) {
        detach(&self.store, token);
    }

    /// Removes the images, not yet attached.
    pub(super) fn discard(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Removes from `uploads` each upload this took, while it is still what was taken: one a
    /// client started again since is its own. One that can't be removed now goes on the tick.
    pub(super) fn consume(&self, uploads: &Path) {
        let Ok(lock) = lock_of(uploads, true) else {
            return;
        };
        if lock_by(Instant::now() + LOCK_WAIT, || lock.try_lock()).is_err() {
            return;
        }
        for (id, was) in &self.taken {
            let same = open_upload(uploads, id)
                .ok()
                .flatten()
                .and_then(|file| file.metadata().ok())
                .is_some_and(|meta| stamp_of(&meta) == *was);
            if same {
                let _ = std::fs::remove_file(uploads.join(id));
            }
        }
    }
}

/// Removes `token`'s images from `kept`: the record that would have named them wasn't written.
fn detach(kept: &Path, token: &str) {
    if is_token(token) {
        let _ = std::fs::remove_dir_all(kept.join(token));
    }
}

/// The note in `folder`: what its images are for; none when there is none herdr wrote.
fn note(folder: &Path) -> Option<Of> {
    let mut bytes = Vec::new();
    crate::platform::open_own_file(&folder.join(NOTE), false)
        .ok()?
        .take(4096)
        .read_to_end(&mut bytes)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// `feed.image` with `token`: one chunk of image `sha256` that the owner sent with `token`
/// for card `id` of `source`, from `offset`: its type, whole size and bytes.
pub(super) fn chunk(
    kept: &Path,
    token: &str,
    source: &str,
    id: &str,
    sha256: &str,
    offset: u64,
) -> Result<(&'static str, u64, Vec<u8>), ErrorBody> {
    // Only a token as herdr mints them: never a pending folder, never another path.
    if !is_token(token) || !is_sha256(sha256) {
        return Err(invalid(
            "token must be a plain name, sha256 64 lowercase hex digits",
        ));
    }
    let gone = || error("not_found", "no such image on this machine");
    if !crate::platform::own_folder(kept).map_err(|_| gone())? {
        return Err(gone());
    }
    let folder = kept.join(token);
    if !crate::platform::own_folder(&folder).map_err(|_| gone())? {
        return Err(gone());
    }
    let of = note(&folder).ok_or_else(gone)?;
    // A request's images go with the request itself, named by its token; an answer's and a
    // message's with their card, by its own id or as `feed.list` lists the answer.
    let card = if of.kind == "request" {
        token
    } else {
        of.id.as_str()
    };
    let as_listed = of.kind == "answer" && id == format!("{}/{token}", of.id);
    if of.source != source || (card != id && !as_listed) {
        return Err(gone());
    }
    let mut bytes = Vec::new();
    crate::platform::open_own_file(&folder.join(sha256), false)
        .map_err(|_| gone())?
        .take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| gone())?;
    // Served only while it is still the image its name says.
    if bytes.len() as u64 > MAX_IMAGE_BYTES || hex(&Sha256::digest(&bytes)) != sha256 {
        return Err(gone());
    }
    let mime = super::images::sniff(&bytes).ok_or_else(gone)?;
    let size = bytes.len() as u64;
    if offset > size {
        return Err(invalid("offset exceeds the image's size"));
    }
    let start = usize::try_from(offset).map_err(|_| invalid("offset exceeds the image's size"))?;
    let end = start.saturating_add(SERVE_BYTES).min(bytes.len());
    Ok((mime, size, bytes[start..end].to_vec()))
}

/// Where the records that name the owner's images are: the Feed's folder and herdr's message
/// and request stores.
pub(super) struct Records<'a> {
    pub(super) feeds: &'a Path,
    pub(super) messages: &'a Path,
    pub(super) requests: &'a Path,
}

/// The Feed host's work on the owner's images, on every server's tick: uploads left
/// [`STAGED_KEEP`] go (under the upload store's lock; one another holds waits for the next
/// tick), and so do the pending folders an action that died left, once as old, and each
/// token's images once no record names them ([`named`]). The tick makes no store.
pub(super) fn tick(uploads: &Path, kept: &Path, records: &Records, now: OffsetDateTime) {
    if let Err(err) = tidy_uploads(uploads) {
        tracing::debug!(error = %err, "feed: the uploads can't be tidied");
    }
    if let Err(err) = tidy_kept(kept, records, now) {
        tracing::debug!(error = %err, "feed: the owner's images can't be tidied");
    }
}

/// The names in folders, each read once a tidy: none for a folder that isn't there; an error
/// for one that can't be read, which keeps every image it might name.
#[derive(Default)]
struct Listings(std::collections::HashMap<PathBuf, std::io::Result<Vec<String>>>);

impl Listings {
    /// Whether `dir` holds an entry whose name starts with `prefix`, or can't be read.
    fn any(&mut self, dir: &Path, prefix: &str) -> bool {
        let listed =
            self.0
                .entry(dir.to_path_buf())
                .or_insert_with(|| match std::fs::read_dir(dir) {
                    Ok(entries) => entries
                        .map(|entry| {
                            entry.map(|entry| entry.file_name().to_string_lossy().into_owned())
                        })
                        .collect(),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                    Err(err) => Err(err),
                });
        listed.as_ref().map_or(true, |names| {
            names.iter().any(|name| name.starts_with(prefix))
        })
    }
}

/// Whether a record names `token`'s images, `of` what its note says they are for. Only "not
/// there" is no record: any other error keeps them.
fn named(records: &Records, listings: &mut Listings, of: &Of, token: &str) -> bool {
    let of_token = format!("{token}@");
    match of.kind.as_str() {
        "answer" if is_name(&of.source) && is_name(&of.id) => {
            let source = records.feeds.join(&of.source);
            let store = super::receipts::store(&source);
            listings.any(&store, &of_token)
                || listings.any(&store.join(super::receipts::CARDS), &of_token)
                || listings.any(&source.join(super::STATE_DIR), &of_token)
                || super::archive::any(&source, &|name| name.starts_with(&of_token))
                || replied(
                    &source.join(format!("{}{}", of.id, super::REPLY_SUFFIX)),
                    token,
                )
        }
        "message" if is_name(&of.source) => listings.any(
            &records.messages.join(super::messages::key(&of.source)),
            &of_token,
        ),
        "request" => {
            match std::fs::symlink_metadata(records.requests.join(format!("{token}.json"))) {
                Ok(_) => true,
                Err(err) => err.kind() != std::io::ErrorKind::NotFound,
            }
        }
        _ => false,
    }
}

/// Whether the reply file at `path` is answer `token`'s, or can't be told.
fn replied(path: &Path, token: &str) -> bool {
    match std::fs::symlink_metadata(path) {
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
        Ok(_) => super::read_capped(path).map_or(true, |text| {
            serde_json::from_str::<serde_json::Value>(&text)
                .map_or(true, |reply| reply["answer"].as_str() == Some(token))
        }),
    }
}

fn older_than(meta: &std::fs::Metadata, age: Duration) -> bool {
    meta.modified()
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|elapsed| elapsed >= age)
}

fn tidy_uploads(uploads: &Path) -> std::io::Result<()> {
    if !crate::platform::own_folder(uploads)? {
        return Ok(());
    }
    let lock = lock_of(uploads, true)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(err)) => return Err(err),
    }
    for item in std::fs::read_dir(uploads)? {
        let item = item?;
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if name == LOCK || !is_upload_id(&name) {
            continue;
        }
        let meta = std::fs::symlink_metadata(item.path())?;
        if meta.is_file() && older_than(&meta, STAGED_KEEP) {
            let _ = std::fs::remove_file(item.path());
        }
    }
    Ok(())
}

fn tidy_kept(kept: &Path, records: &Records, now: OffsetDateTime) -> std::io::Result<()> {
    if !crate::platform::own_folder(kept)? {
        return Ok(());
    }
    let mut listings = Listings::default();
    for item in std::fs::read_dir(kept)? {
        let item = item?;
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        let meta = std::fs::symlink_metadata(item.path())?;
        if !meta.is_dir() {
            continue;
        }
        let gone = if name.starts_with(PENDING_PREFIX) {
            older_than(&meta, STAGED_KEEP)
        } else {
            is_token(&name)
                && super::messages::minted(&name).is_some_and(|at| {
                    now.unix_timestamp().saturating_sub(at) >= ATTACH_GRACE.as_secs() as i64
                })
                && !note(&item.path()).is_some_and(|of| named(records, &mut listings, &of, &name))
        };
        if gone {
            let _ = std::fs::remove_dir_all(item.path());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
