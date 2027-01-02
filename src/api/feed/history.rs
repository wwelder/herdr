//! A card's history: the steps its publisher lists in the card's own optional `history`
//! field, for the owner to read what happened around the question.
//!
//! herdr keeps no history of its own and decides nothing from this one. The card is the
//! publisher's, written whole, so its history is as current, and in the order, the publisher
//! wrote it. `feed.list` serves the steps it can show in [`FeedCardInfo::history`], in that
//! order, and says what it left out in [`FeedCardInfo::history_error`]. What herdr knows
//! itself, each answer and its receipt, is already listed beside the card, and a kept answer
//! carries the card as the owner answered it, with the history it had then. An answer in
//! receipt mode whose card its publisher still keeps under the generation answered has that
//! card's history instead, as current as the publisher wrote it: a step written after the
//! answer, such as one that answers the owner's message (`re`), shows on the answer.
//!
//! A step is `{"at": RFC 3339, "kind": short lowercase word, "text"?: ..., "by"?: ...,
//! "generation"?: the receipt_generation of the question it is about, "re"?: the token of
//! the owner's message it answers}`. Unknown fields are
//! skipped unread. A publisher keeps its list short: the card stays within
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
/// What JSON takes as space between its tokens.
const SPACE: [char; 4] = [' ', '\t', '\n', '\r'];
/// What a card that is no JSON object says.
const NO_OBJECT: &str = "the card can't be read as a JSON object";

/// The steps of the history in the card text `card` that herdr serves, in the publisher's
/// order, and why it left any out. A card without `history` has none and nothing to say.
///
/// herdr reads nothing of the card but its `history`, and each step on its own: the rest of
/// the card, and of a step, is skipped unread whatever it holds, and a step that can't be
/// read leaves out only itself.
pub(super) fn of(card: &str) -> (Vec<FeedHistoryStep>, Option<String>) {
    let list = match history_of(card) {
        Ok(None) => return (Vec::new(), None),
        Ok(Some(list)) => list,
        Err(why) => return (Vec::new(), Some(why.to_owned())),
    };
    if list == "null" {
        return (Vec::new(), None);
    }
    let Some(items) = items_of(list) else {
        return (Vec::new(), Some("history is not a list".to_owned()));
    };
    let mut steps = Vec::new();
    let mut skipped = 0usize;
    let mut first_skipped = None;
    for (index, item) in items.iter().enumerate() {
        match step(item) {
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
            "{skipped} of {} steps can't be shown (the first, {first})",
            items.len()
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

/// The card text `card` without its `history`, every other field as its publisher wrote it;
/// none when it has none, or is no JSON object.
pub(super) fn without(card: &str) -> Option<String> {
    let mut kept = Vec::new();
    let mut found = false;
    fields(card, |key, value| {
        if is_history(key) {
            found = true;
        } else {
            kept.push(format!("{key}:{value}"));
        }
        Ok(())
    })
    .ok()?;
    found.then(|| format!("{{{}}}", kept.join(",")))
}

/// The text of the card's `history` value, none when it has none, or why it can't be told.
fn history_of(card: &str) -> Result<Option<&str>, &'static str> {
    let mut history = None;
    fields(card, |key, value| {
        if is_history(key) && history.replace(value).is_some() {
            return Err("history is given more than once");
        }
        Ok(())
    })?;
    Ok(history)
}

/// A key that can't be decoded is no `history`.
fn is_history(key: &str) -> bool {
    serde_json::from_str::<String>(key).is_ok_and(|key| key == "history")
}

/// Calls `each` with the text of every field's key and value of the JSON object `card`, in
/// order, until it fails.
fn fields<'a>(
    card: &'a str,
    mut each: impl FnMut(&'a str, &'a str) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let mut rest = token(card, '{').ok_or(NO_OBJECT)?;
    if let Some(after) = token(rest, '}') {
        rest = after;
    } else {
        loop {
            let (key, after) = value(rest)
                .filter(|(key, _)| key.starts_with('"'))
                .ok_or(NO_OBJECT)?;
            let (found, after) = value(token(after, ':').ok_or(NO_OBJECT)?).ok_or(NO_OBJECT)?;
            each(key, found)?;
            if let Some(next) = token(after, ',') {
                rest = next;
            } else {
                rest = token(after, '}').ok_or(NO_OBJECT)?;
                break;
            }
        }
    }
    if rest.trim_start_matches(SPACE).is_empty() {
        Ok(())
    } else {
        Err(NO_OBJECT)
    }
}

/// The texts of the items of the JSON list `list`; none when it is no list.
fn items_of(list: &str) -> Option<Vec<&str>> {
    let mut rest = token(list, '[')?;
    let mut items = Vec::new();
    if let Some(after) = token(rest, ']') {
        rest = after;
    } else {
        loop {
            let (item, after) = value(rest)?;
            items.push(item);
            if let Some(next) = token(after, ',') {
                rest = next;
            } else {
                rest = token(after, ']')?;
                break;
            }
        }
    }
    rest.trim_start_matches(SPACE).is_empty().then_some(items)
}

/// The text of the JSON value that `text` starts with, after any space, and what follows it.
/// serde_json skips it unread, so whatever it holds (a number past a float, deep nesting, a
/// lone UTF-16 surrogate) it is one whole value; none when `text` starts with none.
fn value(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start_matches(SPACE);
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<IgnoredAny>();
    values.next()?.ok()?;
    let end = values.byte_offset();
    Some((text.get(..end)?, text.get(end..)?))
}

/// What follows the token `token` that `text` starts with, after any space.
fn token(text: &str, token: char) -> Option<&str> {
    text.trim_start_matches(SPACE).strip_prefix(token)
}

/// The fields of a step herdr reads; others are skipped unread.
#[derive(Default)]
struct Step {
    at: Field,
    kind: Field,
    text: Field,
    by: Field,
    generation: Field,
    re: Field,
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
    Re,
    #[serde(other)]
    Other,
}

/// One step, the text of one item of the list, checked, or why it can't be shown.
fn step(item: &str) -> Result<FeedHistoryStep, String> {
    // A list's items would be read as the fields, in order.
    if !item.starts_with('{') {
        return Err("not an object".to_owned());
    }
    let step =
        serde_json::from_str::<Step>(item).map_err(|err| format!("it can't be read ({err})"))?;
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
        .is_some_and(|by| by.trim().is_empty() || by.chars().count() > MAX_BY_CHARS)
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
    let re = text(step.re, "re")?;
    if re
        .as_deref()
        .is_some_and(|re| !super::messages::is_token(re))
    {
        return Err("`re` is not a message's token".to_owned());
    }
    Ok(FeedHistoryStep {
        at,
        kind,
        text: text_of_step,
        by,
        generation,
        re,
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

impl<'de> Deserialize<'de> for Step {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StepVisitor;
        impl<'de> Visitor<'de> for StepVisitor {
            type Value = Step;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a step")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Step, A::Error> {
                let mut step = Step::default();
                // Which of `at`, `kind`, `text`, `by`, `generation` and `re` came already.
                let mut given = [false; 6];
                while let Some(key) = map.next_key::<Key>()? {
                    let (field, name, index) = match key {
                        Key::At => (&mut step.at, "at", 0),
                        Key::Kind => (&mut step.kind, "kind", 1),
                        Key::Text => (&mut step.text, "text", 2),
                        Key::By => (&mut step.by, "by", 3),
                        Key::Generation => (&mut step.generation, "generation", 4),
                        Key::Re => (&mut step.re, "re", 5),
                        Key::Other => {
                            map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                    };
                    *field = map.next_value::<Field>()?;
                    if std::mem::replace(&mut given[index], true) {
                        step.twice.get_or_insert(name);
                    }
                }
                Ok(step)
            }
        }
        deserializer.deserialize_map(StepVisitor)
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
