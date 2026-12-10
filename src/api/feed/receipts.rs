//! Managed answers: the owner's answer to a card in receipt mode, kept in
//! `<source>/.herdr/receipts/` until its asker records what happened. The legacy
//! answer-history pruner does not enter this store.
//!
//! A managed question is named by `(source, id, receipt_generation)`. herdr mints the
//! generation of every card it writes itself; a publisher in receipt mode writes its own
//! and changes it to ask again under the same id. An answer binds to that one
//! generation: listing, answering, `feed.reply` and recovery all compare it, so an old
//! answer never stands for a new question and a reply file left by one never hides
//! another.
//!
//! Each answer records the routes that hand it to its asker (the reply file, `on-reply`,
//! a pane prompt) and how far each got. The answer's delivery lock is held while its
//! routes run, so recovery never runs a route at the same time. A route that never
//! started, or failed before handing anything over, can run again; one that may have
//! reached the asker runs again only after an operator confirms it did not.
use super::*;
use crate::api::schema::{
    FeedDelivery, FeedDeliveryStage, FeedReceipt, FeedReceiptStatus, FeedRoute, FeedState,
};
use serde::Serialize;

const STORE: &str = "receipts";
const OVERDUE_SECS: i64 = 15 * 60;
const TEXT_MAX: usize = 8 * 1024;
const BY_MAX: usize = 256;
pub(super) const MISSING_GENERATION: &str = "This card can't be answered: its source is in receipt mode and the card has no receipt_generation (a plain identifier of up to 128 bytes, new for each question).";

#[derive(Serialize, Deserialize)]
pub(super) struct Saved {
    pub(super) source: String,
    id: String,
    answer: String,
    /// Orders reissued IDs even when two answers have the same displayed timestamp.
    sequence: u64,
    generation: String,
    /// The routes that hand this answer over, in order. None: the asker reads it with
    /// `feed.reply` (`feed ask --wait`).
    routes: Vec<FeedRoute>,
    pub(super) modified: SystemTime,
    card: String,
    reply: String,
}

impl Saved {
    fn overdue(&self, now: OffsetDateTime) -> bool {
        answer_time(&self.answer)
            .is_some_and(|at| now.unix_timestamp().saturating_sub(at) >= OVERDUE_SECS)
    }

    pub(super) fn info(
        &self,
        dir: &Path,
        now: OffsetDateTime,
        oldest: i64,
    ) -> Option<FeedCardInfo> {
        let source = dir.join(&self.source);
        let receipt = read_receipt(&source, &self.id, &self.answer);
        let state = match receipt.as_ref().map(|receipt| receipt.status) {
            Some(FeedReceiptStatus::Done) => {
                if receipt
                    .as_ref()
                    .and_then(|receipt| parse_stamp(&receipt.at))
                    .is_some_and(|at| at <= oldest)
                {
                    return None;
                }
                FeedState::Done
            }
            Some(FeedReceiptStatus::Failed) => FeedState::Failed,
            None if self.overdue(now) => FeedState::Overdue,
            None => FeedState::AnsweredWaiting,
        };
        let delivery = read_stages(&source, self);
        let delivery_error = matches!(state, FeedState::AnsweredWaiting | FeedState::Overdue)
            .then(|| delivery_problem(&delivery))
            .flatten();
        Some(FeedCardInfo {
            source: self.source.clone(),
            id: format!("{}/{}", self.id, self.answer),
            card: Some(self.card.clone()),
            reply: Some(self.reply.clone()),
            error: None,
            read: true,
            state,
            receipt,
            delivery_error,
            delivery,
        })
    }
}

pub(super) fn mode_enabled(source: &Path) -> bool {
    source.join(".receipt-mode").is_file()
}

pub(super) fn waiting_dir(source: &Path) -> PathBuf {
    store(source).join("questions")
}

pub(super) fn create_waiting_dir(source: &Path) -> std::io::Result<PathBuf> {
    private_dir(&source.join(STATE_DIR))?;
    private_dir(&store(source))?;
    let waiting = waiting_dir(source);
    private_dir(&waiting)?;
    Ok(waiting)
}

/// The valid generation a card's text declares.
fn card_generation(raw: &str) -> Option<String> {
    serde_json::from_str::<Card>(raw)
        .ok()?
        .generation()
        .map(str::to_owned)
}

/// The generation a reply file written for a managed answer says it answers.
fn reply_generation(raw: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(raw).ok()?["receipt_generation"]
        .as_str()
        .map(str::to_owned)
}

/// The generation of the card at `path`, when it is there and declares a valid one.
fn generation_at(path: &Path) -> Option<String> {
    card_generation(&read_capped(path).ok()?)
}

/// The publisher's card and a `feed ask --wait` question that may be live under `id`.
fn live_paths(source: &Path, id: &str) -> [PathBuf; 2] {
    [
        source.join(format!("{id}.json")),
        waiting_dir(source).join(format!("{id}.json")),
    ]
}

fn store(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(STORE)
}

fn path(source: &Path, id: &str, answer: &str, suffix: &str) -> PathBuf {
    store(source).join(format!("{answer}@{id}{suffix}"))
}

fn with_store_lock<T>(source: &Path, f: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    with_lock(&store(source).join(".lock"), f)
}

/// The answer's delivery lock: held while any of its routes runs.
fn delivery_lock(source: &Path, id: &str, answer: &str) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path(source, id, answer, ".lock"))
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

fn already_answered() -> ErrorBody {
    error("feed_already_answered", "this card was already answered")
}

fn read_saved(source: &Path, source_name: &str, id: &str, answer: &str) -> Option<Saved> {
    let value: Saved =
        serde_json::from_slice(&std::fs::read(path(source, id, answer, ".json")).ok()?).ok()?;
    (value.source == source_name
        && value.id == id
        && value.answer == answer
        && is_name(&value.generation)
        && answer_of(&value.reply).as_deref() == Some(answer))
    .then_some(value)
}

fn saved_keys(source: &Path) -> impl Iterator<Item = (String, String)> {
    names(&store(source)).into_iter().filter_map(|file| {
        let (answer, id) = file.strip_suffix(".json")?.split_once('@')?;
        answer_time(answer)?;
        Some((answer.to_owned(), id.to_owned()))
    })
}

fn saved_in<'a>(source: &'a Path, source_name: &'a str) -> impl Iterator<Item = Saved> + 'a {
    saved_keys(source).filter_map(move |(answer, id)| read_saved(source, source_name, &id, &answer))
}

pub(super) fn all(dir: &Path) -> Vec<Saved> {
    names(dir)
        .into_iter()
        .flat_map(|source| saved_in(&dir.join(&source), &source).collect::<Vec<_>>())
        .collect()
}

fn saved_for<'a>(
    source: &'a Path,
    source_name: &'a str,
    id: &'a str,
) -> impl Iterator<Item = Saved> + 'a {
    saved_keys(source)
        .filter(move |(_, saved_id)| saved_id == id)
        .filter_map(move |(answer, id)| read_saved(source, source_name, &id, &answer))
}

/// Binds the live cards in `found` to managed answers by `(source, id, generation)`.
/// A card whose generation has an answer is served as that answer instead. A reply file
/// that answers another generation of the same id is not this card's reply. An open
/// question in a receipt-mode source without a valid generation is served with an
/// error and is not counted, since it can't be answered.
pub(super) fn reconcile(
    dir: &Path,
    saved: &[Saved],
    found: &mut Vec<(SystemTime, FeedCardInfo)>,
    now: OffsetDateTime,
) {
    let mut receipt_mode = std::collections::HashMap::new();
    found.retain_mut(|(_, card)| {
        let generation = card.card.as_deref().and_then(card_generation);
        let token = card.reply.as_deref().and_then(answer_of);
        let mut stale = false;
        for saved in saved
            .iter()
            .filter(|saved| saved.source == card.source && saved.id == card.id)
        {
            let same_token = token.as_deref() == Some(saved.answer.as_str());
            match &generation {
                Some(generation) if *generation == saved.generation => return false,
                Some(_) => stale |= same_token,
                // A publisher rewrote its card without the generation; the reply file
                // still names the answer, which is served instead.
                None if same_token => return false,
                None => {}
            }
        }
        if let (Some(generation), Some(reply)) = (&generation, card.reply.as_deref()) {
            if stale || reply_generation(reply).is_some_and(|answered| answered != *generation) {
                card.reply = None;
            }
        }
        if generation.is_none()
            && waiting(card, now).is_some()
            && *receipt_mode
                .entry(card.source.clone())
                .or_insert_with(|| mode_enabled(&dir.join(&card.source)))
        {
            card.error = Some(MISSING_GENERATION.to_owned());
        }
        true
    });
}

/// The answer `feed.reply` returns for `source/id`: the one to the generation of the
/// card live under that id, or, with no card live, the newest. A live card without a
/// valid generation, or whose generation has no answer yet, has none.
pub(super) fn lookup(dir: &Path, source: &str, id: &str) -> Option<serde_json::Value> {
    if !is_name(source) || !is_name(id) {
        return None;
    }
    let source_dir = dir.join(source);
    let live = live_paths(&source_dir, id)
        .into_iter()
        .find(|path| path.exists());
    let generation = match live {
        Some(path) => Some(generation_at(&path)?),
        None => None,
    };
    saved_for(&source_dir, source, id)
        .filter(|saved| {
            generation
                .as_ref()
                .is_none_or(|current| *current == saved.generation)
        })
        .max_by_key(|saved| saved.sequence)
        .and_then(|saved| serde_json::from_str(&saved.reply).ok())
}

/// Whether this exact generation of `id` already has a managed answer. A previously
/// managed generation stays answered if the rollout marker is removed.
pub(super) fn already_committed(source: &Path, id: &str, generation: Option<&str>) -> bool {
    let Some(generation) = generation else {
        return false;
    };
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    saved_for(source, source_name, id).any(|saved| saved.generation == generation)
}

/// Whether the reply file text `existing` answers another generation of `id`: it says so
/// itself, or it carries the token of an answer to another generation.
fn stale_reply(
    source: &Path,
    source_name: &str,
    id: &str,
    generation: &str,
    existing: &str,
) -> bool {
    reply_generation(existing).is_some_and(|answered| answered != generation)
        || answer_of(existing).is_some_and(|token| {
            saved_for(source, source_name, id)
                .any(|saved| saved.answer == token && saved.generation != generation)
        })
}

/// One answer to commit: what `feed.act` checked and the routes it hands the answer to.
pub(super) struct NewAnswer<'a> {
    pub(super) card_path: &'a Path,
    pub(super) id: &'a str,
    pub(super) card: &'a str,
    pub(super) generation: &'a str,
    pub(super) answer: &'a str,
    pub(super) reply: &'a [u8],
    pub(super) routes: Vec<FeedRoute>,
}

/// Saves the owner's answer to a managed card, then hands it over by its routes. The
/// answer's delivery lock is taken before the answer exists and held until every route
/// has run, so recovery can never run one of them at the same time.
pub(super) fn answer(
    source: &Path,
    new: NewAnswer<'_>,
    now: OffsetDateTime,
    timeout: Duration,
) -> Result<Option<String>, ErrorBody> {
    private_dir(&source.join(STATE_DIR))
        .and_then(|()| private_dir(&store(source)))
        .map_err(write_failed)?;
    let (id, token, card_path) = (new.id, new.answer, new.card_path);
    let lock = delivery_lock(source, id, token).map_err(write_failed)?;
    lock.lock().map_err(write_failed)?;
    let saved = match commit(source, new, now) {
        Ok(saved) => saved,
        Err(refused) => {
            // No answer exists under this token, so nothing can be waiting on its lock.
            drop(lock);
            let _ = std::fs::remove_file(path(source, id, token, ".lock"));
            return Err(refused);
        }
    };
    if saved.routes.is_empty() {
        // The private question is done with. If this fails, the committed answer still
        // stands for it (same generation).
        let _ = std::fs::remove_file(card_path);
        return Ok(None);
    }
    let run = run_routes(source, &saved, timeout, now);
    if run.conflict {
        // Before anything was handed over, a server without receipts (or the publisher)
        // put another reply in place: that answer is the card's, so this one is withdrawn.
        for suffix in [".json", ".routes"] {
            std::fs::remove_file(path(source, &saved.id, &saved.answer, suffix))
                .map_err(write_failed)?;
        }
        drop(lock);
        let _ = std::fs::remove_file(path(source, &saved.id, &saved.answer, ".lock"));
        return Err(already_answered());
    }
    Ok(run.output)
}

/// Records the answer as the one to its `(source, id, generation)`, under the store lock,
/// before any route hands it over. A reply file left by an answer to another generation
/// of the same id is removed here, so it can't stand for this one.
fn commit(source: &Path, new: NewAnswer<'_>, now: OffsetDateTime) -> Result<Saved, ErrorBody> {
    let reply_path = source.join(format!("{}{REPLY_SUFFIX}", new.id));
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    with_store_lock(source, || {
        let modified = std::fs::metadata(new.card_path)?.modified()?;
        if already_committed(source, new.id, Some(new.generation)) {
            return Ok(Err(already_answered()));
        }
        if !read_capped(new.card_path).is_ok_and(|text| text == new.card) {
            return Ok(Err(error(
                "feed_card_changed",
                "the card changed before the answer was saved",
            )));
        }
        if new.routes.contains(&FeedRoute::Mirror) && reply_path.try_exists()? {
            let existing = String::from_utf8_lossy(&std::fs::read(&reply_path)?).into_owned();
            if !stale_reply(source, source_name, new.id, new.generation, &existing) {
                return Ok(Err(already_answered()));
            }
            std::fs::remove_file(&reply_path)?;
        }
        prune(source, source_name, now);
        let record = Saved {
            source: source_name.to_owned(),
            id: new.id.to_owned(),
            answer: new.answer.to_owned(),
            generation: new.generation.to_owned(),
            routes: new.routes,
            sequence: saved_for(source, source_name, new.id)
                .map(|saved| saved.sequence)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
            modified,
            card: new.card.to_owned(),
            reply: String::from_utf8_lossy(new.reply).into_owned(),
        };
        write_private(
            &path(source, new.id, new.answer, ".json"),
            &serde_json::to_vec(&record)?,
        )?;
        Ok(Ok(record))
    })
    .map_err(write_failed)?
}

/// How each route of an answer got on: `<answer>@<id>.routes`, written only by the holder
/// of the answer's delivery lock. A route with no record never started. A record that
/// can't be read leaves every route uncertain, never pending.
fn read_stages(source: &Path, saved: &Saved) -> Vec<FeedDelivery> {
    let stored = match std::fs::read(path(source, &saved.id, &saved.answer, ".routes")) {
        Ok(bytes) => serde_json::from_slice::<Vec<FeedDelivery>>(&bytes).ok(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    };
    saved
        .routes
        .iter()
        .map(|&route| match &stored {
            Some(stored) => stored
                .iter()
                .find(|stage| stage.route == route)
                .cloned()
                .unwrap_or(FeedDelivery {
                    route,
                    stage: FeedDeliveryStage::Pending,
                    detail: None,
                    at: None,
                }),
            None => FeedDelivery {
                route,
                stage: FeedDeliveryStage::Uncertain,
                detail: Some("the delivery record can't be read".to_owned()),
                at: None,
            },
        })
        .collect()
}

fn write_stages(source: &Path, saved: &Saved, stages: &[FeedDelivery]) -> std::io::Result<()> {
    write_private(
        &path(source, &saved.id, &saved.answer, ".routes"),
        &serde_json::to_vec(stages)?,
    )
}

fn route_name(route: FeedRoute) -> &'static str {
    match route {
        FeedRoute::Mirror => "reply file",
        FeedRoute::Hook => "on-reply program",
        FeedRoute::Pane => "pane prompt",
    }
}

/// What the owner should know about the first route that has not completed.
fn delivery_problem(stages: &[FeedDelivery]) -> Option<String> {
    let stage = stages
        .iter()
        .find(|stage| stage.stage != FeedDeliveryStage::Delivered)?;
    let route = route_name(stage.route);
    let detail = stage
        .detail
        .as_deref()
        .map(|detail| format!(": {detail}"))
        .unwrap_or_default();
    Some(match stage.stage {
        FeedDeliveryStage::Pending => {
            format!("Answer saved; the {route} has not been handed over yet.")
        }
        FeedDeliveryStage::Started => format!(
            "Answer saved; the {route} started{} and has not finished.",
            stage
                .at
                .as_deref()
                .map(|at| format!(" at {at}"))
                .unwrap_or_default()
        ),
        FeedDeliveryStage::Failed => format!(
            "Answer saved; the {route} did not reach the asker{detail}. Retry with herdr feed recover."
        ),
        FeedDeliveryStage::Uncertain | FeedDeliveryStage::Delivered => format!(
            "Answer saved; the {route} may not have completed{detail}. Check with the asker before herdr feed recover --confirm-not-executed."
        ),
    })
}

/// How one attempt at a route ended.
enum Outcome {
    /// Handed over; what a hook printed or where a prompt went.
    Delivered(Option<String>),
    /// Nothing reached the asker: safe to try again.
    Failed(String),
    /// It may have reached the asker.
    Uncertain(String),
    /// Another reply file already stands beside the card.
    Conflict,
}

struct Run {
    stages: Vec<FeedDelivery>,
    output: Option<String>,
    conflict: bool,
}

/// Runs every route of `saved` that is not delivered, in order, stopping at the first
/// that does not complete: a hook may read the reply file, so it never runs before it.
/// A route's start is recorded before it runs; one whose start can't be recorded does
/// not run. The caller holds the answer's delivery lock.
fn run_routes(source: &Path, saved: &Saved, timeout: Duration, now: OffsetDateTime) -> Run {
    let mut stages = read_stages(source, saved);
    let mut run = Run {
        stages: Vec::new(),
        output: None,
        conflict: false,
    };
    for index in 0..stages.len() {
        if stages[index].stage == FeedDeliveryStage::Delivered {
            continue;
        }
        let route = stages[index].route;
        let before = stages[index].clone();
        stages[index] = FeedDelivery {
            route,
            stage: FeedDeliveryStage::Started,
            detail: None,
            at: Some(stamp(now)),
        };
        if let Err(err) = write_stages(source, saved, &stages) {
            stages[index] = before;
            run.output = Some(format!(
                "Answer saved; the {} was not started: {err}",
                route_name(route)
            ));
            break;
        }
        let (stage, detail) = match run_route(source, saved, route, timeout) {
            Outcome::Delivered(output) => {
                run.output = output.clone();
                (FeedDeliveryStage::Delivered, output)
            }
            Outcome::Failed(why) => (FeedDeliveryStage::Failed, Some(why)),
            Outcome::Uncertain(why) => (FeedDeliveryStage::Uncertain, Some(why)),
            Outcome::Conflict => {
                // Only the first route can meet a reply that is not this answer's.
                run.conflict = index == 0;
                (
                    FeedDeliveryStage::Failed,
                    Some("another reply file already stands beside the card".to_owned()),
                )
            }
        };
        stages[index].stage = stage;
        stages[index].detail = detail.map(|detail| tail(&detail));
        if let Err(err) = write_stages(source, saved, &stages) {
            // The route stays recorded as started, so recovery treats it as uncertain.
            tracing::warn!(error = %err, "feed: couldn't record how an answer's delivery ended");
        }
        if stage != FeedDeliveryStage::Delivered {
            run.output = delivery_problem(&stages);
            break;
        }
    }
    run.stages = stages;
    run
}

fn run_route(source: &Path, saved: &Saved, route: FeedRoute, timeout: Duration) -> Outcome {
    let card_path = source.join(format!("{}.json", saved.id));
    let gone = || {
        Outcome::Failed(
            "the card is no longer live under the generation this answer was given to".to_owned(),
        )
    };
    match route {
        FeedRoute::Mirror => {
            if generation_at(&card_path).as_deref() != Some(saved.generation.as_str()) {
                return gone();
            }
            let reply_path = source.join(format!("{}{REPLY_SUFFIX}", saved.id));
            match std::fs::read(&reply_path) {
                Ok(existing) => {
                    return if answer_of(&String::from_utf8_lossy(&existing)).as_deref()
                        == Some(saved.answer.as_str())
                    {
                        Outcome::Delivered(None)
                    } else {
                        Outcome::Conflict
                    };
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Outcome::Failed(err.to_string()),
            }
            match write_once(&reply_path, saved.reply.as_bytes()) {
                Ok(()) => Outcome::Delivered(None),
                Err(err) if err.code == "feed_already_answered" => Outcome::Conflict,
                Err(err) => Outcome::Failed(err.message),
            }
        }
        FeedRoute::Hook => {
            if generation_at(&card_path).as_deref() != Some(saved.generation.as_str()) {
                return gone();
            }
            match run_handler(
                &source.join("on-reply"),
                &card_path,
                saved.reply.as_bytes(),
                timeout,
            ) {
                Ok(output) => Outcome::Delivered(output),
                Err(failed) if !failed.started => Outcome::Failed(failed.why),
                Err(failed) => Outcome::Uncertain(failed.why),
            }
        }
        FeedRoute::Pane => {
            let Ok(card) = serde_json::from_str::<Card>(&saved.card) else {
                return Outcome::Failed("the saved card can't be read".to_owned());
            };
            let Some(asker) = &card.asker else {
                return Outcome::Failed("the card names no asking pane".to_owned());
            };
            let reply: serde_json::Value = serde_json::from_str(&saved.reply).unwrap_or_default();
            let prompt = card_prompt(
                &saved.source,
                &saved.id,
                Some(&saved.answer),
                &card,
                reply["action"].as_str(),
                reply["text"].as_str(),
            );
            match deliver(asker, &prompt, timeout) {
                Ok(()) => Outcome::Delivered(Some(format!("Sent to {}", asker.name()))),
                Err(failed) if !failed.started => {
                    Outcome::Failed(format!("{} {}", asker.name(), failed.why))
                }
                Err(failed) => Outcome::Uncertain(format!("{} {}", asker.name(), failed.why)),
            }
        }
    }
}

/// `feed.recover`: runs again the routes of one managed answer that have not completed.
/// A route that never started or failed before handing anything over runs again; one
/// that was interrupted or may have reached the asker runs again only with `confirmed`,
/// after the operator checked that the asker did not act on it.
pub(crate) fn recover(
    dir: &Path,
    reference: &str,
    answer: &str,
    confirmed: bool,
    timeout: Duration,
    now: OffsetDateTime,
) -> Result<(Vec<FeedDelivery>, Option<String>), ErrorBody> {
    let (source, id) = reference
        .split_once('/')
        .filter(|(source, id)| is_name(source) && is_name(id))
        .ok_or_else(|| error("invalid_params", "card must be SOURCE/ID"))?;
    if !is_name(answer) {
        return Err(error("invalid_params", "an exact answer token is required"));
    }
    let source_dir = dir.join(source);
    let missing = || {
        error(
            "feed_answer_not_found",
            "no managed answer matches the card and token",
        )
    };
    if !store(&source_dir).is_dir() {
        return Err(missing());
    }
    let saved = read_saved(&source_dir, source, id, answer).ok_or_else(missing)?;
    if saved.routes.is_empty() {
        return Err(error(
            "feed_recovery_unavailable",
            "this answer has no delivery route: its asker reads it with herdr feed reply",
        ));
    }
    if read_receipt(&source_dir, id, answer)
        .is_some_and(|receipt| receipt.status == FeedReceiptStatus::Done)
    {
        return Err(error(
            "feed_recovery_unavailable",
            "the asker already recorded a done receipt for this answer",
        ));
    }
    let lock = delivery_lock(&source_dir, id, answer).map_err(write_failed)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(error(
                "feed_delivery_in_progress",
                "this answer is being handed over right now; try again when that finishes",
            ));
        }
        Err(std::fs::TryLockError::Error(err)) => return Err(write_failed(err)),
    }
    // Withdrawn while the lock was being taken.
    let saved = read_saved(&source_dir, source, id, answer).ok_or_else(missing)?;
    let stages = read_stages(&source_dir, &saved);
    let unsure: Vec<&str> = stages
        .iter()
        .filter(|stage| {
            matches!(
                stage.stage,
                FeedDeliveryStage::Started | FeedDeliveryStage::Uncertain
            )
        })
        .map(|stage| route_name(stage.route))
        .collect();
    if !unsure.is_empty() && !confirmed {
        return Err(error(
            "feed_delivery_uncertain",
            format!(
                "the {} may already have reached the asker; check that it did not act on this answer, then pass --confirm-not-executed",
                unsure.join(" and ")
            ),
        ));
    }
    if stages
        .iter()
        .all(|stage| stage.stage == FeedDeliveryStage::Delivered)
    {
        return Ok((stages, None));
    }
    let run = run_routes(&source_dir, &saved, timeout, now);
    if let Some(problem) = delivery_problem(&run.stages) {
        return Err(error("feed_delivery_failed", problem));
    }
    Ok((run.stages, run.output))
}

fn parse_stamp(at: &str) -> Option<i64> {
    Some(OffsetDateTime::parse(at, &Rfc3339).ok()?.unix_timestamp())
}

fn read_receipt(source: &Path, id: &str, answer: &str) -> Option<FeedReceipt> {
    let receipt: FeedReceipt =
        serde_json::from_str(&read_capped(&path(source, id, answer, ".receipt")).ok()?).ok()?;
    (valid(&receipt.text, TEXT_MAX)
        && valid(&receipt.by, BY_MAX)
        && parse_stamp(&receipt.at).is_some())
    .then_some(receipt)
}

pub(super) fn decorate_legacy(card: &mut FeedCardInfo, now: OffsetDateTime) {
    card.state = if card.reply.is_some() {
        FeedState::LegacyAnswered
    } else if waiting(card, now).is_some() {
        FeedState::Unanswered
    } else if card
        .card
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Card>(raw).ok())
        .is_some_and(|card| card.expired(now))
    {
        FeedState::Expired
    } else {
        FeedState::Informational
    };
}

pub(super) fn active(state: FeedState) -> bool {
    matches!(
        state,
        FeedState::AnsweredWaiting | FeedState::Overdue | FeedState::Failed
    )
}

/// Drops answers whose done receipt is older than [`ANSWERED_KEEP`], unless the card or
/// a reply file for that answer is still live (it would read as unanswered again).
fn prune(source: &Path, source_name: &str, now: OffsetDateTime) {
    let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
    for (answer, id) in saved_keys(source) {
        if !read_receipt(source, &id, &answer).is_some_and(|receipt| {
            receipt.status == FeedReceiptStatus::Done
                && parse_stamp(&receipt.at).is_some_and(|at| at <= oldest)
        }) {
            continue;
        }
        let Some(saved) = read_saved(source, source_name, &id, &answer) else {
            continue;
        };
        let same_live = live_paths(source, &id)
            .iter()
            .any(|live| generation_at(live).as_deref() == Some(saved.generation.as_str()));
        let live_token = std::fs::read_to_string(source.join(format!("{id}{REPLY_SUFFIX}")))
            .ok()
            .as_deref()
            .and_then(answer_of);
        if same_live || live_token.as_deref() == Some(answer.as_str()) {
            continue;
        }
        for suffix in [".json", ".receipt", ".routes", ".overdue", ".lock"] {
            let _ = std::fs::remove_file(path(source, &id, &answer, suffix));
        }
    }
}

fn valid(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max
}

pub(crate) fn record(
    dir: &Path,
    reference: &str,
    answer: &str,
    status: FeedReceiptStatus,
    text: &str,
    by: &str,
    now: OffsetDateTime,
) -> Result<FeedReceipt, ErrorBody> {
    let (source, id) = reference
        .split_once('/')
        .filter(|(source, id)| is_name(source) && is_name(id) && !id.ends_with(".reply"))
        .ok_or_else(|| error("invalid_params", "card must be SOURCE/ID"))?;
    if !is_name(answer) || !valid(text, TEXT_MAX) || !valid(by, BY_MAX) {
        return Err(error(
            "invalid_params",
            "answer, nonempty text (up to 8 KiB) and by (up to 256 bytes) are required",
        ));
    }
    let source_dir = dir.join(source);
    let absent = || {
        error(
            "feed_answer_not_found",
            "no managed answer matches the card and token",
        )
    };
    if !store(&source_dir).is_dir() {
        return Err(absent());
    }
    with_store_lock(&source_dir, || {
        if read_saved(&source_dir, source, id, answer).is_none() {
            return Ok(Err(absent()));
        }
        let receipt = FeedReceipt {
            status,
            text: text.trim().to_owned(),
            by: by.trim().to_owned(),
            at: stamp(now),
        };
        if let Some(previous) = read_receipt(&source_dir, id, answer) {
            if previous.status == status
                && previous.text == receipt.text
                && previous.by == receipt.by
            {
                return Ok(Ok(previous));
            }
            if previous.status == FeedReceiptStatus::Done {
                return Ok(Err(error(
                    "feed_already_done",
                    "the answer already has a done receipt",
                )));
            }
        }
        write_private(
            &path(&source_dir, id, answer, ".receipt"),
            &serde_json::to_vec(&receipt)?,
        )?;
        Ok(Ok(receipt))
    })
    .map_err(write_failed)?
}

pub(crate) fn claim_overdue(dir: &Path, now: OffsetDateTime) -> Vec<NewCard> {
    let mut claimed = Vec::new();
    for source in names(dir) {
        let source_dir = dir.join(&source);
        for (answer, id) in saved_keys(&source_dir) {
            let marker = path(&source_dir, &id, &answer, ".overdue");
            if answer_time(&answer)
                .is_none_or(|at| now.unix_timestamp().saturating_sub(at) < OVERDUE_SECS)
                || marker.exists()
                || read_receipt(&source_dir, &id, &answer).is_some()
            {
                continue;
            }
            let result = with_store_lock(&source_dir, || {
                let Some(saved) = read_saved(&source_dir, &source, &id, &answer) else {
                    return Ok(None);
                };
                if read_receipt(&source_dir, &id, &answer).is_some() {
                    return Ok(None);
                }
                match create_private(&marker, b"") {
                    Ok(()) => Ok(Some(saved.card)),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
                    Err(err) => Err(err),
                }
            });
            match result {
                Ok(Some(card)) => {
                    let body = serde_json::from_str::<Card>(&card)
                        .ok()
                        .map_or_else(String::new, |card| card.title.chars().take(200).collect());
                    claimed.push(NewCard {
                        source: source.clone(),
                        id: format!("{id}/{answer}"),
                        title: "你的回复 15 分钟未确认执行".to_owned(),
                        body,
                        urgent: false,
                        overdue_answer: Some(answer),
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "feed: couldn't claim the overdue reply alert")
                }
            }
        }
    }
    claimed
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CARD: &str =
        r#"{"title":"Ship?","receipt_generation":"g1","actions":[{"id":"yes","label":"Yes"}]}"#;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(crate::persist::gram::new_id());
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
    }

    fn answer(dir: &Path, source: &str, id: &str, at: OffsetDateTime) -> String {
        act(
            dir,
            &FeedActParams {
                source: source.into(),
                id: id.into(),
                action: Some("yes".into()),
                text: None,
            },
            HANDLER_TIMEOUT,
            at,
        )
        .unwrap();
        let reply = lookup(dir, source, id).unwrap();
        assert_eq!(reply["receipt_required"], true);
        reply["answer"].as_str().unwrap().to_owned()
    }

    #[test]
    fn receipt_states_outlive_publisher_cleanup_and_close_only_with_done() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("morning-brief");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let view = |at| list(dir, at).remove(0);
        assert_eq!(view(now()).state, FeedState::Unanswered);
        assert_eq!(pending_count(dir, now()), 1);
        let token = answer(dir, "morning-brief", "q", now());
        assert_eq!(view(now()).state, FeedState::AnsweredWaiting);
        assert_eq!(pending_count(dir, now()), 0);
        std::fs::remove_file(source.join("q.json")).unwrap();
        std::fs::remove_file(source.join("q.reply.json")).unwrap();

        let threshold = now() + Duration::from_secs(900);
        assert_eq!(
            view(threshold - Duration::from_secs(1)).state,
            FeedState::AnsweredWaiting
        );
        let overdue = view(threshold);
        assert_eq!(overdue.id, format!("q/{token}"));
        assert_eq!(overdue.state, FeedState::Overdue);
        assert!(overdue.read);
        assert_eq!(lookup(dir, "morning-brief", "q").unwrap()["answer"], token);

        let much_later = threshold + ANSWERED_KEEP;
        assert_eq!(view(much_later).state, FeedState::Overdue);
        let record_at =
            |status, text, at| record(dir, "morning-brief/q", &token, status, text, "worker", at);
        let failed =
            record_at(FeedReceiptStatus::Failed, "Broker unavailable", much_later).unwrap();
        assert_eq!(view(much_later).state, FeedState::Failed);
        assert_eq!(view(much_later).receipt, Some(failed.clone()));
        assert_eq!(
            failed,
            record_at(
                FeedReceiptStatus::Failed,
                "Broker unavailable",
                much_later + Duration::from_secs(1)
            )
            .unwrap()
        );
        assert!(claim_overdue(dir, much_later).is_empty());

        let done = record_at(
            FeedReceiptStatus::Done,
            "Placed, reference test-1",
            much_later,
        )
        .unwrap();
        assert_eq!(view(much_later).state, FeedState::Done);
        assert_eq!(view(much_later).receipt, Some(done));
        assert_eq!(
            record_at(FeedReceiptStatus::Failed, "Never mind", much_later)
                .unwrap_err()
                .code,
            "feed_already_done"
        );
        assert_eq!(
            view(much_later + ANSWERED_KEEP - Duration::from_secs(1)).state,
            FeedState::Done
        );
        assert!(list(dir, much_later + ANSWERED_KEEP).is_empty());
    }

    #[test]
    fn receipt_requires_nonempty_evidence_and_the_exact_answer_when_an_id_is_reused() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("fleet");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let first = answer(dir, "fleet", "q", now());
        std::fs::remove_file(source.join("q.reply.json")).unwrap();
        std::fs::write(
            source.join("q.json"),
            CARD.replace("Ship?", "Ship the next one?")
                .replace("\"g1\"", "\"second\""),
        )
        .unwrap();
        assert!(lookup(dir, "fleet", "q").is_none());
        let second = answer(dir, "fleet", "q", now());
        assert_ne!(first, second);
        assert_eq!(lookup(dir, "fleet", "q").unwrap()["answer"], second);
        let apply = |reference, answer, text| {
            record(
                dir,
                reference,
                answer,
                FeedReceiptStatus::Done,
                text,
                "worker",
                now(),
            )
        };
        assert_eq!(
            apply("fleet/q", &first, "  ").unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            apply("../q", &first, "done").unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            apply("fleet/q", "../other", "done").unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            apply("fleet/other", &first, "done").unwrap_err().code,
            "feed_answer_not_found"
        );
        apply("fleet/q", &first, "Only the first").unwrap();
        let cards = list(dir, now());
        let current = cards
            .iter()
            .find(|card| card.id == format!("q/{second}"))
            .unwrap();
        assert_eq!(current.state, FeedState::AnsweredWaiting);
        assert_eq!(answer_of(current.reply.as_deref().unwrap()), Some(second));
        assert_eq!(
            cards
                .iter()
                .find(|card| card.id == format!("q/{first}"))
                .unwrap()
                .state,
            FeedState::Done
        );
    }

    #[test]
    fn one_overdue_claim_across_tickers_and_no_alert_for_legacy_expired_or_completed() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("seeding");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        for id in ["waiting", "done", "failed", "legacy"] {
            std::fs::write(source.join(format!("{id}.json")), CARD).unwrap();
        }
        let first = answer(dir, "seeding", "waiting", now());
        for (id, status) in [
            ("done", FeedReceiptStatus::Done),
            ("failed", FeedReceiptStatus::Failed),
        ] {
            let token = answer(dir, "seeding", id, now());
            record(
                dir,
                &format!("seeding/{id}"),
                &token,
                status,
                "Observed outcome",
                "judge",
                now(),
            )
            .unwrap();
        }
        std::fs::write(
            source.join("legacy.reply.json"),
            json!({
                "action": "yes", "at": stamp(now()), "answer": answer_id(now())
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            source.join("expired.json"),
            json!({
                "title": "Deadline", "input": "Yes?", "expires": stamp(now())
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(pending_count(dir, now()), 0);
        assert!(list(dir, now())
            .iter()
            .any(|card| card.state == FeedState::LegacyAnswered));
        assert!(list(dir, now())
            .iter()
            .any(|card| card.state == FeedState::Expired));
        assert!(claim_overdue(dir, now() + Duration::from_secs(899)).is_empty());
        std::fs::remove_file(source.join("waiting.reply.json")).unwrap();
        std::fs::remove_file(source.join("waiting.json")).unwrap();
        let threshold = now() + Duration::from_secs(900);
        let alerts = std::thread::scope(|scope| {
            let second = scope.spawn(|| claim_overdue(dir, threshold));
            let mut first = claim_overdue(dir, threshold);
            first.extend(second.join().unwrap());
            first
        });
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].id, format!("waiting/{first}"));
        assert_eq!(alerts[0].overdue_answer.as_deref(), Some(first.as_str()));
        assert!(claim_overdue(dir, threshold + Duration::from_secs(20)).is_empty());
        assert!(list(dir, threshold)
            .iter()
            .any(|card| card.state == FeedState::Overdue));
    }

    #[test]
    fn committed_snapshot_wins_over_a_missing_or_rewritten_mirror() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("fleet");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let token = answer(dir, "fleet", "q", now());
        let canonical = lookup(dir, "fleet", "q").unwrap();
        std::fs::write(
            source.join("q.reply.json"),
            json!({"answer": token, "action": "forged"}).to_string(),
        )
        .unwrap();
        assert_eq!(lookup(dir, "fleet", "q"), Some(canonical));
        assert_eq!(list(dir, now())[0].state, FeedState::AnsweredWaiting);
        std::fs::remove_file(source.join("q.reply.json")).unwrap();
        assert_eq!(list(dir, now()).len(), 1);
        assert_eq!(pending_count(dir, now()), 0);
        let params = FeedActParams {
            source: "fleet".into(),
            id: "q".into(),
            action: Some("yes".into()),
            text: None,
        };
        assert_eq!(
            act(dir, &params, HANDLER_TIMEOUT, now()).unwrap_err().code,
            "feed_already_answered"
        );
        let next = now() + ANSWERED_KEEP + Duration::from_secs(1);
        // Simulate a legacy server pruning history while answering another card.
        std::fs::remove_file(source.join(".receipt-mode")).unwrap();
        std::fs::write(source.join("q2.json"), CARD).unwrap();
        act(
            dir,
            &FeedActParams {
                id: "q2".into(),
                ..params
            },
            HANDLER_TIMEOUT,
            next,
        )
        .unwrap();
        let alerts = claim_overdue(dir, next);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].id, format!("q/{token}"));
    }

    #[cfg(unix)]
    #[test]
    fn blocking_ask_uses_only_the_server_reply_route() {
        use std::os::unix::fs::PermissionsExt;
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("source");
        std::fs::create_dir(&source).unwrap();
        let handler = source.join("on-reply");
        std::fs::write(&handler, "#!/bin/sh\ntouch called\n").unwrap();
        std::fs::set_permissions(&handler, std::fs::Permissions::from_mode(0o700)).unwrap();
        let id = ask_with_mode(
            dir,
            "source",
            serde_json::from_str(CARD).unwrap(),
            None,
            now(),
            true,
        )
        .unwrap();
        assert!(!source.join(format!("{id}.json")).exists());
        assert!(waiting_dir(&source).join(format!("{id}.json")).is_file());
        assert_eq!(pending_count(dir, now()), 1);
        let token = answer(dir, "source", &id, now());
        assert!(!source.join("called").exists());
        assert!(!source.join(format!("{id}{REPLY_SUFFIX}")).exists());
        assert!(!waiting_dir(&source).join(format!("{id}.json")).exists());
        assert_eq!(pending_count(dir, now()), 0);
        assert_eq!(lookup(dir, "source", &id).unwrap()["answer"], token);
    }

    #[test]
    fn done_live_card_does_not_reopen_after_prune() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("agents");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let token = answer(dir, "agents", "q", now());
        record(
            dir,
            "agents/q",
            &token,
            FeedReceiptStatus::Done,
            "done",
            "worker",
            now(),
        )
        .unwrap();
        let later = now() + ANSWERED_KEEP;
        prune(&source, "agents", later);
        assert!(list(dir, later).is_empty());
        assert!(claim_overdue(dir, later).is_empty());
        assert_eq!(pending_count(dir, later), 0);
        assert!(path(&source, "q", &token, ".receipt").is_file());
    }

    fn act_on(dir: &Path, source: &str, id: &str) -> Result<Option<String>, ErrorBody> {
        act(
            dir,
            &FeedActParams {
                source: source.into(),
                id: id.into(),
                action: Some("yes".into()),
                text: None,
            },
            HANDLER_TIMEOUT,
            now(),
        )
    }

    fn served(dir: &Path, id: &str) -> FeedCardInfo {
        list(dir, now())
            .into_iter()
            .find(|card| card.id == id)
            .unwrap_or_else(|| panic!("{id} is not listed"))
    }

    #[test]
    fn a_reused_id_binds_listing_answering_lookup_and_recovery_to_its_generation() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("fleet");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let first = answer(dir, "fleet", "q", now());
        let live_reply = source.join("q.reply.json");
        let mirror: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&live_reply).unwrap()).unwrap();
        assert_eq!(mirror["receipt_generation"], "g1");

        // A different question under the same id, without a generation: never covered by
        // the old answer, never answerable, never counted, and the old approval is not its.
        std::fs::remove_file(&live_reply).unwrap();
        std::fs::write(
            source.join("q.json"),
            r#"{"title":"Delete prod?","actions":[{"id":"yes","label":"Yes"}]}"#,
        )
        .unwrap();
        let unnamed = served(dir, "q");
        assert_eq!(unnamed.error.as_deref(), Some(MISSING_GENERATION));
        assert_eq!(unnamed.state, FeedState::Informational);
        assert_eq!(
            served(dir, &format!("q/{first}")).state,
            FeedState::AnsweredWaiting
        );
        assert_eq!(pending_count(dir, now()), 0);
        assert!(new_cards(dir, &dir.join("seen-unnamed"), now()).is_empty());
        assert!(lookup(dir, "fleet", "q").is_none());
        assert_eq!(
            act_on(dir, "fleet", "q").unwrap_err().code,
            "feed_card_invalid"
        );
        // Recovery can't put the old approval beside it either.
        std::fs::remove_file(path(&source, "q", &first, ".routes")).unwrap();
        assert_eq!(
            recover(dir, "fleet/q", &first, false, HANDLER_TIMEOUT, now())
                .unwrap_err()
                .code,
            "feed_delivery_failed"
        );
        assert!(!live_reply.exists());

        // Asked again under a new generation while the first answer's reply file is still
        // there: the stale file hides nothing and is replaced by the new answer.
        std::fs::write(&live_reply, mirror.to_string()).unwrap();
        std::fs::write(source.join("q.json"), CARD.replace("\"g1\"", "\"g2\"")).unwrap();
        let fresh = served(dir, "q");
        assert_eq!(fresh.state, FeedState::Unanswered);
        assert!(fresh.reply.is_none());
        assert_eq!(pending_count(dir, now()), 1);
        assert!(lookup(dir, "fleet", "q").is_none());
        let second = answer(dir, "fleet", "q", now());
        assert_ne!(first, second);
        assert_eq!(
            answer_of(&std::fs::read_to_string(&live_reply).unwrap()),
            Some(second.clone())
        );
        assert_eq!(lookup(dir, "fleet", "q").unwrap()["answer"], second);

        // An edit that keeps the generation is the same question: it stays answered.
        std::fs::write(
            source.join("q.json"),
            CARD.replace("\"g1\"", "\"g2\"")
                .replace("Ship?", "Ship it now?"),
        )
        .unwrap();
        assert_eq!(pending_count(dir, now()), 0);
        assert_eq!(
            act_on(dir, "fleet", "q").unwrap_err().code,
            "feed_already_answered"
        );
        // A refused answer leaves no delivery lock behind.
        assert!(!names(&store(&source))
            .iter()
            .any(|name| name.ends_with(".lock")
                && !name.contains(&first)
                && !name.contains(&second)));

        // The question asked again under a new generation is pushed as a new card.
        let seen = dir.join("seen");
        assert!(
            new_cards(dir, &seen, now()).is_empty(),
            "the first look pushes no backlog"
        );
        std::fs::write(source.join("q.json"), CARD.replace("\"g1\"", "\"g4\"")).unwrap();
        std::fs::remove_file(&live_reply).unwrap();
        let pushed = new_cards(dir, &seen, now());
        assert_eq!(pushed.len(), 1);
        assert_eq!(pushed[0].id, "q");
        assert!(new_cards(dir, &seen, now()).is_empty());

        // A reply file rewritten without its generation is still known by its token.
        std::fs::write(
            &live_reply,
            json!({"answer": first, "action": "yes"}).to_string(),
        )
        .unwrap();
        std::fs::write(source.join("q.json"), CARD.replace("\"g1\"", "\"g3\"")).unwrap();
        assert_eq!(pending_count(dir, now()), 1);
    }

    #[test]
    fn herdr_mints_the_generation_of_every_question_it_writes() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("agents");
        let mut card: serde_json::Value = serde_json::from_str(CARD).unwrap();
        card["receipt_generation"] = json!("job/42");
        let blocking = ask_with_mode(dir, "agents", card.clone(), None, now(), true).unwrap();
        let written: serde_json::Value = serde_json::from_slice(
            &std::fs::read(waiting_dir(&source).join(format!("{blocking}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(written["receipt_generation"], blocking.as_str());
        let token = answer(dir, "agents", &blocking, now());
        let reply = lookup(dir, "agents", &blocking).unwrap();
        assert_eq!(reply["answer"], token);
        assert_eq!(reply["receipt_generation"], blocking.as_str());
        let plain = ask(dir, "agents", card, None, now()).unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(source.join(format!("{plain}.json"))).unwrap())
                .unwrap();
        assert_eq!(written["receipt_generation"], plain.as_str());
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_routes_resume_only_when_nothing_can_run_twice() {
        use std::os::unix::fs::PermissionsExt;
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("seeding");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let handler = source.join("on-reply");
        let install = |script: &str| {
            std::fs::write(&handler, script).unwrap();
            std::fs::set_permissions(&handler, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        // The hook needs the reply file, so it must never run before it.
        install("#!/bin/sh\ntest -f \"${1%.json}.reply.json\" || exit 3\necho run >> runs\necho handled\n");
        let runs =
            || std::fs::read_to_string(source.join("runs")).map_or(0, |text| text.lines().count());

        // The server stopped right after saving the answer: no route started.
        create_waiting_dir(&source).unwrap();
        let card_text = std::fs::read_to_string(source.join("q.json")).unwrap();
        let token = answer_id(now());
        let reply = json!({
            "action": "yes", "at": stamp(now()), "answer": token,
            "receipt_required": true, "receipt_generation": "g1",
        })
        .to_string();
        let saved = commit(
            &source,
            NewAnswer {
                card_path: &source.join("q.json"),
                id: "q",
                card: &card_text,
                generation: "g1",
                answer: &token,
                reply: reply.as_bytes(),
                routes: vec![FeedRoute::Mirror, FeedRoute::Hook],
            },
            now(),
        )
        .unwrap();
        let view = || served(dir, &format!("q/{token}"));
        assert_eq!(view().state, FeedState::AnsweredWaiting);
        assert!(view()
            .delivery
            .iter()
            .all(|stage| stage.stage == FeedDeliveryStage::Pending));
        assert!(view()
            .delivery_error
            .unwrap()
            .contains("has not been handed over"));
        assert_eq!(pending_count(dir, now()), 0);
        assert_eq!(
            act_on(dir, "seeding", "q").unwrap_err().code,
            "feed_already_answered"
        );
        let resume =
            |confirmed| recover(dir, "seeding/q", &token, confirmed, HANDLER_TIMEOUT, now());
        // Nothing started, so no confirmation is needed: both routes run, in order.
        let (stages, output) = resume(false).unwrap();
        assert!(stages
            .iter()
            .all(|stage| stage.stage == FeedDeliveryStage::Delivered));
        assert_eq!(output.as_deref(), Some("handled"));
        assert_eq!(runs(), 1);
        assert!(view().delivery_error.is_none());
        assert_eq!(
            resume(true).unwrap().1,
            None,
            "a delivered route never runs again"
        );
        assert_eq!(runs(), 1);

        // The server stopped while the hook ran: it may have acted.
        let mut stages = read_stages(&source, &saved);
        stages[1].stage = FeedDeliveryStage::Started;
        write_stages(&source, &saved, &stages).unwrap();
        assert!(view().delivery_error.unwrap().contains("started"));
        assert_eq!(resume(false).unwrap_err().code, "feed_delivery_uncertain");
        assert_eq!(runs(), 1);
        // While a delivery holds the answer, recovery stays out even when confirmed.
        let held = delivery_lock(&source, "q", &token).unwrap();
        held.lock().unwrap();
        assert_eq!(resume(true).unwrap_err().code, "feed_delivery_in_progress");
        drop(held);
        resume(true).unwrap();
        assert_eq!(runs(), 2);

        // A delivery record that can't be read is uncertain, never pending.
        std::fs::write(path(&source, "q", &token, ".routes"), b"{torn").unwrap();
        assert!(view()
            .delivery
            .iter()
            .all(|stage| stage.stage == FeedDeliveryStage::Uncertain));
        assert_eq!(resume(false).unwrap_err().code, "feed_delivery_uncertain");

        // A hook that started and failed may have acted; one that can't start did not.
        std::fs::write(source.join("r.json"), CARD).unwrap();
        install("#!/bin/sh\necho run >> runs\necho broker down >&2\nexit 1\n");
        let failed = answer(dir, "seeding", "r", now());
        assert_eq!(runs(), 3);
        let hook = served(dir, &format!("r/{failed}")).delivery[1].clone();
        assert_eq!(hook.stage, FeedDeliveryStage::Uncertain);
        assert!(hook.detail.unwrap().contains("broker down"));
        let resume_r =
            |confirmed| recover(dir, "seeding/r", &failed, confirmed, HANDLER_TIMEOUT, now());
        assert_eq!(resume_r(false).unwrap_err().code, "feed_delivery_uncertain");
        std::fs::remove_file(&handler).unwrap();
        assert_eq!(resume_r(true).unwrap_err().code, "feed_delivery_failed");
        assert_eq!(
            served(dir, &format!("r/{failed}")).delivery[1].stage,
            FeedDeliveryStage::Failed
        );
        install("#!/bin/sh\necho run >> runs\n");
        resume_r(false).unwrap();
        assert_eq!(runs(), 4);

        // Once the asker reports done there is nothing left to deliver.
        record(
            dir,
            "seeding/q",
            &token,
            FeedReceiptStatus::Done,
            "Approved draft posted",
            "judge",
            now(),
        )
        .unwrap();
        assert_eq!(resume(true).unwrap_err().code, "feed_recovery_unavailable");
    }

    #[test]
    fn a_prompt_that_may_have_reached_its_pane_is_not_repeated_without_confirmation() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("agents");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        // Under test the executable is the test runner, which refuses the prompt command
        // after it started: the prompt may have gone in.
        let asker = json!({"session": "nowhere", "pane_id": "w9:p9", "agent": "jarvis"});
        let id = ask(
            dir,
            "agents",
            serde_json::from_str(CARD).unwrap(),
            Some(asker),
            now(),
        )
        .unwrap();
        let output = act_on(dir, "agents", &id).unwrap().unwrap();
        assert!(
            output.contains("pane prompt may not have completed"),
            "{output}"
        );
        let token = lookup(dir, "agents", &id).unwrap()["answer"]
            .as_str()
            .unwrap()
            .to_owned();
        let card = served(dir, &format!("{id}/{token}"));
        assert_eq!(
            card.delivery
                .iter()
                .map(|stage| (stage.route, stage.stage))
                .collect::<Vec<_>>(),
            vec![
                (FeedRoute::Mirror, FeedDeliveryStage::Delivered),
                (FeedRoute::Pane, FeedDeliveryStage::Uncertain)
            ]
        );
        assert!(card
            .delivery_error
            .unwrap()
            .contains("--confirm-not-executed"));
        assert_eq!(
            recover(
                dir,
                &format!("agents/{id}"),
                &token,
                false,
                HANDLER_TIMEOUT,
                now()
            )
            .unwrap_err()
            .code,
            "feed_delivery_uncertain"
        );
        let prompt = card_prompt(
            "agents",
            &id,
            Some(&token),
            &serde_json::from_str(CARD).unwrap(),
            Some("yes"),
            None,
        );
        assert!(prompt.contains(&format!("herdr feed done 'agents/{id}' --answer {token}")));
    }
}
