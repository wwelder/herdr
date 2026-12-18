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

use serde_json::{Map, Value};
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

/// The steps of the history in the card text `card` that herdr serves, in the publisher's
/// order, and why it left any out. A card that isn't a JSON object, or has no `history`,
/// has none and nothing to say.
pub(super) fn of(card: &str) -> (Vec<FeedHistoryStep>, Option<String>) {
    let Ok(Value::Object(card)) = serde_json::from_str::<Value>(card) else {
        return (Vec::new(), None);
    };
    let list = match card.get("history") {
        None | Some(Value::Null) => return (Vec::new(), None),
        Some(Value::Array(list)) => list,
        Some(_) => return (Vec::new(), Some("history is not a list".to_owned())),
    };
    let mut steps = Vec::new();
    let mut skipped = 0usize;
    let mut first_skipped = None;
    for (index, value) in list.iter().enumerate() {
        match step(value) {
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
fn step(value: &Value) -> Result<FeedHistoryStep, String> {
    let Value::Object(step) = value else {
        return Err("not an object".to_owned());
    };
    let at = text(step, "at")?.ok_or("no `at`")?;
    let at = OffsetDateTime::parse(at, &Rfc3339)
        .map_err(|_| "`at` is not an RFC 3339 time".to_owned())?;
    // To the second, in UTC, so every client reads it alike. A time that can't be written so
    // (a year past 9999 or before 0 once in UTC) can't be shown.
    let at = at
        .checked_to_offset(UtcOffset::UTC)
        .and_then(|at| at.replace_nanosecond(0).ok())
        .and_then(|at| at.format(&Rfc3339).ok())
        .ok_or("`at` is out of range")?;
    let kind = text(step, "kind")?.ok_or("no `kind`")?;
    if !is_kind(kind) {
        return Err(format!(
            "`kind` is not a lowercase word of at most {MAX_KIND_BYTES} letters, digits, `_` or `-`"
        ));
    }
    let text_of_step = text(step, "text")?;
    if text_of_step.is_some_and(|text| text.chars().count() > MAX_TEXT_CHARS) {
        return Err(format!("`text` is longer than {MAX_TEXT_CHARS} characters"));
    }
    let by = text(step, "by")?;
    if by.is_some_and(|by| by.is_empty() || by.chars().count() > MAX_BY_CHARS) {
        return Err(format!(
            "`by` is empty or longer than {MAX_BY_CHARS} characters"
        ));
    }
    let generation = text(step, "generation")?;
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

/// The text field `key` of a step: none when absent or null.
fn text<'a>(step: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
    match step.get(key) {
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
