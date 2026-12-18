//! Writing to a card's thread: a step on its timeline (`feed.trace`) and the owner's order
//! of a source's cards (`feed.order`). Both write only in herdr's own `.herdr/` of the
//! source, never a card.
use super::*;
use crate::api::schema::{FeedTraceEvent, FeedTraceParams};

fn failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// `feed.trace`: records a step on card `params.card` (`SOURCE/ID`). A step sent again with
/// the same `key` returns the one recorded, whatever has changed since.
pub(crate) fn trace(
    dir: &Path,
    params: &FeedTraceParams,
    now: OffsetDateTime,
) -> Result<(FeedTraceEvent, bool), ErrorBody> {
    let (source, id) = params
        .card
        .split_once('/')
        .filter(|(source, id)| {
            is_source_name(source) && is_card_name(id) && !id.ends_with(".reply")
        })
        .ok_or_else(|| error("invalid_params", "card must be SOURCE/ID"))?;
    let mut step = trace::checked(
        &params.kind,
        &params.text,
        &params.by,
        params.at.as_deref(),
        &params.meta,
        params.key.as_deref(),
        now,
    )?;
    if let Some(generation) = &params.generation {
        if !is_name(generation) {
            return Err(error("invalid_params", "generation must be a plain name"));
        }
    }
    let source_dir = dir.join(source);
    let not_found = || {
        error(
            "feed_card_not_found",
            format!("{source}/{id}: no card, answer or step is kept under this id"),
        )
    };
    if !source_dir.is_dir() {
        return Err(not_found());
    }
    // Under the timeline lock, after what the files say happened is recorded: the round is
    // bound and the step recorded with nothing in between.
    // What the round is bound by is what history was just recorded from.
    thread::touch(&source_dir, id, now, |log, files| {
        if let Some(found) = step.key.as_deref().and_then(|key| log.timeline.keyed(key)) {
            return Ok(Ok((log.timeline.projected(&found.event), true)));
        }
        if !thread::exists(files, &log.timeline) {
            return Ok(Err(not_found()));
        }
        let (round, target) = match thread::resolve_round(
            log,
            files,
            params.answer.as_deref(),
            params.generation.as_deref(),
        ) {
            Ok(found) => found,
            Err(refused) => return Ok(Err(refused)),
        };
        step.generation = round.generation;
        step.answer = round.answer;
        Ok(log.record(step, target, trace::Room::Publisher, None, now))
    })
    .map_err(failed)?
}

/// `feed.order`: the order the owner wants `source`'s cards in, top first, kept in its
/// `.herdr/` until the publisher takes it (a card's `work.order_at`, the `order_at` returned
/// here, to the nanosecond, so a newer drag in the same second still counts).
pub(crate) fn order(
    dir: &Path,
    source: &str,
    ids: &[String],
    now: OffsetDateTime,
) -> Result<String, ErrorBody> {
    if !is_source_name(source) {
        return Err(error("invalid_params", "source must be a plain file name"));
    }
    if ids.len() > MARK_MAX_CARDS || ids.iter().any(|id| !is_card_name(id)) {
        return Err(error(
            "invalid_params",
            format!("order takes at most {MARK_MAX_CARDS} plain card ids"),
        ));
    }
    let source_dir = dir.join(source);
    if !source_dir.is_dir() {
        return Err(error(
            "feed_card_not_found",
            format!("{source}: no such source"),
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<String> = ids
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .cloned()
        .collect();
    let state = source_dir.join(STATE_DIR);
    private_dir(&state)
        .and_then(|()| {
            with_lock(&state.join(".lock"), || {
                // Never older than the order it replaces, whatever the clock did.
                let previous = thread::read_order(&source_dir)
                    .order_at
                    .and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok());
                let at = match previous {
                    Some(previous) if previous >= now => {
                        previous + std::time::Duration::from_nanos(1)
                    }
                    _ => now,
                };
                let at = at.format(&Rfc3339).unwrap_or_else(|_| stamp(now));
                let order = thread::Order {
                    order: ids,
                    order_at: Some(at.clone()),
                    by: Some("owner".to_owned()),
                };
                write_private(
                    &state.join(thread::ORDER_FILE),
                    &serde_json::to_vec_pretty(&order)?,
                )?;
                Ok(at)
            })
        })
        .map_err(failed)
}
