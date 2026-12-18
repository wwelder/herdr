//! `feed.changed`: the hint that something the Feed shows changed, so a client listing it
//! (HerdrUp) refreshes now rather than at its next poll. Owner-only, like the Feed itself, and
//! never relayed from a peer.
//!
//! herdr announces its own writes as they succeed ([`announce`]): an answer, a message, a
//! receipt, read marks, a request, a card it asked. Everything else is seen by a watcher
//! ([`start`]) that looks every [`WATCH`] at what each source's folder holds: the name, size,
//! time and version ([`crate::platform::file_version`]) of every card file there (one look
//! at each, far less than `feed.list` reads of them each time it lists), of its receipt-mode
//! marker, of herdr's folders in it and of its messages, and of the request store. A
//! publisher's write, fleet's rsync say, is announced within a look; so is what another
//! server sharing the Feed or herdr's own upkeep wrote. Nothing is read but names and times,
//! and nothing is written. The watcher's first look is announced as one from nothing, every
//! source changed, so what changed before it is never lost to a client that already listed.
//!
//! An event is a hint, never a count: one change may be announced twice (by herdr as it
//! writes, then by the watcher), and changes close together as one. A look says at most
//! [`CARDS_MAX`] cards of a source one by one, and past [`LOOK_MAX`] changes in all only which
//! sources changed, so a burst can't crowd other events out of the server's ring.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::receipts::{CARDS, MODE_MARKER, QUESTIONS, STORE as RECEIPTS};
use super::{messages, names, STATE_DIR};
use crate::api::schema::{EventData, EventEnvelope, EventKind, FeedChangeKind};
use crate::api::EventHub;

/// How often the watcher looks.
pub(super) const WATCH: Duration = Duration::from_secs(2);
/// The most cards of one source announced one by one for a look: past them, the source is.
const CARDS_MAX: usize = 20;
/// The most changes one look announces one by one: past them, each source that changed is
/// announced once, as a whole.
const LOOK_MAX: usize = 64;
/// The source a request's event names: a card's `from` names a request `owner/<request>`.
pub(crate) const OWNER: &str = "owner";

/// The `feed.changed` event for `kind` of `source` (and card or request `id`).
pub(crate) fn event(source: &str, id: Option<&str>, kind: FeedChangeKind) -> EventEnvelope {
    EventEnvelope {
        event: EventKind::FeedChanged,
        data: EventData::FeedChanged {
            source: source.to_owned(),
            id: id.map(str::to_owned),
            kind,
        },
    }
}

/// Announces on `hub` that `kind` of `source` (and card or request `id`) changed.
pub(crate) fn announce(hub: &EventHub, source: &str, id: Option<&str>, kind: FeedChangeKind) {
    hub.push(event(source, id, kind));
}

/// A file's or folder's size, time and version, as one look saw it; none when it isn't there
/// or can't be seen.
type Stamp = Option<(u64, SystemTime, (u64, i64, i64))>;

fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((
        meta.len(),
        meta.modified().ok()?,
        crate::platform::file_version(&meta),
    ))
}

/// What one look saw of a source.
#[derive(Debug, Default, PartialEq, Eq)]
struct Source {
    /// Its card files (`<id>.json`, `<id>.reply.json`).
    files: HashMap<String, Stamp>,
    /// Its receipt-mode marker and herdr's folders in it: its answers, receipts and read
    /// marks.
    own: Vec<Stamp>,
    /// Its folder of the owner's messages.
    messages: Stamp,
}

/// What one look saw of the Feed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Look {
    sources: HashMap<String, Source>,
    requests: Stamp,
}

/// The card a file of a source's folder is, `<id>.json` or `<id>.reply.json`; none for any
/// other.
fn card_of(name: &str) -> Option<&str> {
    name.strip_suffix(super::REPLY_SUFFIX)
        .or_else(|| name.strip_suffix(".json"))
        .filter(|id| !id.is_empty())
}

/// Looks at the Feed's folder `feeds`, the message store `messages` and the request store
/// `requests`.
pub(super) fn look(feeds: &Path, messages_store: &Path, requests: &Path) -> Look {
    let mut sources = HashMap::new();
    for name in names(feeds) {
        let folder = feeds.join(&name);
        if !std::fs::metadata(&folder).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let files = names(&folder)
            .into_iter()
            .filter(|file| card_of(file).is_some())
            .map(|file| {
                let at = stamp(&folder.join(&file));
                (file, at)
            })
            .collect();
        let state = folder.join(STATE_DIR);
        let receipts = state.join(RECEIPTS);
        let own = vec![
            stamp(&folder.join(MODE_MARKER)),
            stamp(&state),
            stamp(&receipts),
            stamp(&receipts.join(QUESTIONS)),
            stamp(&receipts.join(CARDS)),
        ];
        let messages = stamp(&messages_store.join(messages::key(&name)));
        sources.insert(
            name,
            Source {
                files,
                own,
                messages,
            },
        );
    }
    Look {
        sources,
        requests: stamp(requests),
    }
}

/// What changed from look `was` to look `now`: each change once, by source, then card.
pub(super) fn changes(was: &Look, now: &Look) -> Vec<(String, Option<String>, FeedChangeKind)> {
    let mut found = Vec::new();
    let names: BTreeSet<&String> = was.sources.keys().chain(now.sources.keys()).collect();
    for name in names {
        let (Some(before), Some(after)) = (was.sources.get(name), now.sources.get(name)) else {
            // A source came or went.
            found.push((name.clone(), None, FeedChangeKind::Card));
            continue;
        };
        let files: BTreeSet<&String> = before.files.keys().chain(after.files.keys()).collect();
        let cards: BTreeSet<&str> = files
            .into_iter()
            .filter(|file| before.files.get(*file) != after.files.get(*file))
            .filter_map(|file| card_of(file))
            .collect();
        if cards.len() > CARDS_MAX {
            found.push((name.clone(), None, FeedChangeKind::Card));
        } else {
            found.extend(
                cards
                    .into_iter()
                    .map(|card| (name.clone(), Some(card.to_owned()), FeedChangeKind::Card)),
            );
        }
        if before.own != after.own {
            found.push((name.clone(), None, FeedChangeKind::State));
        }
        if before.messages != after.messages {
            found.push((name.clone(), None, FeedChangeKind::Message));
        }
    }
    if was.requests != now.requests {
        found.push((OWNER.to_owned(), None, FeedChangeKind::Request));
    }
    if found.len() > LOOK_MAX {
        let mut sources = BTreeSet::new();
        let mut requests = false;
        for (source, _, kind) in found {
            match kind {
                FeedChangeKind::Request => requests = true,
                _ => {
                    sources.insert(source);
                }
            }
        }
        found = sources
            .into_iter()
            .map(|source| (source, None, FeedChangeKind::Card))
            .collect();
        if requests {
            found.push((OWNER.to_owned(), None, FeedChangeKind::Request));
        }
    }
    found
}

/// The watcher's memory: what its last look saw.
#[derive(Default)]
struct Watcher {
    was: Look,
}

impl Watcher {
    /// A watcher that has not looked yet: its first look is announced as one from nothing
    /// ([`Look::default`]), since the server served before it and a client may have listed the
    /// Feed since.
    fn new() -> Self {
        Self::default()
    }

    /// Announces on `hub` what changed from the last look to `now`, and keeps `now`.
    fn step(&mut self, hub: &EventHub, now: Look) {
        for (source, id, kind) in changes(&self.was, &now) {
            announce(hub, &source, id.as_deref(), kind);
        }
        self.was = now;
    }
}

/// Starts the watcher on this server: every [`WATCH`], what changed since its last look is
/// announced on `hub` ([`Watcher`]).
pub(super) fn start(hub: EventHub) {
    let spawned = crate::thread_spawn::spawn_named("herdr-feed-watch", move || {
        let mut watcher = Watcher::new();
        loop {
            watcher.step(
                &hub,
                look(
                    &super::feeds_dir(),
                    &super::messages_dir(),
                    &super::requests_dir(),
                ),
            );
            std::thread::sleep(WATCH);
        }
    });
    if let Err(err) = spawned {
        tracing::warn!(error = %err, "failed to start the feed watcher");
    }
}

#[cfg(test)]
mod tests;
