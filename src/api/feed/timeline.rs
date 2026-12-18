//! Each card's timeline: the steps that happened to it, one JSON line each, in the order
//! they were recorded, in `<source>/.herdr/timeline/<hash of the id>.jsonl`.
//!
//! A timeline only records history. herdr appends a step as it takes the owner's answer
//! (`answered`, then `withdrawn` if it doesn't keep it) and as it stores an asker's receipt
//! (`receipt`): under the lock that orders them, before anyone can act on them, so a step
//! taken on one is recorded after it. It appends `asked` when it pushes a new question to
//! the owner's devices, which may be after the card was listed, traced or even answered. A
//! publisher appends its own steps with `feed.trace`. Nothing herdr decides reads a timeline:
//! listing, answering, receipts, retention, pushes and read marks work from the cards and
//! answers as they did before timelines. `feed.thread`, and the `thread` summary `feed.list`
//! gives each card, read it to show what happened, beside what the cards and answers still
//! on disk say. A step a crash, a full disk or a held lock loses is missing from that
//! history, and nothing is made up in its place; it never changes what herdr does.
//!
//! A timeline is only ever appended to, one whole line per write under the file's lock, and
//! is removed whole once nothing else of its card is kept and nothing was recorded on it for
//! [`super::ANSWERED_KEEP`]. It is read only from a regular file of its source's own, without
//! waiting and within a bound every writer keeps below.

use std::collections::BTreeMap;
use std::io::{Read as _, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Instant, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::{error, names, private_dir, stamp, ANSWERED_KEEP, STATE_DIR};
use crate::api::schema::{ErrorBody, FeedTraceEvent};

/// The timelines' folder inside herdr's own folder of a source.
const DIR: &str = "timeline";
const VERSION: u32 = 1;
/// A publisher's step is refused once the timeline holds this much.
const PUBLISHER_MAX: u64 = 1024 * 1024;
/// herdr's own steps stop here (it says so in its log): past what publishers may fill.
const OWN_MAX: u64 = 2 * 1024 * 1024;
/// The longest line written: a step's fields within their limits, escaped.
const LINE_MAX: u64 = 128 * 1024;
/// What a reader reads of a timeline: all any writer writes.
const READ_MAX: u64 = OWN_MAX + LINE_MAX;
/// What `feed.list` reads from the end of a timeline for its last step: first this much,
const TAIL_FIRST: u64 = 8 * 1024;
/// then, when that holds no whole step of the card, all a line may take.
const TAIL_MAX: u64 = 2 * LINE_MAX;
pub(super) const TEXT_MAX: usize = 8 * 1024;
const BY_MAX: usize = 256;
const KEY_MAX: usize = 128;
const META_MAX_KEYS: usize = 16;
const META_KEY_MAX: usize = 32;
const META_VALUE_MAX: usize = 512;
const KIND_MAX: usize = 32;
const NAME_MAX: usize = 128;
/// How far ahead of now a step's `at` may be.
const FUTURE_SLACK_SECS: i64 = 5 * 60;
/// Kinds only herdr records.
pub(super) const OWN_KINDS: [&str; 4] = ["asked", "answered", "withdrawn", "receipt"];
/// Keys only herdr gives its steps.
const OWN_KEY: &str = "herdr:";
/// How long a writer waits for a timeline's lock before it leaves its step out: a holder
/// that hangs (a stopped `herdr feed trace --local`) never holds up an answer or a push.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// How often a server looks for timelines to remove.
const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// One line of a timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Line {
    pub(super) v: u32,
    /// The card's id exactly: another id that hashed the same, or another spelling of it
    /// on a file system that takes names in any case, is never taken for it.
    pub(super) id: String,
    pub(super) at: String,
    pub(super) recorded_at: String,
    pub(super) kind: String,
    pub(super) by: String,
    pub(super) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) answer: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) meta: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) key: Option<String>,
}

impl Line {
    /// The step as clients read it, `seq` its place among the card's recorded steps.
    pub(super) fn event(&self, seq: Option<u64>) -> FeedTraceEvent {
        FeedTraceEvent {
            seq,
            at: self.at.clone(),
            recorded_at: Some(self.recorded_at.clone()),
            kind: self.kind.clone(),
            by: self.by.clone(),
            text: self.text.clone(),
            round: None,
            generation: self.generation.clone(),
            answer: self.answer.clone(),
            meta: self.meta.clone(),
            key: self.key.clone(),
        }
    }
}

/// A step to record, as its writer gives it.
pub(super) struct Step<'a> {
    pub(super) id: &'a str,
    pub(super) at: OffsetDateTime,
    pub(super) kind: &'a str,
    pub(super) by: &'a str,
    pub(super) text: &'a str,
    pub(super) generation: Option<&'a str>,
    pub(super) answer: Option<&'a str>,
    pub(super) meta: BTreeMap<String, String>,
    pub(super) key: Option<String>,
}

/// What a timeline says of one card.
#[derive(Debug, Default)]
pub(super) struct Recorded {
    /// The card's steps, in the order they were recorded.
    pub(super) lines: Vec<Line>,
    /// Lines this herdr can't read: another format, or damaged.
    pub(super) unreadable: u32,
    /// The timeline is longer than herdr reads.
    pub(super) truncated: bool,
    /// Why it could not be read at all.
    pub(super) failed: Option<String>,
}

/// What appending a step did.
pub(super) enum Appended {
    New(Line),
    /// A step with the same key was there: that one.
    Duplicate(Line),
    /// The timeline holds as much as the writer may add.
    Full,
}

#[cfg(any(test, not(unix)))]
fn folder(source: &Path) -> std::path::PathBuf {
    source.join(STATE_DIR).join(DIR)
}

fn not_own() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "herdr's timelines' folder is not a folder of its own",
    )
}

fn not_regular() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "a timeline is not a regular file of its own",
    )
}

/// Whether `name` is one herdr gives a timeline ([`file_name`]).
fn is_timeline_name(name: &str) -> bool {
    name.strip_suffix(".jsonl").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// The timeline's file name: a hash of the exact id, so ids that differ only in case get
/// different files on any file system, and every id fits a file name.
fn file_name(id: &str) -> String {
    let digest = Sha256::digest(id.as_bytes());
    let hex: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{hex}.jsonl")
}

#[cfg(test)]
pub(super) fn path(source: &Path, id: &str) -> std::path::PathBuf {
    folder(source).join(file_name(id))
}

/// herdr's timelines' folder of one source, opened. Each folder on the way past the source's
/// own is a real folder, never followed if it is a link; on unix every timeline is then
/// opened, listed and removed through the folder opened, so one source never reads, writes
/// or removes another's.
struct Folder {
    #[cfg(unix)]
    dir: std::fs::File,
    #[cfg(not(unix))]
    path: std::path::PathBuf,
}

impl Folder {
    /// The timelines' folder of `source`, made when `create`; None when it isn't there. An
    /// error when one on the way is a link or no folder.
    fn open(source: &Path, create: bool) -> std::io::Result<Option<Folder>> {
        let missing = |err: &std::io::Error| err.kind() == std::io::ErrorKind::NotFound;
        if create {
            // herdr's folder of the source, as master makes it; made before it is checked,
            // nothing is made inside it unless it is a real folder.
            private_dir(&source.join(STATE_DIR))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            // The source as the Feed finds it.
            let source_dir = match std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(source)
            {
                Ok(dir) => dir,
                Err(err) if missing(&err) => return Ok(None),
                Err(err) => return Err(err),
            };
            let herdr = match at::open_dir(&source_dir, STATE_DIR) {
                Ok(dir) => dir,
                Err(err) if missing(&err) => return Ok(None),
                Err(err) => return Err(err),
            };
            if create {
                at::make_dir(&herdr, DIR)?;
            }
            match at::open_dir(&herdr, DIR) {
                Ok(dir) => Ok(Some(Folder { dir })),
                Err(err) if missing(&err) => Ok(None),
                Err(err) => Err(err),
            }
        }
        #[cfg(not(unix))]
        {
            let real = |path: &Path| match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.is_dir() && !is_link(&meta) => Ok(true),
                Ok(_) => Err(not_own()),
                Err(err) if missing(&err) => Ok(false),
                Err(err) => Err(err),
            };
            if !real(&source.join(STATE_DIR))? {
                return Ok(None);
            }
            if create {
                private_dir(&folder(source))?;
            }
            if !real(&folder(source))? {
                return Ok(None);
            }
            Ok(Some(Folder {
                path: folder(source),
            }))
        }
    }

    /// Opens timeline `name` without waiting on it (a pipe put in its place opens and is
    /// refused), and only when it is a regular file of this folder alone: not a link, and not
    /// linked from anywhere else. Made when `write`.
    fn open_file(&self, name: &str, write: bool) -> std::io::Result<std::fs::File> {
        #[cfg(unix)]
        let file = at::open_file(&self.dir, name, write)?;
        #[cfg(not(unix))]
        let file = {
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            if write {
                options.append(true).create(true);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt as _;
                // The link itself, never what it points to.
                const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
                options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            }
            let file = options.open(self.path.join(name))?;
            if is_link(&file.metadata()?)
                || crate::platform::config_file_link_count(&self.path.join(name))? > 1
            {
                return Err(not_regular());
            }
            file
        };
        let meta = file.metadata()?;
        if !meta.is_file() || links(&meta) > 1 {
            return Err(not_regular());
        }
        Ok(file)
    }

    /// The names in the folder.
    fn names(&self) -> std::io::Result<Vec<String>> {
        #[cfg(unix)]
        {
            at::names(&self.dir)
        }
        #[cfg(not(unix))]
        {
            std::fs::read_dir(&self.path)?
                .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
                .collect()
        }
    }

    /// Removes timeline `name` if it is still the file open as `file`.
    fn remove(&self, name: &str, file: &std::fs::File) -> std::io::Result<()> {
        let meta = file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            // Gone already: another server's retention removed it.
            match at::identity(&self.dir, name) {
                Ok(there) if there == (meta.dev(), meta.ino()) => {}
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
                _ => return Ok(()),
            }
            match at::unlink(&self.dir, name) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                done => done,
            }
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name);
            let there = std::fs::symlink_metadata(&path)?;
            if is_link(&there)
                || there.len() != meta.len()
                || there.modified().ok() != meta.modified().ok()
            {
                return Ok(());
            }
            std::fs::remove_file(path)
        }
    }
}

/// Whether `meta` (not followed) is a link or another reparse point.
#[cfg(not(unix))]
fn is_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// How many names the file open as `meta` has: none once retention removed it.
fn links(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        meta.nlink()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        1
    }
}

/// Whether the file open as `meta` was removed since it was opened (by retention).
fn removed(meta: &std::fs::Metadata) -> bool {
    links(meta) == 0
}

/// Opening, listing and removing in a folder already open: never through a link.
#[cfg(unix)]
mod at {
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    fn c_name(name: &str) -> io::Result<CString> {
        CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL in a name"))
    }

    /// A link where a folder or a file of herdr's own was looked for.
    fn own(err: io::Error, what: fn() -> io::Error) -> io::Error {
        match err.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => what(),
            _ => err,
        }
    }

    fn opened(fd: libc::c_int) -> io::Result<File> {
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just opened here and nothing else owns it.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Opens folder `name` in `dir`, refusing a link.
    pub(super) fn open_dir(dir: &File, name: &str) -> io::Result<File> {
        let name = c_name(name)?;
        // SAFETY: `dir` is open for the call and `name` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        opened(fd).map_err(|err| own(err, super::not_own))
    }

    /// Makes folder `name` in `dir`, for the owner alone, unless it is there.
    pub(super) fn make_dir(dir: &File, name: &str) -> io::Result<()> {
        let name = c_name(name)?;
        // SAFETY: `dir` is open for the call and `name` is NUL-terminated.
        if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists {
            Ok(())
        } else {
            Err(err)
        }
    }

    /// Opens file `name` in `dir` without following a link or waiting on it; made for the
    /// owner alone, and appended to, when `write`.
    pub(super) fn open_file(dir: &File, name: &str, write: bool) -> io::Result<File> {
        let name = c_name(name)?;
        let flags = libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | libc::O_CLOEXEC
            | if write {
                libc::O_RDWR | libc::O_APPEND | libc::O_CREAT
            } else {
                libc::O_RDONLY
            };
        // SAFETY: `dir` is open for the call and `name` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags,
                libc::c_uint::from(0o600_u16),
            )
        };
        opened(fd).map_err(|err| own(err, super::not_regular))
    }

    /// The device and inode of `name` in `dir`, not followed.
    pub(super) fn identity(dir: &File, name: &str) -> io::Result<(u64, u64)> {
        let name = c_name(name)?;
        // SAFETY: an all-zero `stat` is valid, and fstatat fills it.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir` is open for the call, `name` is NUL-terminated and `stat` is ours.
        if unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
        // ponytail: their types differ by platform.
        Ok((stat.st_dev as u64, stat.st_ino as u64))
    }

    /// Removes file `name` from `dir`.
    pub(super) fn unlink(dir: &File, name: &str) -> io::Result<()> {
        let name = c_name(name)?;
        // SAFETY: `dir` is open for the call and `name` is NUL-terminated.
        if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// The names in `dir`, read from the folder open.
    pub(super) fn names(dir: &File) -> io::Result<Vec<String>> {
        // SAFETY: duplicating a descriptor open for the call.
        let fd = unsafe { libc::dup(dir.as_raw_fd()) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is ours; the stream takes it over and closedir below closes both.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `fd` is still ours when fdopendir fails.
            unsafe { libc::close(fd) };
            return Err(err);
        }
        // SAFETY: `stream` is open: a duplicate shares its place in the folder, so from the
        // start.
        unsafe { libc::rewinddir(stream) };
        let mut names = Vec::new();
        loop {
            // SAFETY: `stream` is open; each entry is read before the next readdir.
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                break;
            }
            // SAFETY: `entry` points to a live entry whose name is NUL-terminated.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if let Ok(name) = name.to_str() {
                if name != "." && name != ".." {
                    names.push(name.to_owned());
                }
            }
        }
        // SAFETY: `stream` is open and closed once.
        unsafe { libc::closedir(stream) };
        Ok(names)
    }
}

/// At most `max` bytes of `file` from `from`, and whether there was more.
fn read_from(file: &mut std::fs::File, from: u64, max: u64) -> std::io::Result<(Vec<u8>, bool)> {
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(file)
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    let more = bytes.len() as u64 > max;
    bytes.truncate(max as usize);
    Ok((bytes, more))
}

/// The lines of `bytes`: each ended one, and what follows the last line end when it is a
/// whole step (one whose writer died before its line end: the next writer ends it). Anything
/// else there is being written, was cut short, or is where a read stopped: not yet a line.
fn lines_of(bytes: &[u8]) -> Vec<&[u8]> {
    let mut pieces: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    if let Some(rest) = pieces.pop() {
        if serde_json::from_slice::<Line>(rest).is_ok_and(|line| line.v == VERSION) {
            pieces.push(rest);
        }
    }
    pieces
}

/// The lines of `bytes` for `id` ([`lines_of`]), and how many this herdr can't read.
fn parse(bytes: &[u8], id: &str) -> (Vec<Line>, u32) {
    let mut lines = Vec::new();
    let mut unreadable = 0;
    for piece in lines_of(bytes) {
        if piece.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Line>(piece) {
            Ok(line) if line.v == VERSION => {
                if line.id == id {
                    lines.push(line);
                }
            }
            _ => unreadable += 1,
        }
    }
    (lines, unreadable)
}

/// Opens the timeline of `id` in `source` to read it; None when there is none.
fn open_timeline(source: &Path, id: &str) -> std::io::Result<Option<std::fs::File>> {
    let Some(folder) = Folder::open(source, false)? else {
        return Ok(None);
    };
    match folder.open_file(&file_name(id), false) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Whether `source` holds a timeline of `id`, and what kept it from being told.
pub(super) fn exists(source: &Path, id: &str) -> std::io::Result<bool> {
    open_timeline(source, id).map(|file| file.is_some())
}

/// What the timeline of `id` in `source` says, as far as herdr reads.
pub(super) fn read(source: &Path, id: &str) -> Recorded {
    let failed = |err: std::io::Error| Recorded {
        failed: Some(err.to_string()),
        ..Recorded::default()
    };
    let mut file = match open_timeline(source, id) {
        Ok(Some(file)) => file,
        Ok(None) => return Recorded::default(),
        Err(err) => return failed(err),
    };
    match read_from(&mut file, 0, READ_MAX) {
        Ok((bytes, more)) => {
            let (lines, unreadable) = parse(&bytes, id);
            Recorded {
                lines,
                unreadable,
                truncated: more,
                failed: None,
            }
        }
        Err(err) => failed(err),
    }
}

/// The last step of `id` in the end of `file`, as far as herdr reads it.
fn last_in(file: &mut std::fs::File, id: &str) -> std::io::Result<Option<Line>> {
    let len = file.metadata()?.len();
    // Most steps are short: a small end first, all a line may take only when it holds none.
    for tail in [TAIL_FIRST, TAIL_MAX] {
        let from = len.saturating_sub(tail);
        let (bytes, _) = read_from(file, from, tail)?;
        let mut pieces = lines_of(&bytes);
        // From the middle of the file, what comes before the first line end is part of a line.
        if from > 0 && !pieces.is_empty() {
            pieces.remove(0);
        }
        let found = pieces.into_iter().rev().find_map(|piece| {
            serde_json::from_slice::<Line>(piece)
                .ok()
                .filter(|line| line.v == VERSION && line.id == id)
        });
        if found.is_some() || from == 0 {
            return Ok(found);
        }
    }
    Ok(None)
}

/// The step the timeline of `id` recorded last, read from its end: for `feed.list`, which
/// reads one for each card. None when there is none, or it can't be read.
pub(super) fn last(source: &Path, id: &str) -> Option<Line> {
    let mut file = open_timeline(source, id).ok()??;
    last_in(&mut file, id).ok()?
}

/// Takes the lock of `file`, waiting at most [`LOCK_WAIT`].
fn lock(file: &std::fs::File) -> std::io::Result<()> {
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < LOCK_WAIT => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "the card's timeline is held by another writer",
                ))
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
    }
}

/// The names of the timelines of `source` that are there, to look only at those.
pub(super) fn present(source: &Path) -> std::collections::HashSet<String> {
    Folder::open(source, false)
        .ok()
        .flatten()
        .and_then(|folder| folder.names().ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

/// Whether `present` (from [`present`]) holds the timeline of `id`.
pub(super) fn has(present: &std::collections::HashSet<String>, id: &str) -> bool {
    present.contains(&file_name(id))
}

/// Appends `step` to its card's timeline in `source`, unless it holds `max` bytes or more
/// with it, or a step with its key is there. Under the file's lock, so two writers never
/// interleave and a key is looked for and written at once; one whole line, ended, after
/// ending a line a writer that died left cut short. Its `recorded_at` is when it was
/// written, never before the step recorded before it: the newest step is the last.
fn append(
    source: &Path,
    step: &Step<'_>,
    now: OffsetDateTime,
    max: u64,
) -> std::io::Result<Appended> {
    let folder = Folder::open(source, true)?.ok_or_else(not_own)?;
    let name = file_name(step.id);
    // Retention may remove the file between opening and locking it: then it is opened anew.
    for _ in 0..3 {
        let mut file = folder.open_file(&name, true)?;
        lock(&file)?;
        let meta = file.metadata()?;
        if removed(&meta) {
            continue;
        }
        if let Some(key) = &step.key {
            let (read, _) = read_from(&mut file, 0, READ_MAX)?;
            let (lines, _) = parse(&read, step.id);
            if let Some(found) = lines
                .into_iter()
                .find(|found| found.key.as_ref() == Some(key))
            {
                return Ok(Appended::Duplicate(found));
            }
        }
        // A time past what any writer records (a damaged line, a clock set ahead and back)
        // holds nothing back.
        let recorded_at = last_in(&mut file, step.id)?
            .and_then(|last| OffsetDateTime::parse(&last.recorded_at, &Rfc3339).ok())
            .filter(|last| last.unix_timestamp() <= now.unix_timestamp() + FUTURE_SLACK_SECS)
            .map_or(now, |last| last.max(now));
        let line = Line {
            v: VERSION,
            id: step.id.to_owned(),
            at: precise(step.at),
            recorded_at: precise(recorded_at),
            kind: step.kind.to_owned(),
            by: step.by.to_owned(),
            text: step.text.to_owned(),
            generation: step.generation.map(str::to_owned),
            answer: step.answer.map(str::to_owned),
            meta: step.meta.clone(),
            key: step.key.clone(),
        };
        let mut bytes = serde_json::to_vec(&line)?;
        bytes.push(b'\n');
        if bytes.len() as u64 > LINE_MAX {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the step is longer than a timeline line may be",
            ));
        }
        // A line a writer that died left without its end is ended first.
        let mut out = Vec::with_capacity(bytes.len() + 1);
        if meta.len() > 0 {
            let (end, _) = read_from(&mut file, meta.len() - 1, 1)?;
            if end != b"\n" {
                out.push(b'\n');
            }
        }
        out.extend_from_slice(&bytes);
        if meta.len() + out.len() as u64 > max {
            return Ok(Appended::Full);
        }
        file.write_all(&out)?;
        return Ok(Appended::New(line));
    }
    Err(std::io::Error::other(
        "the timeline was removed each time it was opened",
    ))
}

/// Records one of herdr's own steps, after what it tells of happened. A step that can't be
/// recorded is said in herdr's log and left out of the history: nothing else depends on it.
pub(super) fn record(source: &Path, step: &Step<'_>, now: OffsetDateTime) {
    match append(source, step, now, OWN_MAX) {
        Ok(Appended::New(_) | Appended::Duplicate(_)) => {}
        Ok(Appended::Full) => {
            tracing::warn!(
                id = step.id,
                kind = step.kind,
                "feed: the card's timeline is full; step not recorded"
            );
        }
        Err(err) => {
            tracing::warn!(id = step.id, kind = step.kind, error = %err, "feed: couldn't record a step on the card's timeline");
        }
    }
}

/// Up to [`TEXT_MAX`] bytes of `text`, cut at a character.
pub(super) fn clipped(text: &str) -> &str {
    if text.len() <= TEXT_MAX {
        return text;
    }
    let mut end = TEXT_MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A publisher's step (`feed.trace`), checked, recorded on the timeline of `id` in `source`.
/// Returns the step and whether one with its key was there already.
#[allow(clippy::too_many_arguments)] // ponytail: the wire fields one by one, checked once here.
pub(super) fn trace(
    source: &Path,
    id: &str,
    kind: &str,
    text: &str,
    by: &str,
    at: Option<&str>,
    generation: Option<&str>,
    answer: Option<&str>,
    meta: &BTreeMap<String, String>,
    key: Option<&str>,
    now: OffsetDateTime,
) -> Result<(Line, bool), ErrorBody> {
    let invalid = |message: String| error("invalid_params", message);
    if !valid_kind(kind) {
        return Err(invalid(format!(
            "kind must be a lowercase word of at most {KIND_MAX} bytes (letters, digits, - and _)"
        )));
    }
    if OWN_KINDS.contains(&kind) {
        return Err(invalid(format!(
            "{kind} steps are herdr's own: it records them as they happen"
        )));
    }
    let (text, by) = (text.trim(), by.trim());
    if text.is_empty() || text.len() > TEXT_MAX || by.is_empty() || by.len() > BY_MAX {
        return Err(invalid(
            "nonempty text (up to 8 KiB) and by (up to 256 bytes) are required".to_owned(),
        ));
    }
    let at = match at {
        None => now,
        Some(raw) => {
            let at = OffsetDateTime::parse(raw, &Rfc3339)
                .map_err(|parse| invalid(format!("at: {parse}")))?;
            if at.unix_timestamp() > now.unix_timestamp() + FUTURE_SLACK_SECS {
                return Err(invalid("at is in the future".to_owned()));
            }
            if at.unix_timestamp() < 0 {
                return Err(invalid("at is before 1970".to_owned()));
            }
            at
        }
    };
    for (name, value) in [("generation", generation), ("answer", answer)] {
        if value.is_some_and(|value| {
            value.is_empty() || value.len() > NAME_MAX || value.chars().any(char::is_control)
        }) {
            return Err(invalid(format!(
                "{name} must be one line of 1 to {NAME_MAX} bytes"
            )));
        }
    }
    if meta.len() > META_MAX_KEYS
        || meta.iter().any(|(key, value)| {
            key.is_empty()
                || key.len() > META_KEY_MAX
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
                || value.trim().is_empty()
                || value.len() > META_VALUE_MAX
        })
    {
        return Err(invalid(format!(
            "meta takes at most {META_MAX_KEYS} entries: lowercase keys (a-z, _) of at most \
             {META_KEY_MAX} bytes, nonempty values of at most {META_VALUE_MAX} bytes"
        )));
    }
    if let Some(key) = key {
        if key.is_empty()
            || key.len() > KEY_MAX
            || key.chars().any(char::is_control)
            || key.starts_with(OWN_KEY)
        {
            return Err(invalid(format!(
                "key must be one line of at most {KEY_MAX} bytes, not starting with {OWN_KEY}"
            )));
        }
    }
    let step = Step {
        id,
        at,
        kind,
        by,
        text,
        generation,
        answer,
        meta: meta
            .iter()
            .map(|(key, value)| (key.clone(), value.trim().to_owned()))
            .collect(),
        key: key.map(str::to_owned),
    };
    match append(source, &step, now, PUBLISHER_MAX) {
        Ok(Appended::New(line)) => Ok((line, false)),
        Ok(Appended::Duplicate(line)) => Ok((line, true)),
        Ok(Appended::Full) => Err(error(
            "feed_trace_full",
            "the card's timeline holds all the steps it takes from publishers (1 MiB)",
        )),
        Err(err) => Err(error("feed_trace_failed", err.to_string())),
    }
}

fn valid_kind(kind: &str) -> bool {
    let mut bytes = kind.bytes();
    kind.len() <= KIND_MAX
        && bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
}

/// `at` in RFC 3339, to the nanosecond.
fn precise(at: OffsetDateTime) -> String {
    at.checked_to_offset(time::UtcOffset::UTC)
        .and_then(|utc| utc.format(&Rfc3339).ok())
        .unwrap_or_else(|| stamp(at))
}

/// Removes, now and then, the timelines nothing else of their card is kept beside
/// ([`prune`]).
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

/// Removes each timeline nothing was recorded on for [`ANSWERED_KEEP`] whose card has
/// nothing else kept: no file in the source's folder, its questions' folder, herdr's kept
/// answers or its answer store is exactly of the card ([`kept_ids`]). A source whose folders
/// can't all be listed, and a timeline whose card can't be told from its first line, are
/// left as they are. Only names herdr gives timelines are looked at.
pub(crate) fn prune(feeds: &Path, now: SystemTime) {
    for source_name in names(feeds) {
        let source = feeds.join(&source_name);
        let Ok(Some(folder)) = Folder::open(&source, false) else {
            continue;
        };
        let Ok(kept) = kept_ids(&source) else {
            continue;
        };
        let Ok(listed) = folder.names() else {
            continue;
        };
        for name in listed {
            if !is_timeline_name(&name) {
                continue;
            }
            let quiet = |meta: &std::fs::Metadata| {
                meta.modified()
                    .is_ok_and(|at| now.duration_since(at).unwrap_or_default() > ANSWERED_KEEP)
            };
            let Ok(mut file) = folder.open_file(&name, false) else {
                continue;
            };
            if !file.metadata().is_ok_and(|meta| quiet(&meta)) {
                continue;
            }
            let Ok((bytes, _)) = read_from(&mut file, 0, 2 * LINE_MAX) else {
                continue;
            };
            // Empty: its first step was never written (a crash, a full disk).
            if !bytes.is_empty() {
                let Some(id) = first_id(&bytes) else {
                    continue;
                };
                if file_name(&id) != name || kept.contains(&id) {
                    continue;
                }
            }
            remove_quiet(&folder, &name, &file, |meta| {
                quiet(meta) && (!bytes.is_empty() || meta.len() == 0)
            });
        }
    }
}

/// Removes timeline `name`, open as `file`, from `folder`: under its lock, while it is still
/// quiet (a writer that took the lock first has written) and still the file of that name
/// (another server's retention may have removed it, and a writer made a new one there, which
/// is not this one to remove).
fn remove_quiet(
    folder: &Folder,
    name: &str,
    file: &std::fs::File,
    quiet: impl Fn(&std::fs::Metadata) -> bool,
) {
    // Taken now or never: a writer holding it is writing.
    if file.try_lock().is_err()
        || !file
            .metadata()
            .is_ok_and(|meta| quiet(&meta) && !removed(&meta))
    {
        return;
    }
    if let Err(err) = folder.remove(name, file) {
        tracing::warn!(error = %err, "feed: couldn't remove a card's old timeline");
    }
}

/// Retention's last step for a test: removes the timeline of `id` open as `file`, as
/// retention would once it decided to.
#[cfg(test)]
pub(super) fn remove_for_test(source: &Path, id: &str, file: &std::fs::File) {
    if let Ok(Some(folder)) = Folder::open(source, false) {
        remove_quiet(&folder, &file_name(id), file, |_| true);
    }
}

/// The id the first whole line herdr can read in `bytes` (a timeline's start) names: one a
/// writer that died left cut short is passed over.
fn first_id(bytes: &[u8]) -> Option<String> {
    lines_of(bytes).into_iter().find_map(|piece| {
        serde_json::from_slice::<Line>(piece)
            .ok()
            .filter(|line| line.v == VERSION)
            .map(|line| line.id)
    })
}

/// The ids of the cards anything is kept of in `source`, each read from the names of the
/// folder it is kept in: its card or a reply in the source's folder (`<id>.json`,
/// `<id>.reply.json`), a question waiting in herdr's questions' folder (`<id>.json`), and
/// the answers herdr keeps (`<answer>@<id>.json`, `<answer>@<id>.reply.json`) and stores
/// (`<answer>@<id>` and a suffix, and the answered card, `cards/<answer>@<id>`). An error
/// when one of the folders can't be listed.
pub(super) fn kept_ids(source: &Path) -> std::io::Result<std::collections::HashSet<String>> {
    let listed = |folder: &Path| -> std::io::Result<Vec<String>> {
        match std::fs::read_dir(folder) {
            Ok(entries) => entries
                .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
                .collect(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    };
    let answered = |name: &str, suffixes: &[&str]| -> Option<String> {
        let (answer, rest) = name.split_once('@')?;
        super::answer_time(answer)?;
        suffixes
            .iter()
            .find_map(|suffix| rest.strip_suffix(suffix))
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    };
    let mut ids = std::collections::HashSet::new();
    for name in listed(source)? {
        if name.starts_with('.') {
            continue;
        }
        if let Some(id) = name
            .strip_suffix(super::REPLY_SUFFIX)
            .or_else(|| name.strip_suffix(".json"))
        {
            ids.insert(id.to_owned());
        }
    }
    for name in listed(&super::receipts::waiting_dir(source))? {
        if let Some(id) = name
            .strip_suffix(".json")
            .filter(|_| !name.starts_with('.'))
        {
            ids.insert(id.to_owned());
        }
    }
    for name in listed(&source.join(STATE_DIR))? {
        ids.extend(answered(&name, &[super::REPLY_SUFFIX, ".json"]));
    }
    let store = super::receipts::store(source);
    for name in listed(&store)? {
        ids.extend(answered(
            &name,
            &[".json", ".receipt", ".wake", ".overdue", ".lock"],
        ));
    }
    for name in listed(&store.join(super::receipts::CARDS))? {
        ids.extend(answered(&name, &[""]));
    }
    Ok(ids)
}

/// Whether anything of card `id` is kept in `source` ([`kept_ids`]), its timeline
/// included. An error when that can't be told.
pub(super) fn kept(source: &Path, id: &str) -> std::io::Result<bool> {
    Ok(exists(source, id)? || kept_ids(source)?.contains(id))
}
