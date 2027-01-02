//! `feed.list_since`: the listing of `feed.list` as what changed since one the client has.
//!
//! A revision names the cards of a listing by what was served of them, so the same cards have
//! the same revision, whoever asks and also after a restart. To say what changed, herdr keeps
//! for its last listings one hash a card, in memory only: a revision it does not know, or no
//! longer, is answered with every card.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use sha2::{Digest as _, Sha256};

use super::history;
use crate::api::schema::{FeedCardInfo, FeedCardKey};

// ponytail: a device that missed more than this many changes reads every card once.
const KEPT: usize = 64;

/// The hash of everything served under each source and id. That can be two cards, a question
/// that waits and its publisher's own of the same name: they change, and are sent, together.
type Listed = BTreeMap<(String, String), [u8; 32]>;

/// The last listings served, oldest first.
#[derive(Default)]
pub(super) struct Listings(VecDeque<(String, Listed)>);

pub(super) static SERVED: Mutex<Listings> = Mutex::new(Listings(VecDeque::new()));

pub(super) struct Changes {
    pub revision: String,
    /// The client's revision, when `cards` and `gone` are what changed since it.
    pub since: Option<String>,
    pub cards: Vec<FeedCardInfo>,
    pub gone: Vec<FeedCardKey>,
}

/// Leaves out of each card's text its history, listed beside it.
pub(super) fn leave_history_out(cards: &mut [FeedCardInfo]) {
    for card in cards {
        if let Some(text) = card.card.as_deref().and_then(history::without) {
            card.card = Some(text);
        }
    }
}

impl Listings {
    /// What the client that has `known` needs to have `cards`.
    pub(super) fn changes(&mut self, mut cards: Vec<FeedCardInfo>, known: Option<&str>) -> Changes {
        leave_history_out(&mut cards);
        let listed = listed(&cards);
        let revision = revision(&listed);
        // After a restart none is kept, but the same cards still have the same revision.
        let before = known.and_then(|known| {
            if known == revision {
                return Some(listed.clone());
            }
            let (_, before) = self.0.iter().find(|(kept, _)| kept == known)?;
            Some(before.clone())
        });
        let mut gone = Vec::new();
        if let Some(before) = &before {
            cards.retain(|card| {
                let key = key(card);
                before.get(&key) != listed.get(&key)
            });
            gone = before
                .keys()
                .filter(|key| !listed.contains_key(*key))
                .map(|(source, id)| FeedCardKey {
                    source: source.clone(),
                    id: id.clone(),
                })
                .collect();
        }
        // Named now, so it is the last to be forgotten.
        self.0.retain(|(kept, _)| *kept != revision);
        self.0.push_back((revision.clone(), listed));
        while self.0.len() > KEPT {
            self.0.pop_front();
        }
        Changes {
            revision,
            since: before.and(known.map(str::to_owned)),
            cards,
            gone,
        }
    }
}

fn key(card: &FeedCardInfo) -> (String, String) {
    (card.source.clone(), card.id.clone())
}

fn listed(cards: &[FeedCardInfo]) -> Listed {
    let mut hashes: BTreeMap<(String, String), Vec<[u8; 32]>> = BTreeMap::new();
    for card in cards {
        let bytes = serde_json::to_vec(card).expect("a feed card serializes");
        hashes
            .entry(key(card))
            .or_default()
            .push(Sha256::digest(bytes).into());
    }
    hashes
        .into_iter()
        .map(|(key, mut hashes)| {
            hashes.sort_unstable();
            (key, Sha256::digest(hashes.concat()).into())
        })
        .collect()
}

/// The order the cards are listed in is not part of it: a client sorts them itself.
fn revision(listed: &Listed) -> String {
    let sorted: Vec<_> = listed.iter().collect();
    Sha256::digest(serde_json::to_vec(&sorted).expect("card hashes serialize"))
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(id: &str, text: &str) -> FeedCardInfo {
        FeedCardInfo {
            source: "fleet".into(),
            id: id.into(),
            card: Some(text.into()),
            revision: Some(super::super::revision(text)),
            ..Default::default()
        }
    }

    fn ids(cards: &[FeedCardInfo]) -> Vec<&str> {
        cards.iter().map(|card| card.id.as_str()).collect()
    }

    #[test]
    fn a_known_revision_is_answered_with_what_changed() {
        let mut served = Listings::default();
        let first = served.changes(
            vec![card("a", "{}"), card("b", "{}"), card("c", "{}")],
            None,
        );
        assert_eq!(ids(&first.cards), ["a", "b", "c"]);
        assert_eq!(first.since, None, "the whole listing");

        // Listed in another order: nothing to send.
        let same = vec![card("c", "{}"), card("a", "{}"), card("b", "{}")];
        let same = served.changes(same, Some(&first.revision));
        assert_eq!(same.revision, first.revision);
        assert_eq!(same.since.as_deref(), Some(first.revision.as_str()));
        assert!(same.cards.is_empty() && same.gone.is_empty());

        // `a` is read, `b` as it was, `c` gone, `d` new.
        let mut read = card("a", "{}");
        read.read = true;
        let now = vec![card("d", "{}"), read, card("b", "{}")];
        let changed = served.changes(now.clone(), Some(&first.revision));
        assert_eq!(ids(&changed.cards), ["d", "a"]);
        assert_eq!(changed.gone.len(), 1);
        assert_eq!(changed.gone[0].id, "c");
        assert_ne!(changed.revision, first.revision);

        // Another device still has the first listing, and one has nothing herdr knows.
        let other = served.changes(now.clone(), Some(&first.revision));
        assert_eq!(ids(&other.cards), ["d", "a"]);
        let unknown = served.changes(now.clone(), Some("unknown"));
        assert_eq!((unknown.since, unknown.cards.len()), (None, 3));

        // After a restart nothing is kept, but the same cards still are the same.
        let mut restarted = Listings::default();
        let after = restarted.changes(now.clone(), Some(&changed.revision));
        assert_eq!(after.since.as_deref(), Some(changed.revision.as_str()));
        assert!(after.cards.is_empty());
        let after = Listings::default().changes(now, Some(&first.revision));
        assert_eq!((after.since, after.cards.len()), (None, 3));
    }

    #[test]
    fn only_the_last_listings_are_kept() {
        let mut served = Listings::default();
        let first = served.changes(vec![card("a", "{}")], None).revision;
        for n in 0..KEPT {
            served.changes(vec![card("a", &format!("{{\"n\":{n}}}"))], None);
        }
        assert_eq!(served.0.len(), KEPT);
        let late = served.changes(vec![card("a", "[]")], Some(&first));
        assert_eq!((late.since, late.cards.len()), (None, 1));
    }

    #[test]
    fn two_cards_of_one_name_are_sent_together() {
        let mut served = Listings::default();
        let (asked, posted) = (card("a", "{}"), card("a", "[]"));
        let one = served.changes(vec![asked.clone()], None).revision;
        let two = served.changes(vec![posted, asked.clone()], Some(&one));
        assert_eq!(ids(&two.cards), ["a", "a"]);
        // The client has both by now: the one that stays is sent, so the other goes.
        let back = served.changes(vec![asked], Some(&two.revision));
        assert_eq!((ids(&back.cards), back.gone.len()), (vec!["a"], 0));
        assert_eq!(back.revision, one);
    }

    #[test]
    fn history_is_sent_once_and_the_rest_of_the_card_as_written() {
        let sent = |text: &str| {
            let sent = Listings::default().changes(vec![card("a", text)], None);
            assert_eq!(
                sent.cards[0].revision,
                Some(super::super::revision(text)),
                "the revision `feed.act_shown` takes stays the written card's"
            );
            sent.cards[0].card.clone().unwrap()
        };
        assert_eq!(
            sent(
                r#"{"title": "T", "big":12345678901234567890123, "history":[{"at":"x"}],"body":"caf\u00e9"}"#
            ),
            r#"{"title":"T","big":12345678901234567890123,"body":"caf\u00e9"}"#
        );
        // A field given twice stays so, and a key that can't be decoded stops nothing.
        assert_eq!(
            sent(r#"{"actions":[],"\ud800":1,"history":[],"actions":[1]}"#),
            r#"{"actions":[],"\ud800":1,"actions":[1]}"#
        );
        assert_eq!(sent(r#"{"history":[]}"#), "{}");
        for kept in [r#"{"title": "T"}"#, "[1]", "not json"] {
            assert_eq!(sent(kept), kept);
        }
    }
}
