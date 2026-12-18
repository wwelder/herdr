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

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;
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

/// What of a card herdr reads for its history: nothing else, so the rest of the card, the
/// publisher's own, never keeps a history from being read.
#[derive(Deserialize)]
struct Card<'a> {
    #[serde(default, borrow)]
    history: Option<&'a RawValue>,
}

/// The fields of a step herdr reads; others are ignored, whatever they hold.
#[derive(Deserialize)]
struct Step {
    #[serde(default)]
    at: Option<Value>,
    #[serde(default)]
    kind: Option<Value>,
    #[serde(default)]
    text: Option<Value>,
    #[serde(default)]
    by: Option<Value>,
    #[serde(default)]
    generation: Option<Value>,
}

/// The steps of the history in the card text `card` that herdr serves, in the publisher's
/// order, and why it left any out. A card without `history` has none and nothing to say.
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
    let history = match serde_json::from_str::<Card>(card) {
        Ok(Card { history: None }) => return (Vec::new(), None),
        Ok(Card {
            history: Some(history),
        }) => history,
        Err(err) => {
            return (
                Vec::new(),
                Some(format!("the card can't be read as a JSON object ({err})")),
            )
        }
    };
    // Each step on its own, so one that can't be read leaves the others shown.
    let Ok(list) = serde_json::from_str::<Vec<&RawValue>>(history.get()) else {
        return (Vec::new(), Some("history is not a list".to_owned()));
    };
    let mut steps = Vec::new();
    let mut skipped = 0usize;
    let mut first_skipped = None;
    for (index, raw) in list.iter().enumerate() {
        match step(raw) {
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
            list.len()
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
fn step(raw: &RawValue) -> Result<FeedHistoryStep, String> {
    // A list's items would be read as the fields, in order.
    if !raw.get().starts_with('{') {
        return Err("not an object".to_owned());
    }
    let step = serde_json::from_str::<Step>(raw.get())
        .map_err(|err| format!("it can't be read ({err})"))?;
    let at = text(step.at.as_ref(), "at")?.ok_or("no `at`")?;
    // The parser takes any byte between the date and the time; RFC 3339 takes `T`.
    if !matches!(at.as_bytes().get(10), Some(b'T' | b't')) {
        return Err("`at` is not an RFC 3339 time".to_owned());
    }
    let at = OffsetDateTime::parse(at, &Rfc3339)
        .map_err(|_| "`at` is not an RFC 3339 time".to_owned())?;
    // To the second, in UTC, so every client reads it alike. A time that can't be written so
    // (a year past 9999 or before 0 once in UTC) can't be shown.
    let at = at
        .checked_to_offset(UtcOffset::UTC)
        .and_then(|at| at.replace_nanosecond(0).ok())
        .and_then(|at| at.format(&Rfc3339).ok())
        .ok_or("`at` is out of range")?;
    let kind = text(step.kind.as_ref(), "kind")?.ok_or("no `kind`")?;
    if !is_kind(kind) {
        return Err(format!(
            "`kind` is not a lowercase word of at most {MAX_KIND_BYTES} letters, digits, `_` or `-`"
        ));
    }
    let text_of_step = text(step.text.as_ref(), "text")?;
    if text_of_step.is_some_and(|text| text.chars().count() > MAX_TEXT_CHARS) {
        return Err(format!("`text` is longer than {MAX_TEXT_CHARS} characters"));
    }
    let by = text(step.by.as_ref(), "by")?;
    if by.is_some_and(|by| by.is_empty() || by.chars().count() > MAX_BY_CHARS) {
        return Err(format!(
            "`by` is empty or longer than {MAX_BY_CHARS} characters"
        ));
    }
    let generation = text(step.generation.as_ref(), "generation")?;
    if generation.is_some_and(|generation| !is_name(generation)) {
        return Err(
            "`generation` is not a receipt_generation (a plain identifier of up to 128 bytes)"
                .to_owned(),
        );
    }
    Ok(FeedHistoryStep {
        at,
        kind: kind.to_owned(),
        text: text_of_step.map(str::to_owned),
        by: by.map(str::to_owned),
        generation: generation.map(str::to_owned),
    })
}

/// A text field of a step, `key`: none when absent or null.
fn text<'a>(value: Option<&'a Value>, key: &str) -> Result<Option<&'a str>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(format!("`{key}` is not text")),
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
