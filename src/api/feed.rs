//! HerdrUp's feed: cards scripts write to `<config>/feeds/<source>/<id>.json`, and
//! the owner's answers to them. `feed.list` serves the cards unparsed (the app reads
//! them); `feed.act` records an answer in `<id>.reply.json` and runs the source's
//! `on-reply` handler. The script owns the card and herdr owns the reply, so the two
//! never write the same file. `feed.ask` is herdr writing a card itself, for an agent:
//! its answer goes back to the asking pane as a prompt.
//!
//! What the owner has dealt with is kept here too, so every device that reads this machine
//! shows the same. All of it lives inside the source's own folder, in the hidden
//! `<source>/.herdr/`, beside the reply file herdr already writes there, so nobody reaches it
//! who cannot reach the source. `feed.mark` records the cards the owner has read in
//! `.herdr/read`, and an answered card is read. Every answer gets an id, written into its
//! reply file, and herdr keeps its own copy of the card as the owner saw it and of the
//! reply under that id (`.herdr/<answer>@<id>.json` + `.reply.json`), so the owner can still
//! read both after the card's script has deleted or rewritten its own. A publisher does
//! nothing for this and may delete or rewrite its card and reply once it has read the
//! answer; it only leaves hidden entries alone.
//!
//! A source in receipt mode (its `.receipt-mode`, or a `feed ask --wait` question) works
//! differently, see [`receipts`]: the answer is one record its asker pulls, no reply file
//! and no pane prompt, and it stays active until the asker records a receipt. Done and
//! pre-receipt history is kept for [`ANSWERED_KEEP`]. A question keeps the mode it was
//! posted in: one `feed.ask` wrote without `--wait` (`receipt_mode: false`, or an older
//! herdr's card with an `asker`) is answered the way it was asked, marker or not.
//!
//! A card may carry its own history, a list of steps its publisher writes with the card;
//! `feed.list` serves the steps it can show and decides nothing from them, see [`history`].
//! herdr keeps no history of its own: a card asked again under its id carries its history
//! forward, and each answer keeps the card as the owner answered it.
//!
//! What the owner says about a card without answering it (`feed.discuss`) is not the
//! source's: herdr keeps it in its own state folder, never in a source's, see [`messages`],
//! then wakes the source's `on-message` program with it, never `on-reply`, see [`on_message`].
//! So is what the owner asks a source to take on (`feed.create`), see [`requests`], and the
//! order the owner puts a source's cards in (`feed.order`), see [`orders`].
//!
//! Each card `feed.list` serves carries its `revision`, the SHA-256 of its bytes, and
//! `feed.act_shown` answers only the revision the owner was shown, for an answer herdr records
//! itself.
//!
//! A `feed.changed` event tells the owner's devices when anything the Feed shows changed,
//! see [`changes`].

mod archive;
mod changes;
mod history;
mod images;
mod messages;
mod on_message;
mod orders;
mod owner_images;
mod receipts;
mod requests;
mod since;

use changes::announce;
pub(crate) use changes::event as changed_event;
pub(crate) use images::PendingImages;
pub(crate) use messages::is_token as is_answer_token;

pub(crate) use receipts::{claim_overdue, overdue_sent, overdue_unsent, record as record_receipt};

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::api::schema::{
    ErrorBody, ErrorResponse, FeedActParams, FeedActShownParams, FeedAskWaitParams, FeedCardInfo,
    FeedChangeKind, FeedCreateParams, FeedDiscussParams, FeedImageParams, FeedListSinceParams,
    FeedMarkParams, FeedMessage, FeedMessagesParams, FeedOlderParams, FeedOrder, FeedOrderParams,
    FeedReceiptParams, FeedRecoverParams, FeedReplyParams, FeedRequest, FeedState,
    FeedUploadChunkParams, FeedUploadDiscardParams, FeedWake, ResponseResult, SuccessResponse,
};
use crate::api::EventHub;

/// A card is served whole, up to this size; a larger one is listed with an error.
const CARD_MAX_BYTES: u64 = 256 * 1024;
/// The newest this many are listed, and besides them every question that waits and every
/// answer that is still active.
const MAX_CARDS: usize = 300;
/// How long `on-reply` may run before it is stopped and the answer withdrawn.
const HANDLER_TIMEOUT: Duration = Duration::from_secs(60);
/// The most of the handler's output kept, from its end.
const OUTPUT_MAX_CHARS: usize = 2000;
const REPLY_SUFFIX: &str = ".reply.json";
/// How long completed cards stay after their done receipt (legacy cards: the answer); then
/// they are put away for good ([`archive`]), where `feed.older` still finds them.
/// A day less than 30: an older herdr that shares the folder deletes them at 30.
const ANSWERED_KEEP: Duration = Duration::from_secs(29 * 24 * 60 * 60);
/// The most cards one `feed.older` answers with.
const OLDER_PAGE: usize = 50;
/// herdr's own folder inside a source's folder. Hidden, so nothing in it is a card of the
/// source, and it is exactly as private as the script made its folder.
const STATE_DIR: &str = ".herdr";
/// The cards of a source the owner has read, in its [`STATE_DIR`]: one JSON string (the
/// card's id) a line, oldest first, so any name a folder can hold fits.
const READ_FILE: &str = "read";
/// The longest name `feed.mark` takes: longer than any file name.
const MARK_NAME_MAX: usize = 1024;
// ponytail: the newest 3000 marks of a source; older ones fall off and show unread again (HerdrUp kept
// the same number on the phone). A mark outlives its card, so an id used again starts read.
const READ_MARKS_MAX: usize = 3000;
/// The most references one `feed.mark` takes, and the most bytes their names may hold in
/// all: a request within both fits the 1 MiB frame. A client marks more in several.
const MARK_MAX_CARDS: usize = 1000;
const MARK_MAX_NAME_BYTES: usize = 512 * 1024;
/// How often every server does the Feed host's background work ([`receipts::tick`]).
const TICK: Duration = Duration::from_secs(20);

pub(crate) fn feeds_dir() -> PathBuf {
    crate::config::config_dir().join("feeds")
}

/// herdr's own folder for the owner's messages about cards ([`messages`]): in its state
/// folder, never a source's.
pub(crate) fn messages_dir() -> PathBuf {
    crate::config::state_dir().join("feed-messages")
}

/// herdr's own folder for the owner's requests ([`requests`]): in its state folder, never a
/// source's.
pub(crate) fn requests_dir() -> PathBuf {
    crate::config::state_dir().join("feed-requests")
}

/// herdr's own folder for the images the owner is uploading ([`owner_images`]): in its state
/// folder, never a source's or Gram's.
pub(crate) fn uploads_dir() -> PathBuf {
    crate::config::state_dir().join("feed-uploads")
}

/// herdr's own folder for the images the owner sent with an answer, a message or a request
/// ([`owner_images`]).
pub(crate) fn owner_images_dir() -> PathBuf {
    crate::config::state_dir().join("feed-owner-images")
}

/// Those of answers put away ([`archive`]): beside the folder that is tidied, never in it.
pub(crate) fn owner_images_away_dir() -> PathBuf {
    crate::config::state_dir().join("feed-owner-images-archive")
}

/// herdr's own folder for the owner's orders of the sources' cards ([`orders`]): in its state
/// folder, never a source's.
pub(crate) fn orders_dir() -> PathBuf {
    crate::config::state_dir().join("feed-orders")
}

/// Starts the Feed host's background work on this server: every [`TICK`], retention and
/// the `on-reply` wakes that are due ([`receipts::tick`]). Every server sharing the feeds
/// folder runs it; each answer's lock keeps two from waking it at once. Its watcher
/// announces on `hub` what changed ([`changes`]).
pub(crate) fn start_ticker(hub: EventHub) {
    let spawned = crate::thread_spawn::spawn_named("herdr-feed", || loop {
        let owners = archive::Owners {
            kept: &owner_images_dir(),
            away: &owner_images_away_dir(),
        };
        receipts::tick_with(&feeds_dir(), &owners, OffsetDateTime::now_utc());
        for source in names(&feeds_dir()) {
            archive::tick(
                &feeds_dir().join(source),
                &owners,
                OffsetDateTime::now_utc(),
            );
        }
        messages::tick(&messages_dir(), OffsetDateTime::now_utc());
        requests::tick(&requests_dir(), OffsetDateTime::now_utc());
        orders::tick(&orders_dir());
        owner_images::tick(
            &uploads_dir(),
            &owner_images_dir(),
            &owner_images::Records {
                feeds: &feeds_dir(),
                messages: &messages_dir(),
                requests: &requests_dir(),
            },
            OffsetDateTime::now_utc(),
        );
        images::prune_now_and_then(&feeds_dir());
        std::thread::sleep(TICK);
    });
    if let Err(err) = spawned {
        tracing::warn!(error = %err, "failed to start the feed ticker");
    }
    changes::start(hub);
}

/// `feed.list`: every `<source>/<id>.json` under `dir`, most recently written first, with
/// its reply and whether the owner has read it. Hidden files (a script's `.id.json.tmp`
/// before its rename) are skipped, so a card is never read half written. A missing folder is
/// an empty list.
///
/// An answered card is also served from herdr's own copy of it, as `<id>/<answer>`: no file
/// is named that, so it is never also a script's card, and `<answer>` is the id the answer
/// got when it was given. Not while the script's card still carries that answer (its reply
/// file names the same id): then the card is the one served.
/// Active answers do not age out. Done receipts and legacy answers are listed for
/// [`ANSWERED_KEEP`]. The cap on ordinary timeline cards does not hide unresolved answers
/// or questions that wait.
///
/// Also the owner's requests some card on disk was published for ([`requests::Taken`]): any
/// card, one too old or past [`MAX_CARDS`] to be listed too.
fn list_and_taken(dir: &Path, now: OffsetDateTime) -> (Vec<FeedCardInfo>, requests::Taken) {
    let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
    let mut ordinary = 0;
    let (found, taken) = gather(dir, now, oldest, |found| {
        found.retain(|(_, card)| {
            if receipts::active(card.state) {
                true
            } else {
                ordinary += 1;
                // A question that waits is listed however many newer cards there are.
                ordinary <= MAX_CARDS || card.state == FeedState::Unanswered
            }
        });
    });
    (found.into_iter().map(|(_, card)| card).collect(), taken)
}

/// The cards of `dir` but those put away, as they are listed; none that was completed at `oldest`
/// or before. `pick` leaves those wanted of them, which come newest-written first: only these
/// cost their pictures and history.
fn gather(
    dir: &Path,
    now: OffsetDateTime,
    oldest: i64,
    pick: impl FnOnce(&mut Vec<(SystemTime, FeedCardInfo)>),
) -> (Vec<(SystemTime, FeedCardInfo)>, requests::Taken) {
    let mut found = scan_dated(dir);
    let managed = receipts::all(dir);
    let mut taken = requests::Taken::default();
    for text in found
        .iter()
        .filter_map(|(_, card)| card.card.as_deref())
        .chain(managed.saved.iter().map(receipts::Saved::card))
    {
        taken.note(text);
    }
    let answered = receipts::reconcile(dir, &managed, &mut found, now);
    // The answers the scripts' own cards carry now, by source, card and answer id.
    let live: std::collections::HashSet<(String, String, String)> = found
        .iter()
        .filter_map(|(_, card)| {
            let answer = answer_of(card.reply.as_deref()?)?;
            Some((card.source.clone(), card.id.clone(), answer))
        })
        .collect();
    found.retain(|(_, card)| {
        card.reply
            .as_deref()
            .and_then(answered_at)
            .is_none_or(|at| at > oldest)
    });
    let mut marks = std::collections::HashSet::new();
    for source in names(dir) {
        let source_dir = dir.join(&source);
        let put_away = archive::taken(&source_dir).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "feed: the requests of old answers can't be read");
            Vec::new()
        });
        for request in put_away {
            taken.add(request);
        }
        for (modified, mut card, answer) in scan_kept(&source_dir, &source) {
            if let Some(text) = &card.card {
                taken.note(text);
            }
            let fresh = answer_time(&answer).is_some_and(|at| at > oldest);
            if fresh && !live.contains(&(source.clone(), card.id.clone(), answer.clone())) {
                card.id = format!("{}/{answer}", card.id);
                found.push((modified, card));
            }
        }
        marks.extend(
            read_marks(&source_dir)
                .into_iter()
                .map(|id| (source.clone(), id)),
        );
    }
    for (_, card) in &mut found {
        receipts::decorate_legacy(card, now);
    }
    // The text each managed answer's history is read from, by source and listed id.
    let mut history_text = std::collections::HashMap::new();
    for saved in &managed.saved {
        if let Some(card) = saved.info(&dir.join(&saved.source), now, oldest) {
            history_text.insert(
                (card.source.clone(), card.id.clone()),
                saved.history_text(&answered),
            );
            found.push((saved.modified, card));
        }
    }
    for unreadable in &managed.unreadable {
        if let Some(card) = unreadable.info(&dir.join(&unreadable.source), now, oldest) {
            found.push((unreadable.modified, card));
        }
    }
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    pick(&mut found);
    for (_, card) in &mut found {
        card.read = card.reply.is_some() || marks.contains(&(card.source.clone(), card.id.clone()));
        let text = history_text
            .get(&(card.source.clone(), card.id.clone()))
            .copied();
        finish(dir, card, text);
    }
    (found, taken)
}

/// What a listed card carries that is made from its text, `history` its history's when that is
/// another.
fn finish(dir: &Path, card: &mut FeedCardInfo, history: Option<&str>) {
    card.images = images::held(dir, card);
    card.revision = card.card.as_deref().map(revision);
    if let Some(text) = history.or(card.card.as_deref()) {
        (card.history, card.history_error) = history::of(text);
    }
}

/// Where a card stands among the older ones, newest first: when it was answered, or written when
/// it never was, and its name.
type Place = (i64, String, String);

fn place(modified: SystemTime, card: &FeedCardInfo) -> Place {
    let kept = card.id.split_once('/');
    // The answer's own second first: it names the month the card is put away under.
    let at = kept
        .and_then(|(_, answer)| answer_time(answer))
        .or_else(|| card.reply.as_deref().and_then(answered_at))
        .unwrap_or_else(|| {
            modified
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs() as i64)
        });
    (at, card.source.clone(), card.id.clone())
}

/// `feed.older`: the next [`OLDER_PAGE`] cards `feed.list` leaves out, newest first, from
/// `before` on, and where the page after them starts, when there is one.
fn older(
    dir: &Path,
    before: Option<&Place>,
    now: OffsetDateTime,
) -> std::io::Result<(Vec<FeedCardInfo>, Option<Place>)> {
    // What is listed now, by its own rules: the cards there are not served twice.
    let listed: std::collections::HashSet<(String, String)> = list_and_taken(dir, now)
        .0
        .into_iter()
        .map(|card| (card.source, card.id))
        .collect();
    let wanted = |place: &Place| {
        before.is_none_or(|before| place < before)
            && !listed.contains(&(place.1.clone(), place.2.clone()))
    };
    let mut live = std::collections::HashSet::new();
    let (found, _) = gather(dir, now, i64::MIN, |found| {
        // An answer its script's own card still carries is that card, not the copy put away.
        live.extend(found.iter().filter_map(|(_, card)| {
            let answer = answer_of(card.reply.as_deref()?)?;
            (!card.id.contains('/')).then(|| (card.source.clone(), format!("{}/{answer}", card.id)))
        }));
        found.retain(|(modified, card)| wanted(&place(*modified, card)));
        found.sort_by_cached_key(|(modified, card)| std::cmp::Reverse(place(*modified, card)));
        found.truncate(OLDER_PAGE + 1);
    });
    // With whether it comes from the archive.
    let mut page: Vec<(Place, FeedCardInfo, bool)> = found
        .into_iter()
        .map(|(modified, card)| (place(modified, &card), card, false))
        .collect();
    let last = before.and_then(|(at, ..)| archive::month(*at));
    let mut months: Vec<(String, String, PathBuf)> = Vec::new();
    for source in names(dir) {
        for (month, folder) in archive::months(&dir.join(&source))? {
            if last.as_ref().is_none_or(|last| month <= *last) {
                months.push((month, source.clone(), folder));
            }
        }
    }
    months.sort_by(|a, b| b.cmp(a));
    // In both places while it is being put away.
    let sort = |page: &mut Vec<(Place, FeedCardInfo, bool)>| {
        page.sort_by(|(a, ..), (b, ..)| b.cmp(a));
        page.dedup_by(|(a, ..), (b, ..)| a == b);
    };
    let mut open: Option<String> = None;
    for (month, source, folder) in months {
        if open.as_ref() != Some(&month) {
            sort(&mut page);
            // Every card of a later month is before all of this one's.
            let full = page
                .iter()
                .filter(|((at, ..), ..)| archive::month(*at).is_some_and(|of| of > month))
                .count();
            if full > OLDER_PAGE {
                break;
            }
            open = Some(month);
        }
        // Read leniently below, so that they can be is asked first.
        for records in archive::records(&folder) {
            match std::fs::read_dir(records) {
                Ok(entries) => entries
                    .into_iter()
                    .try_for_each(|entry| entry.map(|_| ()))?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        let mut put = Vec::new();
        for (modified, mut card, answer) in scan_kept(&folder, &source) {
            card.id = format!("{}/{answer}", card.id);
            receipts::decorate_legacy(&mut card, now);
            put.push((modified, card));
        }
        put.extend(receipts::put_away(&folder, &source, now));
        for (modified, card) in put {
            let place = place(modified, &card);
            if wanted(&place) && !live.contains(&(card.source.clone(), card.id.clone())) {
                page.push((place, card, true));
            }
        }
    }
    sort(&mut page);
    let more = page.len() > OLDER_PAGE;
    page.truncate(OLDER_PAGE);
    let next = page
        .last()
        .filter(|_| more)
        .map(|(place, ..)| place.clone());
    for (_, card, archived) in &mut page {
        if *archived {
            card.read = true;
            finish(dir, card, None);
        }
    }
    Ok((page.into_iter().map(|(_, card, _)| card).collect(), next))
}

/// `feed.older`. Its `before` is a [`Place`] as JSON; a client only hands it back.
pub(crate) fn older_response(request_id: String, params: &FeedOlderParams) -> String {
    let before = match params.before.as_deref().map(serde_json::from_str::<Place>) {
        None => None,
        Some(Ok(place)) => Some(place),
        Some(Err(_)) => {
            return serde_json::to_string(&ErrorResponse {
                id: request_id,
                error: error("invalid_params", "before is not one feed.older gave"),
            })
            .expect("error response serializes")
        }
    };
    let now = OffsetDateTime::now_utc();
    let (mut cards, next) = match older(&feeds_dir(), before.as_ref(), now) {
        Ok(page) => page,
        Err(err) => {
            return serde_json::to_string(&ErrorResponse {
                id: request_id,
                error: error(
                    "feed_unreadable",
                    format!("older cards can't be read: {err}"),
                ),
            })
            .expect("error response serializes")
        }
    };
    let (messages, messages_error) = messages::listed(
        &messages_dir(),
        &requests_dir(),
        &cards,
        &[],
        now,
        Instant::now() + messages::LOCK_WAIT,
    );
    since::leave_history_out(&mut cards);
    // A reply says where the owner's images are: for one put away, where they are now.
    for card in &mut cards {
        let Some((_, answer)) = card.id.split_once('/') else {
            continue;
        };
        let (kept, away) = (
            owner_images_dir().join(answer),
            owner_images_away_dir().join(answer),
        );
        if let Some(reply) = card.reply.as_mut().filter(|_| !kept.exists()) {
            *reply = reply.replace(&*kept.to_string_lossy(), &away.to_string_lossy());
        }
    }
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::FeedOlder {
            cards,
            before: next.map(|place| serde_json::to_string(&place).expect("a place serializes")),
            messages,
            messages_error,
        },
    })
    .expect("feed.older response serializes")
}

/// The cards of [`list_and_taken`].
#[cfg(test)]
fn list(dir: &Path, now: OffsetDateTime) -> Vec<FeedCardInfo> {
    list_and_taken(dir, now).0
}

/// The answered cards herdr kept for the source in `source_dir`, each with when its card was
/// written and the id of its answer. One whose card or reply can no longer be read is left out.
fn scan_kept(source_dir: &Path, source: &str) -> Vec<(SystemTime, FeedCardInfo, String)> {
    let kept = source_dir.join(STATE_DIR);
    let mut found = Vec::new();
    for file in names(&kept) {
        let Some(name) = file.strip_suffix(".json") else {
            continue;
        };
        if file.ends_with(REPLY_SUFFIX) {
            continue;
        }
        let Some((answer, id)) = name.split_once('@') else {
            continue;
        };
        let path = kept.join(&file);
        let (Ok(card), Ok(reply)) = (
            read_capped(&path),
            std::fs::read_to_string(kept.join(format!("{name}{REPLY_SUFFIX}"))),
        ) else {
            continue;
        };
        let modified = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        found.push((
            modified,
            FeedCardInfo {
                source: source.to_owned(),
                id: id.to_owned(),
                card: Some(card),
                reply: Some(reply),
                read: true,
                ..Default::default()
            },
            answer.to_owned(),
        ));
    }
    found
}

/// A new answer's id: the Unix second it was given, then 64 random bits. It is written into
/// the reply file and names what herdr keeps of the answer, so the two are known to be one
/// answer without comparing names, words or times.
fn answer_id(now: OffsetDateTime) -> String {
    let mut random = [0u8; 8];
    if getrandom::getrandom(&mut random).is_err() {
        // ponytail: without system randomness the clock and the pid stand in; what is kept
        // is created exclusively either way.
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        random = (nanos ^ (u64::from(std::process::id()) << 32)).to_le_bytes();
    }
    format!(
        "{}-{:016x}",
        now.unix_timestamp(),
        u64::from_le_bytes(random)
    )
}

/// A card's `revision`: the SHA-256 of its bytes, as 64 lowercase hex digits.
fn revision(card: &str) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(card.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// When the answer with this id was given, in Unix seconds.
fn answer_time(answer: &str) -> Option<i64> {
    answer.rsplit_once('-')?.0.parse().ok()
}

/// The answer id a reply file carries; none in one from a herdr before answers had ids, or
/// one a script wrote itself.
fn answer_of(reply: &str) -> Option<String> {
    let reply: serde_json::Value = serde_json::from_str(reply).ok()?;
    reply["answer"].as_str().map(str::to_owned)
}

/// Every card under `dir`, newest-written first, uncapped, bound to managed answers as
/// `feed.list` binds them.
fn scan(dir: &Path, now: OffsetDateTime) -> Vec<FeedCardInfo> {
    let mut found = scan_dated(dir);
    let managed = receipts::all(dir);
    let _ = receipts::reconcile(dir, &managed, &mut found, now);
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    found.into_iter().map(|(_, card)| card).collect()
}

/// Every card under `dir` with when its file was last written, in no order.
fn scan_dated(dir: &Path) -> Vec<(SystemTime, FeedCardInfo)> {
    let mut found: Vec<(SystemTime, FeedCardInfo)> = Vec::new();
    for source in names(dir) {
        let source_dir = dir.join(&source);
        if !source_dir.is_dir() {
            continue;
        }
        let waiting_dir = receipts::waiting_dir(&source_dir);
        let live = names(&source_dir)
            .into_iter()
            .map(|file| (source_dir.join(&file), file, true));
        let blocking = names(&waiting_dir)
            .into_iter()
            .map(|file| (waiting_dir.join(&file), file, false));
        for (path, file, visible_mirror) in live.chain(blocking) {
            let Some(id) = file.strip_suffix(".json") else {
                continue;
            };
            if file.ends_with(REPLY_SUFFIX) {
                continue;
            }
            let modified = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let (card, error) = match read_capped(&path) {
                Ok(text) => (Some(text), None),
                Err(error) => (None, Some(error)),
            };
            let reply = if visible_mirror {
                std::fs::read_to_string(source_dir.join(format!("{id}{REPLY_SUFFIX}"))).ok()
            } else {
                None
            };
            found.push((
                modified,
                FeedCardInfo {
                    source: source.clone(),
                    id: id.to_owned(),
                    card,
                    reply,
                    error,
                    ..Default::default()
                },
            ));
        }
    }
    found
}

/// When a reply file says the owner answered, in Unix seconds.
fn answered_at(reply: &str) -> Option<i64> {
    let reply: serde_json::Value = serde_json::from_str(reply).ok()?;
    OffsetDateTime::parse(reply["at"].as_str()?, &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp)
}

/// The ids of the cards in `source_dir` the owner marked read.
fn read_marks(source_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(source_dir.join(STATE_DIR).join(READ_FILE))
        .map(|text| text.lines().filter_map(mark_of).collect())
        .unwrap_or_default()
}

/// One line of a read file.
fn mark_of(line: &str) -> Option<String> {
    serde_json::from_str(line).ok()
}

/// `feed.mark`: the owner has read `cards` (or, with `read: false`, has not), on whichever
/// device. Kept under a lock in each source's own folder, so every device that lists the
/// feed agrees.
///
/// At most [`MARK_MAX_CARDS`] references a request, each name at most [`MARK_NAME_MAX`]
/// bytes and all of them at most [`MARK_MAX_NAME_BYTES`], so a request within them fits
/// the transport's frame; a client sends more in several. A
/// source is only ever one of the folders that are there, so a name is never made into a
/// path of its own; an id is only compared with the ids listed. A mark for a source that is
/// not there is dropped, and so is one for a kept answer (`<id>/<answer>`), which is read
/// (a client need not send those). A source whose marked cards stay the same is not written,
/// however its request names them: marking a card already marked leaves the marks, and when
/// they were made, as they are. Returns the sources whose marked cards it changed.
pub(crate) fn mark(dir: &Path, params: &FeedMarkParams) -> Result<Vec<String>, ErrorBody> {
    let name_bytes: usize = params
        .cards
        .iter()
        .map(|card| card.source.len() + card.id.len())
        .sum();
    if params.cards.len() > MARK_MAX_CARDS || name_bytes > MARK_MAX_NAME_BYTES {
        return Err(error(
            "invalid_params",
            format!(
                "at most {MARK_MAX_CARDS} cards and {} KiB of names per request",
                MARK_MAX_NAME_BYTES / 1024
            ),
        ));
    }
    let named = |name: &str| !name.is_empty() && name.len() <= MARK_NAME_MAX;
    if !params
        .cards
        .iter()
        .all(|card| named(&card.source) && named(&card.id))
    {
        return Err(error(
            "invalid_params",
            format!("source and id must be names of at most {MARK_NAME_MAX} bytes"),
        ));
    }
    // Sorted, and each card once however often it was named.
    let mut by_source: std::collections::BTreeMap<String, std::collections::BTreeSet<&str>> =
        std::collections::BTreeMap::new();
    for source in names(dir) {
        let ids: std::collections::BTreeSet<&str> = params
            .cards
            .iter()
            .filter(|card| card.source == source && !card.id.contains('/'))
            .map(|card| card.id.as_str())
            .collect();
        if !ids.is_empty() && dir.join(&source).is_dir() {
            by_source.insert(source, ids);
        }
    }
    let mut changed = Vec::new();
    for (source, ids) in by_source {
        let state = dir.join(&source).join(STATE_DIR);
        let wrote = private_dir(&state)
            .and_then(|()| {
                with_lock(&state.join(".lock"), || {
                    let path = state.join(READ_FILE);
                    let was: Vec<String> = match std::fs::read_to_string(&path) {
                        Ok(text) => text.lines().filter_map(mark_of).collect(),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                        Err(err) => return Err(err),
                    };
                    let mut marks = was.clone();
                    marks.retain(|mark| !ids.contains(mark.as_str()));
                    if params.read {
                        marks.extend(ids.iter().map(|id| (*id).to_owned()));
                    }
                    let excess = marks.len().saturating_sub(READ_MARKS_MAX);
                    marks.drain(..excess);
                    // The same cards marked, in whatever order, is no change: their order is
                    // only which go first past `READ_MARKS_MAX`, and `feed.list` never shows it.
                    let same = |a: &[String], b: &[String]| {
                        a.iter().collect::<std::collections::HashSet<_>>()
                            == b.iter().collect::<std::collections::HashSet<_>>()
                    };
                    if same(&marks, &was) {
                        return Ok(false);
                    }
                    let mut text = String::new();
                    for id in &marks {
                        text.push_str(&serde_json::json!(id).to_string());
                        text.push('\n');
                    }
                    write_private(&path, text.as_bytes()).map(|()| true)
                })
            })
            .map_err(|write| error("feed_write_failed", write.to_string()))?;
        if wrote {
            changed.push(source);
        }
    }
    Ok(changed)
}

/// What herdr keeps of one answer (see [`list`]), in the source's [`STATE_DIR`] under the
/// answer's id: its own copy of the card as the owner saw it, and of the reply. Both are
/// written from what herdr already holds, for the owner alone, before the reply is there
/// for the script to see; nothing is read again from files the script may be changing.
struct Kept {
    card: PathBuf,
    reply: PathBuf,
    /// The reply's copy until the answer stands: under this name it is not listed, and it
    /// is deleted with the old answers if herdr dies before the answer stands.
    staged: PathBuf,
}

impl Kept {
    /// Writes the copies. Each is created new, never over another; one that fails takes
    /// back what it wrote.
    fn stage(
        dir: &Path,
        params: &FeedActParams,
        answer: &str,
        card: &[u8],
        reply: &[u8],
    ) -> std::io::Result<Self> {
        let state = dir.join(&params.source).join(STATE_DIR);
        private_dir(&state)?;
        let name = format!("{answer}@{}", params.id);
        let kept = Self {
            card: state.join(format!("{name}.json")),
            reply: state.join(format!("{name}{REPLY_SUFFIX}")),
            staged: state.join(format!("{name}{REPLY_SUFFIX}.staged")),
        };
        create_private(&kept.card, card)?;
        if let Err(err) = create_private(&kept.staged, reply) {
            let _ = std::fs::remove_file(&kept.card);
            return Err(err);
        }
        Ok(kept)
    }

    /// The answer stands: the kept answer is listed from here on (it is once its reply has
    /// its name).
    fn publish(&self) -> std::io::Result<()> {
        std::fs::rename(&self.staged, &self.reply)
    }

    /// The answer does not stand, or was withdrawn: nothing of it is kept.
    fn discard(&self) {
        for path in [&self.staged, &self.reply, &self.card] {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A folder for the owner alone, made if it is not there: herdr's own in a source's folder,
/// or one for the owner's messages ([`messages`]).
fn private_dir(path: &Path) -> std::io::Result<()> {
    match crate::platform::create_remote_private_dir(path) {
        Err(exists) if exists.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        created => created,
    }
}

/// Creates `path` with `bytes`, for the owner alone on every platform, and only if nothing
/// is there yet. A write that fails leaves nothing behind.
fn create_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = crate::platform::create_config_temporary(path, true)?;
    file.write_all(bytes).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// Replaces `path` with `bytes` through a temp file beside it that only the owner can read,
/// so a reader never sees half of it. The caller holds the lock that keeps two writers apart.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    // What a write that died left behind: the temp file is created new.
    let _ = std::fs::remove_file(&temp);
    create_private(&temp, bytes)
        .and_then(|()| crate::platform::replace_file(&temp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
}

/// How many cards still wait for the owner: they ask something (`actions` or `input`)
/// and have no reply, no `outcome` and have not expired. HerdrUp's `FeedEntry.isPending`
/// is the same rule; the Live Activity shows this count.
///
/// Uncapped: an old open question behind `MAX_CARDS` newer cards still counts.
pub(crate) fn pending_count(dir: &Path, now: OffsetDateTime) -> usize {
    scan(dir, now)
        .iter()
        .filter_map(|info| waiting(info, now))
        .count()
}

/// The card, when it still waits for the owner (see [`pending_count`]). One served with an
/// error can't be answered.
fn waiting(info: &FeedCardInfo, now: OffsetDateTime) -> Option<Card> {
    if info.reply.is_some() || info.error.is_some() {
        return None;
    }
    let card = serde_json::from_str::<Card>(info.card.as_deref()?).ok()?;
    (card.asks() && card.outcome.is_none() && !card.expired(now)).then_some(card)
}

/// A card that appeared since the last look and waits for the owner: HerdrUp's one push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewCard {
    pub source: String,
    pub id: String,
    pub title: String,
    pub body: String,
    /// `"urgent": true` in the card: the push is Time Sensitive.
    pub urgent: bool,
    /// The question's generation, when it has one.
    pub generation: Option<String>,
    /// A receipt reminder is not a new question.
    pub overdue_answer: Option<String>,
}

/// The waiting cards whose `<source>/<id>` `seen` has never recorded, once each: every
/// card id under `dir` is added to `seen` (one per line) under a lock, so of the sessions
/// that look at the same feeds only one gets a card. A card edited, re-published or
/// answered is not new; an archived card has left `dir`. With no `seen` file yet this
/// records what is there and returns nothing, so a first start pushes no backlog.
// ponytail: `seen` keeps every id it was given; about 40 bytes a card, so years of cards
// are a few MB. Drop ids gone from `dir` for a month if it ever matters.
pub(crate) fn new_cards(dir: &Path, seen: &Path, now: OffsetDateTime) -> Vec<NewCard> {
    let claimed = with_lock(&seen.with_file_name(".feeds-pushed.lock"), || {
        let known = match std::fs::read_to_string(seen) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        let cards = scan(dir, now);
        let mut ids: std::collections::BTreeSet<String> = known
            .iter()
            .flat_map(|text| text.lines())
            .map(str::to_owned)
            .collect();
        // One id per line: a name with a line break would never match itself again, so it
        // is skipped (never pushed) rather than pushed on every look.
        let fresh: Vec<FeedCardInfo> = cards
            .into_iter()
            .map(|info| (push_key(&info), info))
            .filter(|(key, _)| !key.contains(['\n', '\r']))
            .filter_map(|(key, info)| ids.insert(key).then_some(info))
            .collect();
        if fresh.is_empty() && known.is_some() {
            return Ok(Vec::new());
        }
        let mut text = ids.into_iter().collect::<Vec<_>>().join("\n");
        text.push('\n');
        let temp = seen.with_file_name(format!(".feeds-pushed.{}.tmp", std::process::id()));
        std::fs::write(&temp, text)?;
        std::fs::rename(&temp, seen)?;
        Ok(if known.is_some() { fresh } else { Vec::new() })
    });
    let fresh = match claimed {
        Ok(fresh) => fresh,
        Err(err) => {
            tracing::warn!(error = %err, "feed: couldn't record the cards seen; no card push");
            return Vec::new();
        }
    };
    fresh
        .iter()
        .filter_map(|info| {
            let card = waiting(info, now)?;
            let text = |value: &Option<serde_json::Value>| {
                value
                    .as_ref()
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            };
            Some(NewCard {
                source: info.source.clone(),
                id: info.id.clone(),
                body: text(&card.summary)
                    .or_else(|| text(&card.body))
                    .unwrap_or_default(),
                title: card.title,
                urgent: card.urgent == Some(serde_json::Value::Bool(true)),
                generation: info
                    .question
                    .as_ref()
                    .map(|question| question.generation.clone()),
                overdue_answer: None,
            })
        })
        .collect()
}

/// What `new_cards` records for a card: `<source>/<id>`, then `/<generation>` when the card
/// has one that is not its id, so a question asked again under the same id with a new
/// `receipt_generation` is new. No name holds a `/`, so no two questions share a key.
/// herdr's own cards use their id as generation and keep the key they always had.
fn push_key(info: &FeedCardInfo) -> String {
    match &info.question {
        Some(question) if question.generation != info.id => {
            format!("{}/{}/{}", info.source, info.id, question.generation)
        }
        _ => format!("{}/{}", info.source, info.id),
    }
}

fn with_lock<T>(path: &Path, operation: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    lock.lock()?;
    operation()
}

/// `feed.act`, answered on the API connection thread so a slow handler never holds up
/// the app loop. Each Feed write below that succeeds is announced on `hub` ([`changes`]).
pub(crate) fn act_response(request_id: String, params: &FeedActParams, hub: &EventHub) -> String {
    answered_response(request_id, params, None, hub)
}

/// `feed.act_shown`: `feed.act`, kept only while the card is the revision the owner was shown.
pub(crate) fn act_shown_response(
    request_id: String,
    params: &FeedActShownParams,
    hub: &EventHub,
) -> String {
    let act = FeedActParams {
        source: params.source.clone(),
        id: params.id.clone(),
        generation: Some(params.generation.clone()),
        action: params.action.clone(),
        text: params.text.clone(),
        images: params.images.clone(),
    };
    answered_response(request_id, &act, Some(&params.revision), hub)
}

/// The answer to `params`, held to revision `shown` when one is given, with the owner's
/// images, announced when kept.
fn answered_response(
    request_id: String,
    params: &FeedActParams,
    shown: Option<&str>,
    hub: &EventHub,
) -> String {
    let of = owner_images::Of {
        kind: "answer".to_owned(),
        source: params.source.clone(),
        id: params.id.clone(),
    };
    let answered = owner_images::claim(
        &uploads_dir(),
        &owner_images_dir(),
        &of,
        params.images.as_deref(),
    )
    .and_then(|claimed| {
        let answered = act_with(
            &feeds_dir(),
            params,
            shown,
            claimed.as_ref(),
            HANDLER_TIMEOUT,
            OffsetDateTime::now_utc(),
        );
        settle(claimed.as_ref(), answered.is_ok());
        let images = claimed.map(|claimed| claimed.images).unwrap_or_default();
        answered.map(|output| (output, images))
    });
    match answered {
        Ok((output, images)) => {
            announce(
                hub,
                &params.source,
                Some(&params.id),
                FeedChangeKind::Answer,
            );
            serde_json::to_string(&SuccessResponse {
                id: request_id,
                result: ResponseResult::FeedAct { output, images },
            })
        }
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.act response serializes")
}

/// `feed.mark` and `feed.pending`, answered on the API connection thread like `feed.act`:
/// they read and write files, which the app loop should not wait for.
pub(crate) fn mark_response(request_id: String, params: &FeedMarkParams, hub: &EventHub) -> String {
    match mark(&feeds_dir(), params) {
        Ok(changed) => {
            for source in changed {
                announce(hub, &source, None, FeedChangeKind::Read);
            }
            serde_json::to_string(&SuccessResponse {
                id: request_id,
                result: ResponseResult::FeedMarked {},
            })
        }
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.mark response serializes")
}

pub(crate) fn pending_response(request_id: String) -> String {
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::FeedPending {
            pending: pending_count(&feeds_dir(), OffsetDateTime::now_utc()),
        },
    })
    .expect("feed.pending response serializes")
}

/// `feed.image`: a chunk of an image a card lists ([`images`]).
pub(crate) fn image_response(request_id: String, params: &FeedImageParams) -> String {
    let served = match &params.token {
        Some(token) => {
            let of = |kept: &Path| {
                owner_images::chunk(
                    kept,
                    token,
                    &params.source,
                    &params.id,
                    &params.sha256,
                    params.offset,
                )
            };
            of(&owner_images_dir()).or_else(|refused| match refused.code.as_str() {
                "not_found" => of(&owner_images_away_dir()),
                _ => Err(refused),
            })
        }
        None => images::chunk(
            &feeds_dir(),
            &params.source,
            &params.id,
            &params.sha256,
            params.offset,
        ),
    };
    match served {
        Ok((mime, size, bytes)) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedImage {
                sha256: params.sha256.clone(),
                mime: mime.to_owned(),
                size,
                offset: params.offset,
                data_base64: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    bytes,
                ),
            },
        })
        .expect("feed.image response serializes"),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        })
        .expect("feed.image error serializes"),
    }
}

/// `feed.discuss`, on the API connection thread like `feed.act`: keeps the message
/// ([`messages`]).
pub(crate) fn discuss_response(
    request_id: String,
    params: &FeedDiscussParams,
    hub: &EventHub,
) -> String {
    let of = owner_images::Of {
        kind: "message".to_owned(),
        source: params.source.clone(),
        id: params.id.clone(),
    };
    let discussed = owner_images::claim(
        &uploads_dir(),
        &owner_images_dir(),
        &of,
        params.images.as_deref(),
    )
    .and_then(|claimed| {
        let discussed = messages::discuss(
            &feeds_dir(),
            &messages_dir(),
            &requests_dir(),
            params,
            claimed.as_ref(),
            OffsetDateTime::now_utc(),
        );
        settle(claimed.as_ref(), discussed.is_ok());
        discussed
    });
    match discussed {
        Ok(message) => {
            announce(
                hub,
                &message.source,
                Some(&message.id),
                FeedChangeKind::Message,
            );
            // On its own thread: the owner has his answer as soon as the message is kept.
            on_message::wake(&feeds_dir(), &message);
            serde_json::to_string(&SuccessResponse {
                id: request_id,
                result: ResponseResult::FeedDiscussed { message },
            })
        }
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.discuss response serializes")
}

/// `feed.messages`: what the owner said about one card ([`messages`]).
pub(crate) fn messages_response(request_id: String, params: &FeedMessagesParams) -> String {
    match messages::about(
        &feeds_dir(),
        &messages_dir(),
        &requests_dir(),
        &params.source,
        &params.id,
        OffsetDateTime::now_utc(),
    ) {
        Ok(messages) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedMessages { messages },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.messages response serializes")
}

/// `feed.list`, on the API connection thread like the other Feed requests, so reading the
/// cards and the owner's messages about them ([`messages`]) never holds up the app loop.
pub(crate) fn list_response(request_id: String) -> String {
    let (cards, rest) = listing();
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::FeedList {
            cards,
            messages: rest.messages,
            messages_error: rest.messages_error,
            requests: rest.requests,
            requests_error: rest.requests_error,
            orders: rest.orders,
            orders_error: rest.orders_error,
        },
    })
    .expect("feed.list response serializes")
}

/// `feed.list_since`: the same listing, its cards as what changed since the one the client has
/// ([`since`]).
pub(crate) fn list_since_response(request_id: String, params: &FeedListSinceParams) -> String {
    let (cards, rest) = listing();
    let changes = since::SERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .changes(cards, params.revision.as_deref());
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::FeedListSince {
            revision: changes.revision,
            since: changes.since,
            cards: changes.cards,
            gone: changes.gone,
            messages: rest.messages,
            messages_error: rest.messages_error,
            requests: rest.requests,
            requests_error: rest.requests_error,
            orders: rest.orders,
            orders_error: rest.orders_error,
        },
    })
    .expect("feed.list_since response serializes")
}

/// What a listing carries besides its cards.
struct OwnersWords {
    messages: Option<Vec<FeedMessage>>,
    messages_error: Option<String>,
    requests: Option<Vec<FeedRequest>>,
    requests_error: Option<String>,
    orders: Option<Vec<FeedOrder>>,
    orders_error: Option<String>,
}

fn listing() -> (Vec<FeedCardInfo>, OwnersWords) {
    let dir = feeds_dir();
    let now = OffsetDateTime::now_utc();
    let (cards, taken) = list_and_taken(&dir, now);
    // One wait, a few seconds, for all the owner's words the listing carries.
    let deadline = Instant::now() + messages::LOCK_WAIT;
    let (requests, requests_error) = requests::listed(&requests_dir(), &taken, now, deadline);
    let (messages, messages_error) = messages::listed(
        &messages_dir(),
        &requests_dir(),
        &cards,
        requests.as_deref().unwrap_or_default(),
        now,
        deadline,
    );
    let (orders, orders_error) = orders::listed(&orders_dir(), deadline);
    let rest = OwnersWords {
        messages,
        messages_error,
        requests,
        requests_error,
        orders,
        orders_error,
    };
    (cards, rest)
}

/// `feed.create`, on the API connection thread like `feed.discuss`: keeps the owner's request
/// ([`requests`]).
pub(crate) fn create_response(
    request_id: String,
    params: &FeedCreateParams,
    hub: &EventHub,
) -> String {
    let of = owner_images::Of {
        kind: "request".to_owned(),
        source: params.source.clone(),
        id: String::new(),
    };
    let created = owner_images::claim(
        &uploads_dir(),
        &owner_images_dir(),
        &of,
        params.images.as_deref(),
    )
    .and_then(|claimed| {
        let created = requests::create(
            &feeds_dir(),
            &requests_dir(),
            params,
            claimed.as_ref(),
            OffsetDateTime::now_utc(),
        );
        settle(claimed.as_ref(), created.is_ok());
        created
    });
    match created {
        Ok(request) => {
            announce(
                hub,
                changes::OWNER,
                Some(&request.request),
                FeedChangeKind::Request,
            );
            serde_json::to_string(&SuccessResponse {
                id: request_id,
                result: ResponseResult::FeedCreated { request },
            })
        }
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.create response serializes")
}

/// `feed.order`, on the API connection thread like `feed.create`: keeps the owner's order of a
/// source's cards ([`orders`]), and announces it when it changed.
pub(crate) fn order_response(
    request_id: String,
    params: &FeedOrderParams,
    hub: &EventHub,
) -> String {
    match orders::set(
        &feeds_dir(),
        &orders_dir(),
        params,
        OffsetDateTime::now_utc(),
    ) {
        Ok((order, changed)) => {
            if changed {
                announce(hub, &order.source, None, FeedChangeKind::Order);
            }
            serde_json::to_string(&SuccessResponse {
                id: request_id,
                result: ResponseResult::FeedOrdered {
                    source: order.source,
                    order: order.order,
                    order_at: order.order_at,
                },
            })
        }
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.order response serializes")
}

/// `feed.upload_chunk`: one chunk of an image the owner is uploading ([`owner_images`]).
pub(crate) fn upload_chunk_response(request_id: String, params: &FeedUploadChunkParams) -> String {
    let staged = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        &params.data_base64,
    )
    .map_err(|err| error("invalid_params", format!("data_base64: {err}")))
    .and_then(|bytes| {
        owner_images::append(&uploads_dir(), &params.upload_id, params.offset, &bytes)
    });
    match staged {
        Ok(size) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedUploaded {
                upload_id: params.upload_id.clone(),
                size,
            },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.upload_chunk response serializes")
}

/// `feed.upload_discard`: drops an upload the owner will not send ([`owner_images`]).
pub(crate) fn upload_discard_response(
    request_id: String,
    params: &FeedUploadDiscardParams,
) -> String {
    match owner_images::discard(&uploads_dir(), &params.upload_id) {
        Ok(discarded) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedUploadDiscarded {
                upload_id: params.upload_id.clone(),
                discarded,
            },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.upload_discard response serializes")
}

/// `feed.orders`: every order of the owner's that herdr keeps ([`orders`]).
pub(crate) fn orders_response(request_id: String) -> String {
    match orders::all(&orders_dir()) {
        Ok(orders) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedOrders { orders },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.orders response serializes")
}

/// `feed.requests`: every request the owner opened that herdr keeps, taken on or not
/// ([`requests`]).
pub(crate) fn requests_response(request_id: String) -> String {
    match requests::all(&requests_dir(), OffsetDateTime::now_utc()) {
        Ok(requests) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedRequests { requests },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.requests response serializes")
}

/// Takes the staged uploads a `feed.ask_images` names ([`images::claim`]).
pub(crate) fn claim_images(
    source: &str,
    uploads: &[crate::api::schema::FeedImageUpload],
) -> Result<PendingImages, ErrorBody> {
    images::claim(&feeds_dir(), source, uploads)
}

pub(crate) const MAX_CARD_IMAGES: usize = images::MAX_IMAGES;

pub(crate) fn reply_response(request_id: String, params: &FeedReplyParams) -> String {
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::FeedReply {
            reply: receipts::lookup(
                &feeds_dir(),
                &params.source,
                &params.id,
                params.generation.as_deref(),
            ),
        },
    })
    .expect("feed.reply response serializes")
}

/// Announces on `hub` that the answer of card `reference` (`SOURCE/ID`) changed.
fn announce_receipt(hub: &EventHub, reference: &str) {
    if let Some((source, id)) = reference.split_once('/') {
        announce(hub, source, Some(id), FeedChangeKind::Receipt);
    }
}

pub(crate) fn receipt_response(
    request_id: String,
    params: &FeedReceiptParams,
    hub: &EventHub,
) -> String {
    match receipts::record_changed(
        &feeds_dir(),
        &params.card,
        &params.answer,
        params.status,
        &params.text,
        &params.by,
        OffsetDateTime::now_utc(),
    ) {
        Ok((receipt, changed)) => {
            // The same receipt again is kept as it was: nothing to announce.
            if changed {
                announce_receipt(hub, &params.card);
            }
            serde_json::to_string(&SuccessResponse {
                id: request_id,
                result: ResponseResult::FeedReceipt {
                    card: params.card.clone(),
                    answer: params.answer.clone(),
                    receipt,
                },
            })
        }
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.receipt response serializes")
}

/// `feed.recover` on the server that owns the answer (see [`receipts::recover`]).
pub(crate) fn recover_wake(
    dir: &Path,
    params: &FeedRecoverParams,
    now: OffsetDateTime,
) -> Result<(FeedWake, Option<String>), ErrorBody> {
    receipts::recover(dir, &params.card, &params.answer, HANDLER_TIMEOUT, now)
}

pub(crate) fn recover_response(
    request_id: String,
    params: &FeedRecoverParams,
    hub: &EventHub,
) -> String {
    match recover_wake(&feeds_dir(), params, OffsetDateTime::now_utc()) {
        Ok((wake, output)) => {
            announce_receipt(hub, &params.card);
            serde_json::to_string(&SuccessResponse {
                id: request_id,
                result: ResponseResult::FeedRecovered {
                    card: params.card.clone(),
                    answer: params.answer.clone(),
                    wake,
                    output,
                },
            })
        }
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.recover response serializes")
}

pub(crate) fn ask_wait_response(
    request_id: String,
    params: FeedAskWaitParams,
    hub: &EventHub,
) -> String {
    let source = params.source.unwrap_or_else(|| "agents".to_owned());
    match ask_with_images(
        &feeds_dir(),
        &source,
        params.card,
        None,
        OffsetDateTime::now_utc(),
        true,
        params.pending_images,
    ) {
        Ok(id) => {
            announce(hub, &source, Some(&id), FeedChangeKind::Card);
            serde_json::to_string(&SuccessResponse {
                id: request_id,
                result: ResponseResult::FeedAsked { source, id },
            })
        }
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.ask_wait response serializes")
}

/// `feed.ask`: writes `card` as `<source>/<id>.json` for the owner to answer, stamped
/// with `date` (when it has none), `asker`, the pane the answer goes back to, and
/// `receipt_generation`, which herdr mints so an answer binds to this question alone.
/// Returns the new id. The card must ask something: `actions` (each with an `id` and a
/// `label`) or `input`. A source in receipt mode types into no pane: it takes only
/// blocking questions (`wait`), whose asker reads the answer with `feed.reply`. Any other
/// question is written with `receipt_mode: false`, so a source switched to receipt mode
/// while it is open still answers it the way it was asked.
#[cfg(test)]
pub(crate) fn ask(
    dir: &Path,
    source: &str,
    card: serde_json::Value,
    asker: Option<serde_json::Value>,
    now: OffsetDateTime,
) -> Result<String, ErrorBody> {
    ask_with_mode(dir, source, card, asker, now, false)
}

#[cfg(test)]
pub(crate) fn ask_with_mode(
    dir: &Path,
    source: &str,
    card: serde_json::Value,
    asker: Option<serde_json::Value>,
    now: OffsetDateTime,
    wait: bool,
) -> Result<String, ErrorBody> {
    ask_with_images(dir, source, card, asker, now, wait, None)
}

/// [`ask_with_mode`] with the images `feed.ask_images` took ([`images::claim`]): they go to
/// the question's own folder as its card is written, or are removed when it is not.
pub(crate) fn ask_with_images(
    dir: &Path,
    source: &str,
    card: serde_json::Value,
    asker: Option<serde_json::Value>,
    now: OffsetDateTime,
    wait: bool,
    images: Option<PendingImages>,
) -> Result<String, ErrorBody> {
    let asked = ask_inner(dir, source, card, asker, now, wait, images.as_ref());
    if asked.is_err() {
        if let Some(images) = &images {
            images.discard();
        }
    }
    asked
}

fn ask_inner(
    dir: &Path,
    source: &str,
    mut card: serde_json::Value,
    asker: Option<serde_json::Value>,
    now: OffsetDateTime,
    wait: bool,
    images: Option<&PendingImages>,
) -> Result<String, ErrorBody> {
    if !is_name(source) {
        return Err(error("invalid_params", "source must be a plain file name"));
    }
    if !wait && receipts::mode_enabled(&dir.join(source)) {
        return Err(error(
            "feed_wait_required",
            "this source is in receipt mode: ask with --wait, which returns the answer and its token",
        ));
    }
    let checked: Card = serde_json::from_value(card.clone())
        .map_err(|parse| error("invalid_params", format!("card: {parse}")))?;
    let Some(object) = card.as_object_mut() else {
        return Err(error("invalid_params", "card must be a JSON object"));
    };
    if checked.title.trim().is_empty() {
        return Err(error("invalid_params", "card needs a title"));
    }
    if !checked.asks() {
        return Err(error(
            "invalid_params",
            "card must ask something: actions, input, or both",
        ));
    }
    if checked
        .actions
        .iter()
        .any(|action| action.id.trim().is_empty() || action.label.trim().is_empty())
    {
        return Err(error(
            "invalid_params",
            "every action needs an id and a label",
        ));
    }
    if let Some(expires) = &checked.expires {
        OffsetDateTime::parse(expires, &Rfc3339)
            .map_err(|parse| error("invalid_params", format!("expires: {parse}")))?;
    }
    object.remove("outcome");
    object
        .entry("date")
        .or_insert_with(|| serde_json::json!(stamp(now)));
    match asker.filter(|_| !wait) {
        Some(asker) => object.insert("asker".into(), asker),
        None => object.remove("asker"),
    };
    if wait {
        object.remove("receipt_mode");
    } else {
        object.insert("receipt_mode".into(), serde_json::json!(false));
    }
    let id = crate::persist::gram::new_id().replacen("gram-", "ask-", 1);
    object.insert("receipt_generation".into(), serde_json::json!(id));
    // An ask with images lists what `feed.ask_images` took, in place of any the card
    // brought; an ask without is written as it always was.
    if let Some(images) = images {
        object.insert(
            "images".into(),
            serde_json::Value::Array(images.entries.clone()),
        );
    }
    let bytes = serde_json::to_vec_pretty(&card).expect("card serializes");
    if bytes.len() as u64 > CARD_MAX_BYTES {
        return Err(error("invalid_params", "card is larger than 256 KiB"));
    }
    let source_dir = dir.join(source);
    std::fs::create_dir_all(&source_dir)
        .map_err(|create| error("feed_write_failed", create.to_string()))?;
    let questions = if wait {
        receipts::create_waiting_dir(&source_dir)
            .map_err(|create| error("feed_write_failed", create.to_string()))?
    } else {
        source_dir.clone()
    };
    if let Some(images) = images {
        images::attach(&source_dir, &id, images)
            .map_err(|attach| error("feed_write_failed", attach.to_string()))?;
    }
    let written = write_once(&questions.join(format!("{id}.json")), &bytes);
    if written.is_err() && images.is_some() {
        images::detach(&source_dir, &id);
    }
    written?;
    Ok(id)
}

/// What `feed.act` checks of a card; the app reads the rest.
#[derive(Deserialize)]
struct Card {
    #[serde(default)]
    title: String,
    #[serde(default)]
    actions: Vec<CardAction>,
    /// The text field's placeholder. A card with `actions` takes text without it.
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    expires: Option<String>,
    /// Set by the card's script once it settled the question some other way.
    #[serde(default)]
    outcome: Option<serde_json::Value>,
    /// Set by `feed.ask`: the agent waiting for the answer.
    #[serde(default)]
    asker: Option<Asker>,
    /// `false` (set by `feed.ask` without `--wait`): the question was posted to be
    /// answered with a reply file or a pane prompt, whatever its source's marker says now.
    /// Loose type: anything but `false` leaves it to the marker.
    #[serde(default)]
    receipt_mode: Option<serde_json::Value>,
    /// Names one question under a reused id in receipt mode. Loose type, so a card that
    /// writes something else here still parses (and has no valid generation).
    #[serde(default)]
    receipt_generation: Option<serde_json::Value>,
    /// What a new card's push says under the title: `summary`, else `body`. Loose
    /// types, so a card that writes something else here still parses.
    #[serde(default)]
    summary: Option<serde_json::Value>,
    #[serde(default)]
    body: Option<serde_json::Value>,
    /// `true` makes the new card's push Time Sensitive.
    #[serde(default)]
    urgent: Option<serde_json::Value>,
}

impl Card {
    /// Whether the card asks the owner something, so it takes an answer: one of its
    /// `actions`, their own words, images, or a choice with either.
    fn asks(&self) -> bool {
        !self.actions.is_empty() || self.input.is_some()
    }

    /// Whether the card was posted to be answered the old way: `receipt_mode: false`, or
    /// an asking pane (receipt mode never writes one; an older herdr wrote no mode).
    fn posted_without_receipts(&self) -> bool {
        self.receipt_mode == Some(serde_json::Value::Bool(false)) || self.asker.is_some()
    }

    /// The card's receipt generation, when it is a plain identifier.
    fn generation(&self) -> Option<&str> {
        self.receipt_generation
            .as_ref()?
            .as_str()
            .filter(|generation| is_name(generation))
    }

    fn expired(&self, now: OffsetDateTime) -> bool {
        self.expires.as_deref().is_some_and(|expires| {
            OffsetDateTime::parse(expires, &Rfc3339).is_ok_and(|expires| now >= expires)
        })
    }
}

#[derive(Deserialize)]
struct CardAction {
    id: String,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct Asker {
    session: String,
    pane_id: String,
    #[serde(default)]
    agent: String,
}

impl Asker {
    fn name(&self) -> &str {
        if self.agent.is_empty() {
            &self.pane_id
        } else {
            &self.agent
        }
    }
}

/// Once an action that took the owner's images is done: the uploads it took go when it
/// succeeded; the images go when they were never kept.
fn settle(claimed: Option<&owner_images::Claimed>, done: bool) {
    if let Some(claimed) = claimed {
        if done {
            claimed.consume(&uploads_dir());
        } else {
            claimed.discard();
        }
    }
}

/// Adds the owner's images to an answer's reply, each with where herdr keeps it for an agent on
/// this machine: `on-reply` and `feed.reply` read them there.
fn with_images(
    mut reply: serde_json::Value,
    claimed: Option<&owner_images::Claimed>,
    answer: &str,
) -> serde_json::Value {
    if let Some(claimed) = claimed {
        reply["images"] = claimed
            .images
            .iter()
            .map(|image| {
                serde_json::json!({
                    "sha256": image.sha256,
                    "mime": image.mime,
                    "size": image.size,
                    "name": image.name,
                    "path": claimed.path(answer, &image.sha256),
                })
            })
            .collect();
    }
    reply
}

/// [`act_with`] held to no revision.
#[cfg(test)]
fn act(
    dir: &Path,
    params: &FeedActParams,
    timeout: Duration,
    now: OffsetDateTime,
) -> Result<Option<String>, ErrorBody> {
    act_with(dir, params, None, None, timeout, now)
}

/// Checks the answer against the card, writes `<id>.reply.json` once, then runs
/// `<source>/on-reply <card path>` with the reply on stdin, or delivers a pane prompt.
/// In receipt mode (the source's `.receipt-mode`, or a blocking question) the answer is
/// a record bound to the card's `receipt_generation`, which the app must send: no reply
/// file, no pane prompt, and `on-reply` is woken until it takes it (see [`receipts`]).
/// Waking is never a receipt. A card posted without receipts keeps the old way. With `shown`,
/// the card's revision the owner was shown, the card must be that revision, and its answer
/// one herdr records itself under its lock (receipt mode, or a question it asked): the
/// record's own check that the card is as read keeps it to that revision. The owner's images
/// (`claimed`) are kept as the answer's before its record or reply file is written, and
/// removed again when that fails.
fn act_with(
    dir: &Path,
    params: &FeedActParams,
    shown: Option<&str>,
    claimed: Option<&owner_images::Claimed>,
    timeout: Duration,
    now: OffsetDateTime,
) -> Result<Option<String>, ErrorBody> {
    if !is_name(&params.source) || !is_name(&params.id) || params.id.ends_with(".reply") {
        return Err(error(
            "invalid_params",
            "source and id must be plain file names",
        ));
    }
    let source_dir = dir.join(&params.source);
    let blocking_path = receipts::waiting_dir(&source_dir).join(format!("{}.json", params.id));
    let blocking = blocking_path.is_file();
    let card_path = if blocking {
        blocking_path
    } else {
        source_dir.join(format!("{}.json", params.id))
    };
    let text = read_capped(&card_path).map_err(|message| {
        error(
            "feed_card_not_found",
            format!("{}/{}: {message}", params.source, params.id),
        )
    })?;
    if shown.is_some_and(|shown| shown != revision(&text)) {
        return Err(error(
            "feed_card_changed",
            "the card changed since it was shown; answer it as it is now",
        ));
    }
    let card: Card = serde_json::from_str(&text)
        .map_err(|parse| error("feed_card_invalid", parse.to_string()))?;
    // Only an answer herdr records under its lock can be held to the revision shown: said
    // once the card is that revision, so a client answers what it showed with `feed.act`.
    let managed =
        blocking || (!card.posted_without_receipts() && receipts::mode_enabled(&source_dir));
    if shown.is_some() && !managed {
        return Err(error(
            "feed_card_unguarded",
            "this card's answer is a reply file beside its publisher's card, which herdr can't hold to the revision shown; answer it with feed.act",
        ));
    }
    if let Some(shown) = &params.generation {
        if card.generation() != Some(shown.as_str()) {
            return Err(error(
                "feed_card_changed",
                "the card was asked again since it was shown; answer the question it asks now",
            ));
        }
    }
    let card_text = text;
    let text = params
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let has_images = claimed.is_some_and(|claimed| !claimed.images.is_empty());
    // A card that asks anything takes the owner's own words and images, whether or not it
    // has `input` and whatever answers it: `on-reply` gets them in the reply.
    match &params.action {
        Some(action) if !card.actions.iter().any(|offered| &offered.id == action) => {
            return Err(error(
                "feed_invalid_action",
                format!("the card has no action {action:?}"),
            ));
        }
        _ if !card.asks() => {
            return Err(error("invalid_params", "the card asks for no answer"));
        }
        None if text.is_none() && !has_images => {
            return Err(error(
                "invalid_params",
                "an action, text or an image is required",
            ));
        }
        _ => {}
    }
    let handler = source_dir.join("on-reply");
    if let Some(expires) = &card.expires {
        let expires = OffsetDateTime::parse(expires, &Rfc3339)
            .map_err(|parse| error("feed_card_invalid", format!("expires: {parse}")))?;
        if now >= expires {
            return Err(error("feed_expired", "the card has expired"));
        }
    }

    let answer = answer_id(now);
    if managed {
        let Some(generation) = card.generation() else {
            return Err(error("feed_card_invalid", receipts::MISSING_GENERATION));
        };
        if params.generation.is_none() {
            return Err(error(
                "invalid_params",
                "this card's source is in receipt mode: send the generation the card was shown with",
            ));
        }
        let reply = serde_json::to_vec(&with_images(
            serde_json::json!({
                "source": params.source,
                "id": params.id,
                "action": params.action,
                "text": text,
                "at": stamp(now),
                "answer": answer,
                "revision": revision(&card_text),
                "receipt_required": true,
                "receipt_generation": generation,
            }),
            claimed,
            &answer,
        ))
        .expect("reply serializes");
        if reply.len() as u64 > CARD_MAX_BYTES {
            return Err(error("invalid_params", "the reply is larger than 256 KiB"));
        }
        if let Some(claimed) = claimed {
            claimed
                .attach(&answer)
                .map_err(|err| error("feed_write_failed", err.to_string()))?;
        }
        return receipts::answer(
            &source_dir,
            receipts::NewAnswer {
                card_path: &card_path,
                id: &params.id,
                card: &card_text,
                generation,
                answer: &answer,
                reply: &reply,
                question: blocking,
                // A blocking ask's asker reads the answer with `feed.reply`: nothing to wake.
                wake: !blocking && is_executable(&handler),
            },
            now,
            timeout,
        )
        .inspect_err(|_| {
            if let Some(claimed) = claimed {
                claimed.detach(&answer);
            }
        });
    }

    let reply = serde_json::to_vec(&with_images(
        serde_json::json!({
            "action": params.action,
            "text": text,
            "at": stamp(now),
            "answer": answer,
            "revision": revision(&card_text),
        }),
        claimed,
        &answer,
    ))
    .expect("reply serializes");
    if let Some(refused) = receipts::refusal(&source_dir, &params.id, card.generation()) {
        return Err(refused);
    }
    if let Some(claimed) = claimed {
        claimed
            .attach(&answer)
            .map_err(|err| error("feed_write_failed", err.to_string()))?;
    }
    let unkeep = || {
        if let Some(claimed) = claimed {
            claimed.detach(&answer);
        }
    };
    // The answer is recorded either way; without what herdr keeps, the card only leaves the
    // Feed when its script removes it, as it did before.
    let mut kept = Kept::stage(dir, params, &answer, card_text.as_bytes(), &reply)
        .inspect_err(|err| tracing::warn!(error = %err, "feed: couldn't keep the answered card"))
        .ok();
    let reply_path = source_dir.join(format!("{}{REPLY_SUFFIX}", params.id));
    if let Err(refused) = write_once(&reply_path, &reply) {
        if let Some(kept) = &kept {
            kept.discard();
        }
        unkeep();
        return Err(refused);
    }
    if let Some(unpublished) = kept.take_if(|kept| kept.publish().is_err()) {
        tracing::warn!("feed: couldn't keep the answered card");
        unpublished.discard();
    }

    if is_executable(&handler) {
        return run_handler(&handler, &card_path, &reply, timeout).map_err(|why| {
            // What was kept goes first, so it is never listed beside a card open again.
            if let Some(kept) = &kept {
                kept.discard();
            }
            let _ = std::fs::remove_file(&reply_path);
            unkeep();
            error("feed_handler_failed", why)
        });
    }
    let Some(asker) = &card.asker else {
        return Ok(None);
    };
    let mut prompt = card_prompt(
        &params.source,
        &params.id,
        &card,
        params.action.as_deref(),
        text,
    );
    // The asking pane reads the owner's images where herdr keeps them.
    if let Some(claimed) = claimed.filter(|claimed| !claimed.images.is_empty()) {
        let paths: Vec<String> = claimed
            .images
            .iter()
            .map(|image| claimed.path(&answer, &image.sha256).display().to_string())
            .collect();
        prompt.push_str(&format!("\nImages: {}", paths.join(", ")));
    }
    match deliver(asker, &prompt, timeout) {
        Ok(()) => Ok(Some(format!("Sent to {}", asker.name()))),
        // The answer stays: the card is closed with why, rather than left asking.
        Err(why) => {
            let outcome = format!("Not delivered: {} {why}", asker.name());
            let _ = set_outcome(&card_path, &outcome);
            Ok(Some(outcome))
        }
    }
}

/// The prompt an asking pane gets for the owner's answer to `card`: the label of the
/// action picked, or that none was, and the owner's words.
fn card_prompt(
    source: &str,
    id: &str,
    card: &Card,
    action: Option<&str>,
    text: Option<&str>,
) -> String {
    let label = action.map(|action| {
        card.actions
            .iter()
            .find(|offered| offered.id == action)
            .map_or(action, |offered| offered.label.as_str())
    });
    // Words alone, on a card that offered choices: the owner picked none of them.
    let label = label.or((!card.actions.is_empty()).then_some("none of the choices you offered"));
    answer_prompt(source, id, &card.title, label, text)
}

/// The prompt the asking agent gets: which card, and what the owner chose and wrote.
fn answer_prompt(
    source: &str,
    id: &str,
    title: &str,
    label: Option<&str>,
    text: Option<&str>,
) -> String {
    let mut prompt =
        format!("[HerdrUp] The owner answered your question {source}/{id} \"{title}\":");
    if let Some(label) = label {
        prompt.push_str(&format!(" {label}."));
    }
    if let Some(text) = text {
        prompt.push_str(&format!(" They wrote: \"{text}\""));
    }
    prompt
}

/// Submits `prompt` to the asking pane with `herdr --session <session> agent prompt`:
/// a CLI call rather than in-process, since the asker may be in another session's daemon.
fn deliver(asker: &Asker, prompt: &str, timeout: Duration) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|exe| format!("couldn't be reached ({exe})"))?;
    let mut child = Command::new(exe)
        .args([
            "--session",
            &asker.session,
            "agent",
            "prompt",
            &asker.pane_id,
            prompt,
        ])
        // The daemon's own socket must not override `--session`.
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_SESSION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|spawn| format!("couldn't be reached ({spawn})"))?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("didn't take the answer in time".into());
            }
            Err(wait) => return Err(format!("couldn't be reached ({wait})")),
        }
    };
    let stdout = stdout
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    let stderr = stderr
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    // The CLI prints an error response (and may still exit 0) when the pane is gone.
    let refused = [&stdout, &stderr].into_iter().find_map(|said| {
        serde_json::from_str::<serde_json::Value>(said)
            .ok()
            .and_then(|response| response["error"]["message"].as_str().map(str::to_owned))
    });
    if status.success() && refused.is_none() {
        return Ok(());
    }
    let said = refused.unwrap_or_else(|| [stdout.trim(), stderr.trim()].join(" "));
    Err(format!("couldn't be reached ({})", tail(said.trim())))
}

/// Records `outcome` in the card herdr wrote (`feed.ask`), atomically.
fn set_outcome(card_path: &Path, outcome: &str) -> std::io::Result<()> {
    let mut card: serde_json::Value = serde_json::from_slice(&std::fs::read(card_path)?)?;
    if let Some(object) = card.as_object_mut() {
        object.insert("outcome".into(), serde_json::json!(outcome));
    }
    let name = card_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("card");
    let temp = card_path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::to_vec_pretty(&card)?)?;
    std::fs::rename(&temp, card_path)
}

/// Whole seconds: every ISO 8601 reader takes them.
fn stamp(now: OffsetDateTime) -> String {
    now.replace_nanosecond(0)
        .unwrap_or(now)
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// Writes `bytes` to `path` only if nothing is there yet, atomically: a temp file is
/// hard-linked into place, which fails when `path` exists. A double tap can't answer
/// twice, and a script never reads half a reply.
fn write_once(path: &Path, bytes: &[u8]) -> Result<(), ErrorBody> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("reply");
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let temp = path.with_file_name(format!(".{name}.{}.{nanos}.tmp", std::process::id()));
    std::fs::write(&temp, bytes).map_err(|write| error("feed_write_failed", write.to_string()))?;
    let linked = std::fs::hard_link(&temp, path);
    let _ = std::fs::remove_file(&temp);
    match linked {
        Ok(()) => Ok(()),
        Err(link) if link.kind() == std::io::ErrorKind::AlreadyExists => Err(error(
            "feed_already_answered",
            "this card was already answered",
        )),
        Err(link) => Err(error("feed_write_failed", link.to_string())),
    }
}

/// Runs `handler <card>` with `reply` on stdin and stops it after `timeout` ([`run_program`]):
/// what it printed when it exits 0, otherwise why it failed.
fn run_handler(
    handler: &Path,
    card: &Path,
    reply: &[u8],
    timeout: Duration,
) -> Result<Option<String>, String> {
    run_program(handler, Some(card), reply, timeout, "on-reply")?.outcome("on-reply")
}

/// How a program a source keeps beside its cards ended, once it exited by itself.
struct Finished {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

impl Finished {
    /// What `name` printed, trimmed, when it exited 0; otherwise why it failed, from its
    /// stderr (or its stdout when stderr is empty).
    fn outcome(&self, name: &str) -> Result<Option<String>, String> {
        if self.status.success() {
            let output = tail(&self.stdout);
            return Ok((!output.is_empty()).then_some(output));
        }
        let said = if self.stderr.trim().is_empty() {
            &self.stdout
        } else {
            &self.stderr
        };
        Err(format!("{name} failed ({}): {}", self.status, tail(said)))
    }
}

/// Runs `program [arg]` in its own folder with `input` on stdin and stops it after
/// `timeout`; `name` is what errors call it. The deadline covers writing stdin too: it is
/// written on its own thread, so a program that never reads a large input can't hold the
/// caller. An error is a program that didn't start, was stopped or can't be waited for.
fn run_program(
    program: &Path,
    arg: Option<&Path>,
    input: &[u8],
    timeout: Duration,
    name: &str,
) -> Result<Finished, String> {
    let mut command = Command::new(program);
    if let Some(arg) = arg {
        command.arg(arg);
    }
    // A group of its own, so that stopping it stops what it started too (an ssh, a model
    // CLI), which would otherwise run on and could act after herdr gave up on it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .current_dir(program.parent().unwrap_or(Path::new("/")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|spawn| format!("{name} didn't start: {spawn}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let input = input.to_vec();
        // Ends when the program reads it all, exits or is stopped.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                stop(&mut child);
                return Err(format!(
                    "{name} ran longer than {} s and was stopped",
                    timeout.as_secs()
                ));
            }
            Err(wait) => {
                stop(&mut child);
                return Err(wait.to_string());
            }
        }
    };
    // Something the program left running in the background may still hold its pipes.
    let collect = |pipe: mpsc::Receiver<String>| {
        pipe.recv_timeout(Duration::from_secs(2))
            .unwrap_or_default()
    };
    let (stdout, stderr) = (collect(stdout), collect(stderr));
    Ok(Finished {
        status,
        stdout,
        stderr,
    })
}

/// Stops a program [`run_program`] started, with its process group on unix.
fn stop(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(group) = libc::pid_t::try_from(child.id()) {
        // SAFETY: killpg only sends a signal; the group is the child's own (process_group(0)).
        unsafe {
            libc::killpg(group, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Reads a pipe to its end (at most 1 MiB) on its own thread, so a chatty handler never
/// blocks on a full pipe while we wait for it.
fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe {
            let _ = pipe.take(1024 * 1024).read_to_end(&mut bytes);
        }
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    rx
}

fn tail(text: &str) -> String {
    let text = text.trim();
    let count = text.chars().count();
    if count <= OUTPUT_MAX_CHARS {
        return text.to_owned();
    }
    format!(
        "…{}",
        text.chars()
            .skip(count - OUTPUT_MAX_CHARS)
            .collect::<String>()
    )
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// A plain file name: not empty, not hidden, no separators.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
}

/// Visible entry names of `dir`, sorted; none when it can't be read.
fn names(dir: &Path) -> Vec<String> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read_dir
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect();
    names.sort();
    names
}

fn read_capped(path: &Path) -> Result<String, String> {
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => Err("not a file".to_owned()),
        Ok(meta) if meta.len() > CARD_MAX_BYTES => {
            Err(format!("larger than {} KiB", CARD_MAX_BYTES / 1024))
        }
        Ok(_) => std::fs::read_to_string(path).map_err(|read| read.to_string()),
        Err(missing) => Err(missing.to_string()),
    }
}

fn error(code: &str, message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        code: code.to_owned(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("herdr-feed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn params(id: &str, action: Option<&str>, text: Option<&str>) -> FeedActParams {
        FeedActParams {
            source: "kg".to_owned(),
            id: id.to_owned(),
            generation: None,
            action: action.map(str::to_owned),
            text: text.map(str::to_owned),
            images: None,
        }
    }

    fn at(rfc3339: &str) -> OffsetDateTime {
        OffsetDateTime::parse(rfc3339, &Rfc3339).unwrap()
    }

    const NOW: &str = "2026-11-05T12:00:00Z";
    const CARD: &str = r#"{"title":"Add?","actions":[{"id":"add","label":"Add"},{"id":"skip","label":"Skip"}],"input":"Why?","expires":"2026-11-06T00:00:00Z"}"#;

    #[test]
    fn pending_counts_open_questions_only() {
        let dir = temp_dir("pending");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("open.json"), CARD).unwrap();
        std::fs::write(kg.join("answered.json"), CARD).unwrap();
        std::fs::write(kg.join("answered.reply.json"), r#"{"action":"add"}"#).unwrap();
        std::fs::write(kg.join("settled.json"), r#"{"input":"?","outcome":"done"}"#).unwrap();
        std::fs::write(kg.join("info.json"), r#"{"title":"just news"}"#).unwrap();
        std::fs::write(kg.join("text.json"), r#"{"input":"Why?"}"#).unwrap();
        assert_eq!(pending_count(&dir, at(NOW)), 2);
        assert_eq!(
            pending_count(&dir, at("2026-11-06T00:00:00Z")),
            1,
            "an expired card no longer waits"
        );
    }

    #[test]
    fn new_cards_are_new_ids_that_wait_once_and_a_first_look_pushes_no_backlog() {
        let dir = temp_dir("new-cards");
        let fleet = dir.join("fleet");
        std::fs::create_dir_all(&fleet).unwrap();
        let seen = dir.join("feeds-pushed");
        std::fs::write(fleet.join("old.json"), CARD).unwrap();
        assert_eq!(
            new_cards(&dir, &seen, at(NOW)),
            vec![],
            "the backlog is only recorded"
        );

        std::fs::write(
            fleet.join("q-1.json"),
            r#"{"title":"Ship?","summary":"PR 7 is green","input":"Say","urgent":true}"#,
        )
        .unwrap();
        std::fs::write(
            fleet.join("q-2.json"),
            r#"{"title":"Merge?","body":"b","actions":[{"id":"y","label":"Yes"}]}"#,
        )
        .unwrap();
        std::fs::write(fleet.join("digest.json"), r#"{"title":"news"}"#).unwrap();
        std::fs::write(fleet.join("done.json"), CARD).unwrap();
        std::fs::write(fleet.join("done.reply.json"), r#"{"action":"add"}"#).unwrap();
        let mut added = new_cards(&dir, &seen, at(NOW));
        added.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            added,
            vec![
                NewCard {
                    source: "fleet".into(),
                    id: "q-1".into(),
                    title: "Ship?".into(),
                    body: "PR 7 is green".into(),
                    urgent: true,
                    generation: None,
                    overdue_answer: None,
                },
                NewCard {
                    source: "fleet".into(),
                    id: "q-2".into(),
                    title: "Merge?".into(),
                    body: "b".into(),
                    urgent: false,
                    generation: None,
                    overdue_answer: None,
                },
            ],
            "info and answered cards never push"
        );

        // Re-published, edited, or turned into a question later: not new.
        std::fs::write(
            fleet.join("q-1.json"),
            r#"{"title":"Ship now?","input":"Say"}"#,
        )
        .unwrap();
        std::fs::write(fleet.join("digest.json"), r#"{"title":"news","input":"?"}"#).unwrap();
        assert_eq!(new_cards(&dir, &seen, at(NOW)), vec![]);
    }

    #[test]
    fn list_serves_cards_with_their_replies_newest_first() {
        let dir = temp_dir("list");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::create_dir_all(dir.join("oura")).unwrap();
        std::fs::write(kg.join("a.json"), CARD).unwrap();
        std::fs::write(kg.join("a.reply.json"), r#"{"action":"add"}"#).unwrap();
        std::fs::write(kg.join(".b.json.tmp"), "{").unwrap();
        std::fs::write(kg.join("on-reply"), "#!/bin/sh").unwrap();
        std::fs::write(dir.join("oura").join("night.json"), "{}").unwrap();
        std::fs::write(
            dir.join("oura").join("big.json"),
            vec![b' '; CARD_MAX_BYTES as usize + 1],
        )
        .unwrap();
        std::fs::write(dir.join("stray.json"), "{}").unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        std::fs::File::options()
            .write(true)
            .open(kg.join("a.json"))
            .unwrap()
            .set_modified(old)
            .unwrap();

        let cards = list(&dir, at(NOW));
        let keys: Vec<String> = cards
            .iter()
            .map(|card| format!("{}/{}", card.source, card.id))
            .collect();
        assert_eq!(keys, vec!["oura/big", "oura/night", "kg/a"]);
        assert_eq!(cards[0].error.as_deref(), Some("larger than 256 KiB"));
        assert_eq!(cards[1].card.as_deref(), Some("{}"));
        assert_eq!(cards[1].reply, None);
        assert_eq!(cards[2].reply.as_deref(), Some(r#"{"action":"add"}"#));
        assert!(list(&dir.join("missing"), at(NOW)).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_mark_is_served_to_every_lister_and_an_answered_card_is_read() {
        let dir = temp_dir("marks");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("news.json"), r#"{"title":"news"}"#).unwrap();
        std::fs::write(kg.join("more.json"), r#"{"title":"more"}"#).unwrap();
        std::fs::write(kg.join("asked.json"), CARD).unwrap();
        std::fs::write(kg.join("asked.reply.json"), r#"{"action":"add"}"#).unwrap();
        let read = |dir: &Path| -> Vec<String> {
            let mut read: Vec<String> = list(dir, at(NOW))
                .into_iter()
                .filter(|card| card.read)
                .map(|card| card.id)
                .collect();
            read.sort();
            read
        };
        let cards = |ids: &[&str], read: bool| FeedMarkParams {
            cards: ids
                .iter()
                .map(|id| crate::api::schema::FeedCardRef {
                    source: "kg".to_owned(),
                    id: (*id).to_owned(),
                })
                .collect(),
            read,
        };
        assert_eq!(read(&dir), vec!["asked"], "answered is read, unasked");

        assert_eq!(
            mark(&dir, &cards(&["news", "more", "news"], true)).unwrap(),
            ["kg"]
        );
        assert_eq!(read(&dir), vec!["asked", "more", "news"]);
        // Marking again what is marked, newest last, writes nothing and says nothing changed.
        let written = std::fs::metadata(kg.join(".herdr/read"))
            .unwrap()
            .modified()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(
            mark(&dir, &cards(&["more", "news"], true)).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            std::fs::metadata(kg.join(".herdr/read"))
                .unwrap()
                .modified()
                .unwrap(),
            written
        );
        // Nor does marking an older one again, which would only reorder them: which cards
        // are marked is what counts.
        assert_eq!(
            mark(&dir, &cards(&["more"], true)).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(read(&dir), vec!["asked", "more", "news"]);
        assert_eq!(
            mark(&dir, &cards(&["more", "gone"], false)).unwrap(),
            ["kg"]
        );
        assert_eq!(read(&dir), vec!["asked", "news"]);
        assert_eq!(
            mark(&dir, &cards(&["more", "gone"], false)).unwrap(),
            Vec::<String>::new()
        );
        let kept = || std::fs::read_to_string(kg.join(".herdr/read")).unwrap();
        assert_eq!(
            kept(),
            "\"news\"\n",
            "one line a card, however often it was marked"
        );

        // Every reference `feed.list` can serve is taken, so a whole listing can be sent
        // back: a long name, a kept answer (always read, so not recorded), and a name no
        // file has (300 bytes: one APFS and NTFS hold, and this test does not ask the disk).
        let long = "名".repeat(80);
        let longer = "名".repeat(100);
        std::fs::write(kg.join(format!("{long}.json")), r#"{"title":"long"}"#).unwrap();
        mark(
            &dir,
            &cards(&[&long, &longer, "asked/1793880000-00000000000000aa"], true),
        )
        .unwrap();
        assert_eq!(read(&dir), vec!["asked", "news", long.as_str()]);
        assert!(kept().contains(&longer));
        assert!(!kept().contains("1793880000"));
        #[cfg(unix)]
        {
            // A line break in a file's name is one mark, not two lines.
            std::fs::write(kg.join("two\nlines.json"), r#"{"title":"two"}"#).unwrap();
            mark(&dir, &cards(&["two\nlines"], true)).unwrap();
            assert_eq!(
                read(&dir),
                vec!["asked", "news", "two\nlines", long.as_str()]
            );
        }

        // A source is only ever one of the folders that are there: a mark for any other
        // name is dropped, and nothing is written outside a source's own folder.
        std::fs::write(dir.join("stray"), "").unwrap();
        let before = kept();
        for source in ["..", "../kg", "kg/../kg", "nope", "stray", ".herdr"] {
            mark(
                &dir,
                &FeedMarkParams {
                    cards: vec![crate::api::schema::FeedCardRef {
                        source: source.to_owned(),
                        id: "x".to_owned(),
                    }],
                    read: true,
                },
            )
            .unwrap();
        }
        assert_eq!(kept(), before);
        let mut entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["kg", "stray"]);
        assert!(dir.join("stray").is_file());

        assert_eq!(
            mark(&dir, &cards(&[""], true)).unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            mark(&dir, &cards(&[&"x".repeat(1025)], true))
                .unwrap_err()
                .code,
            "invalid_params"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answered_card_outlives_its_script_removing_it_and_leaves_after_thirty_days() {
        let dir = temp_dir("answered");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        let ids = |now: &str| -> Vec<String> {
            let mut ids: Vec<String> = list(&dir, at(now))
                .into_iter()
                .map(|card| card.id)
                .collect();
            ids.sort();
            ids
        };
        let answer = |id: &str, now: &str| -> String {
            act(
                &dir,
                &params(id, Some("add"), None),
                Duration::from_secs(5),
                at(now),
            )
            .unwrap();
            answer_of(&std::fs::read_to_string(kg.join(format!("{id}.reply.json"))).unwrap())
                .expect("the reply names its answer")
        };
        // What a script does once it has read the answer.
        let take_away = |id: &str| {
            std::fs::remove_file(kg.join(format!("{id}.json"))).unwrap();
            std::fs::remove_file(kg.join(format!("{id}.reply.json"))).unwrap();
        };

        let first = answer("q", NOW);
        assert!(first.starts_with(&format!("{}-", at(NOW).unix_timestamp())));
        assert_eq!(ids(NOW), vec!["q"], "the script's card, not a second one");

        // Answered once: a second answer is refused, and nothing of it is kept.
        let again = act(
            &dir,
            &params("q", Some("skip"), None),
            Duration::from_secs(5),
            at(NOW),
        );
        assert_eq!(again.unwrap_err().code, "feed_already_answered");
        assert_eq!(std::fs::read_dir(kg.join(".herdr")).unwrap().count(), 2);

        // The script reads the answer, removes the reply and writes its next question over
        // the same file. The first answer keeps the question it was given to, and the same
        // id is a new question beside it.
        const NEXT: &str =
            r#"{"title":"Add the next one?","actions":[{"id":"add","label":"Add"}]}"#;
        std::fs::remove_file(kg.join("q.reply.json")).unwrap();
        std::fs::write(kg.join("q.json"), NEXT).unwrap();
        let card = |id: &str| {
            list(&dir, at(NOW))
                .into_iter()
                .find(|card| card.id == id)
                .unwrap_or_else(|| panic!("{id} is listed"))
        };
        assert_eq!(ids(NOW), vec!["q".to_owned(), format!("q/{first}")]);
        let kept = card(&format!("q/{first}"));
        assert_eq!(kept.card.as_deref(), Some(CARD));
        assert!(kept.reply.as_deref().unwrap().contains(r#""action":"add""#));
        assert!(kept.read);
        assert_eq!(card("q").card.as_deref(), Some(NEXT));
        assert_eq!(pending_count(&dir, at(NOW)), 1);

        // Answered again within the same second, with the same answer: its own answer, and
        // while the script keeps the card only the first one is history.
        let second = answer("q", NOW);
        assert_ne!(first, second);
        assert_eq!(ids(NOW), vec!["q".to_owned(), format!("q/{first}")]);
        assert_eq!(pending_count(&dir, at(NOW)), 0);

        // The publisher has read the answer and takes its card and the reply away.
        take_away("q");
        let mut answers = vec![format!("q/{first}"), format!("q/{second}")];
        answers.sort();
        assert_eq!(ids(NOW), answers);
        assert_eq!(card(&format!("q/{first}")).card.as_deref(), Some(CARD));
        assert_eq!(card(&format!("q/{second}")).card.as_deref(), Some(NEXT));

        // An answer herdr kept nothing of (its script wrote the reply itself, or a herdr
        // from before answers had ids did) hides nothing.
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        std::fs::write(kg.join("q.reply.json"), format!(r#"{{"at":"{NOW}"}}"#)).unwrap();
        let mut served = answers.clone();
        served.push("q".to_owned());
        served.sort();
        assert_eq!(ids(NOW), served);
        take_away("q");

        // A name that differs only in case is the same name to some disks; each answer is
        // still kept under its own id, and none replaces another.
        std::fs::write(kg.join("Q.json"), CARD).unwrap();
        let third = answer("Q", NOW);
        take_away("Q");
        answers.push(format!("Q/{third}"));
        answers.sort();
        assert_eq!(ids(NOW), answers);

        assert_eq!(ids("2026-12-04T11:59:59Z"), answers);
        assert!(ids("2026-12-04T12:00:00Z").is_empty(), "29 days on");

        // A card its script keeps is no longer listed either. What herdr kept is put away by
        // the tick, and is served as an older card before it and after.
        std::fs::write(kg.join("old.json"), CARD).unwrap();
        std::fs::write(kg.join("old.reply.json"), format!(r#"{{"at":"{NOW}"}}"#)).unwrap();
        std::fs::write(kg.join("r.json"), r#"{"input":"?"}"#).unwrap();
        let later = "2026-12-05T12:00:00Z";
        act(
            &dir,
            &params("r", None, Some("yes")),
            Duration::from_secs(5),
            at(later),
        )
        .unwrap();
        assert_eq!(ids(later), vec!["r"]);
        let older = || {
            let (cards, next) = older(&dir, None, at(later)).unwrap();
            assert_eq!(next, None);
            let mut ids: Vec<String> = cards.into_iter().map(|card| card.id).collect();
            ids.sort();
            ids
        };
        let mut all = answers.clone();
        all.push("old".to_owned());
        all.sort();
        assert_eq!(older(), all);
        let owners = archive::Owners {
            kept: &dir.join(".owner"),
            away: &dir.join(".owner-away"),
        };
        archive::tick(&kg, &owners, at(later));
        assert_eq!(older(), all);
        let kept: Vec<String> = names(&kg.join(".herdr"))
            .into_iter()
            .filter(|name| name.contains('@'))
            .collect();
        assert_eq!(kept.len(), 2, "{kept:?}");
        let stamp = format!("{}-", at(later).unix_timestamp());
        assert!(kept
            .iter()
            .all(|file| file.starts_with(&stamp) && file.contains("@r.")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn what_herdr_keeps_is_the_owners_alone_inside_the_sources_own_folder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        std::fs::write(kg.join("news.json"), r#"{"title":"news"}"#).unwrap();
        act(
            &dir,
            &params("q", Some("add"), None),
            Duration::from_secs(5),
            at(NOW),
        )
        .unwrap();
        mark(
            &dir,
            &FeedMarkParams {
                cards: vec![crate::api::schema::FeedCardRef {
                    source: "kg".to_owned(),
                    id: "news".to_owned(),
                }],
                read: true,
            },
        )
        .unwrap();

        // Nothing is kept anywhere but in the source's own folder.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let state = kg.join(".herdr");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&state), 0o700);
        // The card's copy, the reply's copy and the read marks, each the owner's alone
        // though the script's own files are not.
        let kept = names(&state);
        assert_eq!(kept.len(), 3, "{kept:?}");
        for file in &kept {
            assert_eq!(mode(&state.join(file)), 0o600, "{file}");
        }
        assert_eq!(mode(&kg.join("q.json")) & 0o044, 0o044);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_withdrawn_answer_keeps_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("withdrawn");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        std::fs::write(kg.join("on-reply"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(kg.join("on-reply"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let failed = act(
            &dir,
            &params("q", Some("add"), None),
            Duration::from_secs(5),
            at(NOW),
        );
        assert_eq!(failed.unwrap_err().code, "feed_handler_failed");
        assert_eq!(std::fs::read_dir(kg.join(".herdr")).unwrap().count(), 0);
        assert!(!kg.join("q.reply.json").exists());
        assert_eq!(pending_count(&dir, at(NOW)), 1);
        assert_eq!(list(&dir, at(NOW)).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_card_is_answered_only_at_the_revision_the_owner_was_shown() {
        let dir = temp_dir("revision");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("a.json"), CARD).unwrap();
        std::fs::write(kg.join("big.json"), " ".repeat(CARD_MAX_BYTES as usize + 1)).unwrap();
        let listed = |id: &str| {
            list(&dir, at(NOW))
                .into_iter()
                .find(|card| card.id == id)
                .unwrap()
        };
        let shown = listed("a").revision.unwrap();
        assert_eq!(shown.len(), 64);
        assert!(shown
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(shown, revision(CARD));
        // No card served, no revision.
        assert_eq!(listed("big").revision, None);
        // A card answered by a reply file beside its publisher's own can't be held to a
        // revision: refused before anything is written, the revision shown or another.
        // `feed.act_shown` always sends a generation, which a plain card doesn't have.
        let shown_act = |id: &str, shown: &str| {
            act_with(
                &dir,
                &FeedActParams {
                    generation: Some("g1".to_owned()),
                    ..params(id, Some("add"), None)
                },
                Some(shown),
                None,
                HANDLER_TIMEOUT,
                at(NOW),
            )
        };
        assert_eq!(
            shown_act("a", &shown).unwrap_err().code,
            "feed_card_unguarded"
        );
        let rewritten = CARD.replace("Add?", "Add it?");
        std::fs::write(kg.join("a.json"), &rewritten).unwrap();
        assert_eq!(
            shown_act("a", &shown).unwrap_err().code,
            "feed_card_changed"
        );
        assert!(!kg.join("a.reply.json").exists());
        // `feed.act` answers it as before, its reply saying which card it answers.
        assert_eq!(
            act(
                &dir,
                &params("a", Some("add"), None),
                HANDLER_TIMEOUT,
                at(NOW)
            )
            .unwrap(),
            None
        );
        let reply: serde_json::Value =
            serde_json::from_slice(&std::fs::read(kg.join("a.reply.json")).unwrap()).unwrap();
        assert_eq!(reply["revision"], revision(&rewritten));
        // In receipt mode too, whether or not the question's generation changed.
        let rm = dir.join("rm");
        std::fs::create_dir_all(&rm).unwrap();
        std::fs::write(rm.join(".receipt-mode"), b"").unwrap();
        let card =
            r#"{"title":"Ship?","receipt_generation":"g1","actions":[{"id":"yes","label":"Yes"}]}"#;
        std::fs::write(rm.join("q.json"), card).unwrap();
        let shown = list(&dir, at(NOW))
            .into_iter()
            .find(|card| card.source == "rm" && card.id == "q")
            .and_then(|card| card.revision)
            .unwrap();
        assert_eq!(shown, revision(card));
        let stepped = card.replace(
            r#""actions""#,
            r#""history":[{"at":"2026-11-05T11:00:00Z","kind":"asked"}],"actions""#,
        );
        std::fs::write(rm.join("q.json"), &stepped).unwrap();
        let answer = |revision: &str| {
            let params = FeedActParams {
                source: "rm".to_owned(),
                generation: Some("g1".to_owned()),
                ..params("q", Some("yes"), None)
            };
            act_with(
                &dir,
                &params,
                Some(revision),
                None,
                HANDLER_TIMEOUT,
                at(NOW),
            )
        };
        assert_eq!(answer(&shown).unwrap_err().code, "feed_card_changed");
        assert!(receipts::all(&dir).saved.is_empty());
        assert!(answer(&revision(&stepped)).is_ok());
        assert_eq!(receipts::all(&dir).saved.len(), 1);
        // The publisher rewrites the question after it was answered, keeping its generation:
        // the answer `feed.reply` serves still says which card it answers.
        let reworded = stepped.replace("Ship?", "Ship it now?");
        std::fs::write(rm.join("q.json"), &reworded).unwrap();
        for generation in [None, Some("g1")] {
            let reply = receipts::lookup(&dir, "rm", "q", generation).unwrap();
            assert_eq!(reply["revision"], revision(&stepped));
            assert_ne!(reply["revision"], revision(&reworded));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn act_records_one_answer_and_refuses_what_the_card_does_not_offer() {
        let dir = temp_dir("act");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("a.json"), CARD).unwrap();
        std::fs::write(kg.join("info.json"), r#"{"title":"Sleep"}"#).unwrap();
        let act = |p: FeedActParams, now: &str| act(&dir, &p, HANDLER_TIMEOUT, at(now));
        let code = |result: Result<Option<String>, ErrorBody>| result.unwrap_err().code;

        assert_eq!(
            code(act(params("../a", Some("add"), None), NOW)),
            "invalid_params"
        );
        assert_eq!(
            code(act(params("nope", Some("add"), None), NOW)),
            "feed_card_not_found"
        );
        assert_eq!(
            code(act(params("a", Some("buy"), None), NOW)),
            "feed_invalid_action"
        );
        assert_eq!(
            code(act(params("a", None, Some("  ")), NOW)),
            "invalid_params"
        );
        assert_eq!(
            code(act(params("info", None, Some("hi")), NOW)),
            "invalid_params"
        );
        // Choices only: the owner may still answer in their own words.
        std::fs::write(
            kg.join("pick.json"),
            r#"{"title":"Which?","actions":[{"id":"a","label":"A"},{"id":"b","label":"B"}]}"#,
        )
        .unwrap();
        assert_eq!(
            act(params("pick", None, Some("neither, try C")), NOW).unwrap(),
            None
        );
        let reply: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(kg.join("pick.reply.json")).unwrap())
                .unwrap();
        assert_eq!(reply["action"], serde_json::Value::Null);
        assert_eq!(reply["text"], "neither, try C");
        assert_eq!(
            code(act(params("a", Some("add"), None), "2026-11-06T00:00:00Z")),
            "feed_expired"
        );

        assert_eq!(
            act(
                params("a", Some("skip"), Some(" dup ")),
                "2026-11-05T12:00:00.25Z"
            )
            .unwrap(),
            None
        );
        let reply: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(kg.join("a.reply.json")).unwrap())
                .unwrap();
        assert_eq!(reply["action"], "skip");
        assert_eq!(reply["text"], "dup");
        assert_eq!(reply["at"], "2026-11-05T12:00:00Z");
        assert_eq!(
            code(act(params("a", Some("add"), None), NOW)),
            "feed_already_answered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_or_slow_handler_withdraws_the_answer() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("handler");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("a.json"), CARD).unwrap();
        let handler = kg.join("on-reply");
        let install = |script: &str| {
            std::fs::write(&handler, script).unwrap();
            std::fs::set_permissions(&handler, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let run = |timeout| act(&dir, &params("a", Some("add"), None), timeout, at(NOW));

        install("#!/bin/sh\necho broker down >&2\nexit 3\n");
        let failed = run(HANDLER_TIMEOUT).unwrap_err();
        assert_eq!(failed.code, "feed_handler_failed");
        assert!(
            failed.message.ends_with("broker down"),
            "{}",
            failed.message
        );
        assert!(!kg.join("a.reply.json").exists());

        install("#!/bin/sh\nsleep 5\n");
        assert_eq!(
            run(Duration::from_millis(200)).unwrap_err().code,
            "feed_handler_failed"
        );
        assert!(!kg.join("a.reply.json").exists());

        // A choice card without `input` hands the handler the owner's words too.
        std::fs::write(
            kg.join("pick.json"),
            r#"{"title":"Which?","actions":[{"id":"a","label":"A"}]}"#,
        )
        .unwrap();
        install("#!/bin/sh\ncat\n");
        let output = act(
            &dir,
            &params("pick", None, Some("neither")),
            HANDLER_TIMEOUT,
            at(NOW),
        )
        .unwrap()
        .unwrap();
        let taken: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(taken["text"], "neither");
        assert_eq!(taken["action"], serde_json::Value::Null);
        assert!(kg.join("pick.reply.json").exists());

        install("#!/bin/sh\nread reply\necho \"$1\" >/dev/null\necho \"ordered: $reply\"\n");
        let output = run(HANDLER_TIMEOUT).unwrap().unwrap();
        assert!(
            output.starts_with("ordered: {\"action\":\"add\""),
            "{output}"
        );
        assert!(kg.join("a.reply.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_writes_a_question_for_the_asker_and_refuses_one_that_asks_nothing() {
        let dir = temp_dir("ask");
        let asker = serde_json::json!({"session": "work", "pane_id": "w1:p2", "agent": "jarvis"});
        let card: serde_json::Value = serde_json::from_str(CARD).unwrap();
        let mut stale = card.clone();
        stale["outcome"] = serde_json::json!("done already");
        let id = ask(&dir, "agents", stale, Some(asker.clone()), at(NOW)).unwrap();
        assert!(id.starts_with("ask-"), "{id}");
        let written: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.join("agents").join(format!("{id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(written["title"], "Add?");
        assert_eq!(written["date"], NOW);
        assert_eq!(written["asker"], asker);
        assert_eq!(written["receipt_generation"], id.as_str());
        assert!(written.get("outcome").is_none());

        let refused = |card: serde_json::Value, source: &str| {
            ask(&dir, source, card, None, at(NOW)).unwrap_err().code
        };
        assert_eq!(
            refused(serde_json::json!({"title": "FYI"}), "agents"),
            "invalid_params"
        );
        assert_eq!(
            refused(
                serde_json::json!({"actions": [{"id": "ok", "label": "OK"}]}),
                "agents"
            ),
            "invalid_params"
        );
        assert_eq!(
            refused(
                serde_json::json!({"title": "Go?", "actions": [{"id": "ok"}]}),
                "agents"
            ),
            "invalid_params"
        );
        assert_eq!(
            refused(serde_json::json!(["not", "a", "card"]), "agents"),
            "invalid_params"
        );
        assert_eq!(refused(card.clone(), "../etc"), "invalid_params");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answer_the_asker_cannot_take_closes_the_card_with_why() {
        let dir = temp_dir("asker-gone");
        let card = serde_json::json!({
            "title": "Deploy?",
            "actions": [{"id": "yes", "label": "Deploy"}],
            "input": "Note",
        });
        // No herdr session `nowhere` exists here (and under test the executable is the
        // test runner, which refuses the arguments): delivery fails either way.
        let asker =
            serde_json::json!({"session": "nowhere", "pane_id": "w9:p9", "agent": "jarvis"});
        let id = ask(&dir, "agents", card, Some(asker), at(NOW)).unwrap();
        let mut answer = params(&id, Some("yes"), Some("carefully"));
        answer.source = "agents".to_owned();
        let output = act(&dir, &answer, Duration::from_secs(10), at(NOW))
            .unwrap()
            .unwrap();
        assert!(
            output.starts_with("Not delivered: jarvis couldn't be reached"),
            "{output}"
        );
        let card_path = dir.join("agents").join(format!("{id}.json"));
        let card: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&card_path).unwrap()).unwrap();
        assert_eq!(card["outcome"], output.as_str());
        assert!(dir
            .join("agents")
            .join(format!("{id}{REPLY_SUFFIX}"))
            .exists());
        assert_eq!(
            answer_prompt("agents", &id, "Deploy?", Some("Deploy"), Some("carefully")),
            format!("[HerdrUp] The owner answered your question agents/{id} \"Deploy?\": Deploy. They wrote: \"carefully\"")
        );
        // Words alone on a card with choices: the asker is told no choice was picked.
        let again = ask(
            &dir,
            "agents",
            serde_json::json!({"title": "Deploy?", "actions": [{"id": "yes", "label": "Deploy"}]}),
            Some(serde_json::json!({"session": "nowhere", "pane_id": "w9:p9", "agent": "jarvis"})),
            at(NOW),
        )
        .unwrap();
        let mut words = params(&again, None, Some("wait for the fix"));
        words.source = "agents".to_owned();
        assert!(act(&dir, &words, Duration::from_secs(10), at(NOW))
            .unwrap()
            .is_some_and(|output| output.starts_with("Not delivered")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
