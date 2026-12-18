//! A card's history: the steps its publisher lists in the card's own optional `history`
//! field, for the owner to read what happened around the question.
//!
//! herdr keeps no history of its own and decides nothing from this one. The card is the
//! publisher's, written whole, so its history is as current, and in the order, the publisher
//! wrote it. `feed.list` serves the steps it can show in [`FeedCardInfo::history`], in that
//! order, and says what it left out in [`FeedCardInfo::history_error`]. What herdr knows
//! itself, each answer and its receipt, is already listed beside the card, and a kept answer
//! carries the card as the owner answered it, with the history it had then.
//!
//! A step is `{"at": RFC 3339, "kind": short lowercase word, "text"?: ..., "by"?: ...,
//! "generation"?: the receipt_generation of the question it is about}`. Unknown fields are
//! ignored. A publisher keeps its list short: the card stays within
//! `CARD_MAX_BYTES` or it isn't served at all, and only the last [`MAX_STEPS`] steps are
//! served.
//!
//! [`FeedCardInfo::history`]: crate::api::schema::FeedCardInfo::history
//! [`FeedCardInfo::history_error`]: crate::api::schema::FeedCardInfo::history_error

use std::fmt;

use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

use super::is_name;
use crate::api::schema::FeedHistoryStep;

/// The most steps served for one card: its last ones.
const MAX_STEPS: usize = 100;
/// The longest `kind`, in bytes.
const MAX_KIND_BYTES: usize = 32;
/// The longest `text`, in characters.
const MAX_TEXT_CHARS: usize = 2000;
/// The longest `by`, in characters.
const MAX_BY_CHARS: usize = 64;

/// What of a card herdr reads for its history. Everything else is skipped unread, whatever
/// it holds, so the rest of the card, the publisher's own, never keeps its history from
/// being read.
#[derive(Deserialize)]
struct Card {
    #[serde(default)]
    history: Option<History>,
}

/// A card's `history`: its steps, or something that is no list.
enum History {
    Steps(Vec<Slot>),
    NotList,
}

/// One item of a card's `history`.
enum Slot {
    Step(Step),
    NotObject,
}

/// The fields of a step herdr reads; others are skipped unread.
#[derive(Default)]
struct Step {
    at: Field,
    kind: Field,
    text: Field,
    by: Field,
    generation: Field,
    /// A field the step gives more than once.
    twice: Option<&'static str>,
}

/// A field of a step, kept only when it is text: a wrong value leaves out its step alone.
#[derive(Default)]
enum Field {
    #[default]
    Absent,
    Text(String),
    NotText,
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "lowercase")]
enum Key {
    At,
    Kind,
    Text,
    By,
    Generation,
    #[serde(other)]
    Other,
}

/// The steps of the history in the card text `card` that herdr serves, in the publisher's
/// order, and why it left any out. A card without `history` has none and nothing to say.
///
/// Only what can't be decoded where herdr reads it keeps the whole history from being read
/// (a number past what a float holds in a step's own field, a lone UTF-16 surrogate there or
/// in a key of the card or of a step); `history_error` then says why.
pub(super) fn of(card: &str) -> (Vec<FeedHistoryStep>, Option<String>) {
    // Only an object: serde would read a list's items as the fields, in order.
    if !card
        .trim_start_matches([' ', '\t', '\n', '\r'])
        .starts_with('{')
    {
        return (
            Vec::new(),
            Some("the card can't be read as a JSON object".to_owned()),
        );
    }
    let list = match serde_json::from_str::<Card>(card) {
        Ok(Card { history: None }) => return (Vec::new(), None),
        Ok(Card {
            history: Some(History::NotList),
        }) => return (Vec::new(), Some("history is not a list".to_owned())),
        Ok(Card {
            history: Some(History::Steps(list)),
        }) => list,
        Err(err) => {
            return (
                Vec::new(),
                Some(format!("the card's history can't be read ({err})")),
            )
        }
    };
    let mut steps = Vec::new();
    let mut skipped = 0usize;
    let mut first_skipped = None;
    let total = list.len();
    for (index, slot) in list.into_iter().enumerate() {
        match step(slot) {
            Ok(step) => steps.push(step),
            Err(why) => {
                skipped += 1;
                first_skipped.get_or_insert_with(|| format!("step {}: {why}", index + 1));
            }
        }
    }
    let mut notes = Vec::new();
    if let Some(first) = first_skipped {
        notes.push(format!(
            "{skipped} of {total} steps can't be shown (the first, {first})"
        ));
    }
    if steps.len() > MAX_STEPS {
        notes.push(format!(
            "only the last {MAX_STEPS} of {} steps are shown",
            steps.len()
        ));
        steps.drain(..steps.len() - MAX_STEPS);
    }
    let error = (!notes.is_empty()).then(|| notes.join("; "));
    (steps, error)
}

/// One step, checked, or why it can't be shown.
fn step(slot: Slot) -> Result<FeedHistoryStep, String> {
    let Slot::Step(step) = slot else {
        return Err("not an object".to_owned());
    };
    if let Some(twice) = step.twice {
        return Err(format!("`{twice}` is given more than once"));
    }
    let at = text(step.at, "at")?.ok_or("no `at`")?;
    // The parser takes any byte between the date and the time; RFC 3339 takes `T`.
    if !matches!(at.as_bytes().get(10), Some(b'T' | b't')) {
        return Err("`at` is not an RFC 3339 time".to_owned());
    }
    let at = OffsetDateTime::parse(&at, &Rfc3339)
        .map_err(|_| "`at` is not an RFC 3339 time".to_owned())?;
    // To the second, in UTC, so every client reads it alike. A time that can't be written so
    // (a year past 9999 or before 0 once in UTC) can't be shown.
    let at = at
        .checked_to_offset(UtcOffset::UTC)
        .and_then(|at| at.replace_nanosecond(0).ok())
        .and_then(|at| at.format(&Rfc3339).ok())
        .ok_or("`at` is out of range")?;
    let kind = text(step.kind, "kind")?.ok_or("no `kind`")?;
    if !is_kind(&kind) {
        return Err(format!(
            "`kind` is not a lowercase word of at most {MAX_KIND_BYTES} letters, digits, `_` or `-`"
        ));
    }
    let text_of_step = text(step.text, "text")?;
    if text_of_step
        .as_deref()
        .is_some_and(|text| text.chars().count() > MAX_TEXT_CHARS)
    {
        return Err(format!("`text` is longer than {MAX_TEXT_CHARS} characters"));
    }
    let by = text(step.by, "by")?;
    if by
        .as_deref()
        .is_some_and(|by| by.is_empty() || by.chars().count() > MAX_BY_CHARS)
    {
        return Err(format!(
            "`by` is empty or longer than {MAX_BY_CHARS} characters"
        ));
    }
    let generation = text(step.generation, "generation")?;
    if generation
        .as_deref()
        .is_some_and(|generation| !is_name(generation))
    {
        return Err(
            "`generation` is not a receipt_generation (a plain identifier of up to 128 bytes)"
                .to_owned(),
        );
    }
    Ok(FeedHistoryStep {
        at,
        kind,
        text: text_of_step,
        by,
        generation,
    })
}

/// A text field of a step, `key`: none when absent or null.
fn text(field: Field, key: &str) -> Result<Option<String>, String> {
    match field {
        Field::Absent => Ok(None),
        Field::Text(text) => Ok(Some(text)),
        Field::NotText => Err(format!("`{key}` is not text")),
    }
}

impl<'de> Deserialize<'de> for History {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HistoryVisitor;
        impl<'de> Visitor<'de> for HistoryVisitor {
            type Value = History;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a list of steps")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<History, A::Error> {
                let mut slots = Vec::new();
                while let Some(slot) = seq.next_element::<Slot>()? {
                    slots.push(slot);
                }
                Ok(History::Steps(slots))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<History, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(History::NotList)
            }
            fn visit_bool<E>(self, _: bool) -> Result<History, E> {
                Ok(History::NotList)
            }
            fn visit_i64<E>(self, _: i64) -> Result<History, E> {
                Ok(History::NotList)
            }
            fn visit_u64<E>(self, _: u64) -> Result<History, E> {
                Ok(History::NotList)
            }
            fn visit_f64<E>(self, _: f64) -> Result<History, E> {
                Ok(History::NotList)
            }
            fn visit_str<E>(self, _: &str) -> Result<History, E> {
                Ok(History::NotList)
            }
        }
        deserializer.deserialize_any(HistoryVisitor)
    }
}

impl<'de> Deserialize<'de> for Slot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SlotVisitor;
        impl<'de> Visitor<'de> for SlotVisitor {
            type Value = Slot;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a step")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Slot, A::Error> {
                let mut step = Step::default();
                let mut given = Vec::new();
                while let Some(key) = map.next_key::<Key>()? {
                    let (field, name) = match key {
                        Key::At => (&mut step.at, "at"),
                        Key::Kind => (&mut step.kind, "kind"),
                        Key::Text => (&mut step.text, "text"),
                        Key::By => (&mut step.by, "by"),
                        Key::Generation => (&mut step.generation, "generation"),
                        Key::Other => {
                            map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                    };
                    *field = map.next_value::<Field>()?;
                    if given.contains(&name) {
                        step.twice.get_or_insert(name);
                    }
                    given.push(name);
                }
                Ok(Slot::Step(step))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Slot, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Slot::NotObject)
            }
            fn visit_unit<E>(self) -> Result<Slot, E> {
                Ok(Slot::NotObject)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Slot, E> {
                Ok(Slot::NotObject)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Slot, E> {
                Ok(Slot::NotObject)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Slot, E> {
                Ok(Slot::NotObject)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Slot, E> {
                Ok(Slot::NotObject)
            }
            fn visit_str<E>(self, _: &str) -> Result<Slot, E> {
                Ok(Slot::NotObject)
            }
        }
        deserializer.deserialize_any(SlotVisitor)
    }
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldVisitor;
        impl<'de> Visitor<'de> for FieldVisitor {
            type Value = Field;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("text")
            }
            fn visit_str<E>(self, text: &str) -> Result<Field, E> {
                Ok(Field::Text(text.to_owned()))
            }
            fn visit_string<E>(self, text: String) -> Result<Field, E> {
                Ok(Field::Text(text))
            }
            fn visit_unit<E>(self) -> Result<Field, E> {
                Ok(Field::Absent)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Field, E> {
                Ok(Field::NotText)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Field, E> {
                Ok(Field::NotText)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Field, E> {
                Ok(Field::NotText)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Field, E> {
                Ok(Field::NotText)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Field, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Field::NotText)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Field, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Field::NotText)
            }
        }
        deserializer.deserialize_any(FieldVisitor)
    }
}

/// A short lowercase word: a letter, then letters, digits, `_` or `-`.
fn is_kind(kind: &str) -> bool {
    kind.len() <= MAX_KIND_BYTES
        && kind
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_lowercase())
        && kind.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

#[cfg(test)]
mod tests;
