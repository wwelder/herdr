//! `feed.list_since`: the listing of `feed.list` as what changed since one the client has.
//!
//! A revision names the cards of a listing by what was served of them, so the same cards have
//! the same revision, whoever asks and also after a restart. To say what changed, herdr keeps
//! for its last listings one hash a card, in memory only: a revision it does not know, or no
//! longer, is answered with every card.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Mutex;

use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};

use crate::api::schema::{FeedCardInfo, FeedCardKey};

// ponytail: a device that missed more than this many changes reads every card once.
const KEPT: usize = 64;

/// A card as listed: its source, its id and the hash of everything served of it.
type Listed = (String, String, [u8; 32]);

/// The last listings served, oldest first.
#[derive(Default)]
pub(super) struct Listings(VecDeque<(String, Vec<Listed>)>);

pub(super) static SERVED: Mutex<Listings> = Mutex::new(Listings(VecDeque::new()));

pub(super) struct Changes {
    pub revision: String,
    /// The client's revision, when `cards` and `gone` are what changed since it.
    pub since: Option<String>,
    pub cards: Vec<FeedCardInfo>,
    pub gone: Vec<FeedCardKey>,
}

impl Listings {
    /// What the client that has `known` needs to have `cards`.
    pub(super) fn changes(&mut self, cards: Vec<FeedCardInfo>, known: Option<&str>) -> Changes {
        let cards: Vec<FeedCardInfo> = cards.into_iter().map(history_once).collect();
        let listed: Vec<Listed> = cards
            .iter()
            .map(|card| (card.source.clone(), card.id.clone(), hash(card)))
            .collect();
        let revision = revision(&listed);
        let before = known.and_then(|known| {
            let (_, before) = self.0.iter().find(|(kept, _)| kept == known)?;
            Some((known.to_owned(), before.clone()))
        });
        // Named now, so it is the last to be forgotten.
        self.0.retain(|(kept, _)| *kept != revision);
        self.0.push_back((revision.clone(), listed.clone()));
        while self.0.len() > KEPT {
            self.0.pop_front();
        }
        let Some((since, before)) = before else {
            // The cards it has are these, though herdr restarted since.
            let same = known == Some(revision.as_str());
            return Changes {
                since: same.then(|| revision.clone()),
                revision,
                cards: if same { Vec::new() } else { cards },
                gone: Vec::new(),
            };
        };
        let had: HashSet<&Listed> = before.iter().collect();
        let keys: HashSet<(&str, &str)> = listed
            .iter()
            .map(|(source, id, _)| (source.as_str(), id.as_str()))
            .collect();
        Changes {
            revision,
            since: Some(since),
            cards: cards
                .into_iter()
                .zip(&listed)
                .filter(|(_, listed)| !had.contains(listed))
                .map(|(card, _)| card)
                .collect(),
            gone: before
                .iter()
                .filter(|(source, id, _)| !keys.contains(&(source.as_str(), id.as_str())))
                .map(|(source, id, _)| FeedCardKey {
                    source: source.clone(),
                    id: id.clone(),
                })
                .collect(),
        }
    }
}

/// The card without the `history` in its JSON, which it lists as `history`. Its other fields
/// keep their bytes; a card that is no JSON object, or has no history, stays as it is.
fn history_once(mut card: FeedCardInfo) -> FeedCardInfo {
    if let Some(text) = &card.card {
        if let Ok(mut fields) = serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(text) {
            if fields.remove("history").is_some() {
                card.card = serde_json::to_string(&fields).ok().or(card.card);
            }
        }
    }
    card
}

fn hash(card: &FeedCardInfo) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(card).expect("a feed card serializes")).into()
}

/// The order the cards are listed in is not part of it: a client sorts them itself.
fn revision(listed: &[Listed]) -> String {
    let mut sorted: Vec<&Listed> = listed.iter().collect();
    sorted.sort();
    let bytes = serde_json::to_vec(&sorted).expect("card hashes serialize");
    Sha256::digest(bytes)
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
    fn history_is_sent_once_and_the_rest_of_the_card_as_written() {
        let text = r#"{"title":"T","big":12345678901234567890123,"history":[{"at":"x"}],"body":"caf\u00e9"}"#;
        let sent = history_once(card("a", text));
        assert_eq!(
            sent.card.as_deref(),
            Some(r#"{"big":12345678901234567890123,"body":"caf\u00e9","title":"T"}"#)
        );
        assert_eq!(
            sent.revision,
            Some(super::super::revision(text)),
            "the revision `feed.act_shown` takes stays the written card's"
        );
        for kept in [r#"{"title": "T"}"#, "[1]", "not json"] {
            assert_eq!(history_once(card("a", kept)).card.as_deref(), Some(kept));
        }
    }
}
