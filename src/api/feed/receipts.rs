//! Managed answers: the owner's answer to a question in receipt mode (a source with
//! `.receipt-mode`, or a `feed ask --wait` question), kept in `<source>/.herdr/receipts/`
//! until its asker records what happened with `feed.receipt`. The legacy answer-history
//! pruner does not enter this store.
//!
//! A managed question is named by `(source, id, receipt_generation)`. herdr mints the
//! generation of every card it writes itself; a publisher in receipt mode writes its own
//! and changes it to ask again under the same id. `feed.act` takes the generation the app
//! showed and refuses when the card now has another, and an answer binds to that one
//! generation: listing, `feed.reply`, pushes and pruning all compare it.
//!
//! Askers pull. An answer is one immutable record, `<answer>@<id>.json` in format
//! [`VERSION`]; herdr writes no reply file beside the card and types into no pane. The
//! asker reads the record with `feed.reply` (a `feed ask --wait` asker polls it). A source
//! with an `on-reply` program has it woken with the answer on stdin, again with backoff
//! until it exits 0 or a receipt arrives: at least once, so an asker acts once per answer
//! token. A wake is never a receipt. Its argument is the card as answered (a private copy
//! named `<id>.json`, not the live card, which its publisher may have asked again since);
//! the reply on stdin carries `source` and `id`.
use super::*;
use crate::api::schema::{
    FeedQuestionRef, FeedReceipt, FeedReceiptStatus, FeedState, FeedWake, FeedWakeStatus,
};
use serde::Serialize;

const STORE: &str = "receipts";
/// Under the store: the answered card as `on-reply` gets it, `<answer>@<id>/<id>.json`.
pub(super) const CARDS: &str = "cards";
/// The format of a stored answer. One in another format is listed with an error, refuses
/// new answers to its id and is never pruned, so nothing it decided is lost or repeated.
const VERSION: u32 = 1;
const OVERDUE_SECS: i64 = 15 * 60;
/// An overdue alert that reached no device is claimed again after this, at most
/// [`OVERDUE_TRIES`] times in all.
const OVERDUE_RETRY_SECS: i64 = 2 * 60;
const OVERDUE_TRIES: u32 = 5;
/// The wait before waking `on-reply` again after its nth failed attempt; the last repeats.
const WAKE_BACKOFF_SECS: [u64; 5] = [60, 120, 300, 600, 1800];
/// No automatic wake this long after the answer; `feed.recover` still wakes it.
const WAKE_GIVE_UP_SECS: i64 = 24 * 60 * 60;
const TEXT_MAX: usize = 8 * 1024;
const BY_MAX: usize = 256;
pub(super) const MISSING_GENERATION: &str = "This card can't be answered: its source is in receipt mode and the card has no receipt_generation (a plain identifier of up to 128 bytes, new for each question).";
const UNREADABLE: &str = "An answer to this card was stored by another herdr version and can't be read here, so the card can't be answered again on this version.";
pub(super) const REPLY_OCCUPIED: &str = "A reply beside this card answers another question, so the card can't be answered until its publisher clears that reply.";
pub(super) const REPLY_UNREADABLE: &str = "A reply beside this card can't be read, so whether it answers the card can't be told; its publisher must clear or rewrite it.";

#[derive(Serialize, Deserialize)]
pub(super) struct Saved {
    v: u32,
    pub(super) source: String,
    id: String,
    generation: String,
    answer: String,
    /// Orders the answers to one id even when two have the same second.
    sequence: u64,
    /// Whether the source's `on-reply` is woken with this answer.
    wake: bool,
    pub(super) modified: SystemTime,
    card: String,
    reply: String,
}

/// A stored answer this herdr can't read: another format, or damaged.
pub(super) struct Unreadable {
    pub(super) source: String,
    id: String,
    answer: String,
    why: String,
    pub(super) modified: SystemTime,
}

/// Every stored answer of a feeds folder.
pub(super) struct Store {
    pub(super) saved: Vec<Saved>,
    pub(super) unreadable: Vec<Unreadable>,
}

impl Unreadable {
    /// The id of the question it answers.
    pub(super) fn id(&self) -> &str {
        &self.id
    }
}

impl Saved {
    /// The id of the question this answers.
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    /// Orders the answers to one id.
    pub(super) fn sequence(&self) -> u64 {
        self.sequence
    }

    pub(super) fn info(
        &self,
        dir: &Path,
        now: OffsetDateTime,
        oldest: i64,
    ) -> Option<FeedCardInfo> {
        let source = dir.join(&self.source);
        let (state, receipt) = state_of(&source, &self.id, &self.answer, now, oldest)?;
        Some(FeedCardInfo {
            source: self.source.clone(),
            id: format!("{}/{}", self.id, self.answer),
            card: Some(self.card.clone()),
            reply: Some(self.reply.clone()),
            read: true,
            state,
            receipt,
            question: Some(FeedQuestionRef {
                source: self.source.clone(),
                id: self.id.clone(),
                generation: self.generation.clone(),
            }),
            answer: Some(self.answer.clone()),
            wake: self
                .wake
                .then(|| read_wake(&source, &self.id, &self.answer)),
            ..Default::default()
        })
    }
}

impl Unreadable {
    pub(super) fn info(
        &self,
        dir: &Path,
        now: OffsetDateTime,
        oldest: i64,
    ) -> Option<FeedCardInfo> {
        let (state, receipt) =
            state_of(&dir.join(&self.source), &self.id, &self.answer, now, oldest)?;
        Some(FeedCardInfo {
            source: self.source.clone(),
            id: format!("{}/{}", self.id, self.answer),
            error: Some(format!("{UNREADABLE} ({})", self.why)),
            read: true,
            state,
            receipt,
            answer: Some(self.answer.clone()),
            ..Default::default()
        })
    }
}

/// The state of an answer from its receipt and age; None once its done receipt is older
/// than `oldest`.
fn state_of(
    source: &Path,
    id: &str,
    answer: &str,
    now: OffsetDateTime,
    oldest: i64,
) -> Option<(FeedState, Option<FeedReceipt>)> {
    let receipt = read_receipt(source, id, answer);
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
        None => unreceipted_state(answer, now),
    };
    Some((state, receipt))
}

/// A managed answer with no receipt yet: waited for, then overdue [`OVERDUE_SECS`] after it.
pub(super) fn unreceipted_state(answer: &str, now: OffsetDateTime) -> FeedState {
    if answer_time(answer).is_some_and(|at| now.unix_timestamp().saturating_sub(at) >= OVERDUE_SECS)
    {
        FeedState::Overdue
    } else {
        FeedState::AnsweredWaiting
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
pub(super) fn card_generation(raw: &str) -> Option<String> {
    serde_json::from_str::<Card>(raw)
        .ok()?
        .generation()
        .map(str::to_owned)
}

/// [`card_generation`] of a card already parsed.
pub(super) fn value_generation(card: &serde_json::Value) -> Option<String> {
    <Card as serde::Deserialize>::deserialize(card)
        .ok()?
        .generation()
        .map(str::to_owned)
}

/// The generation a reply file says it answers, when it says.
pub(super) fn reply_generation(raw: &str) -> Option<String> {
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

pub(super) fn store(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(STORE)
}

fn path(source: &Path, id: &str, answer: &str, suffix: &str) -> PathBuf {
    store(source).join(format!("{answer}@{id}{suffix}"))
}

/// Whether the record of `answer` to `id` is stored under exactly that name; an error when
/// that can't be told.
fn exact_record(source: &Path, id: &str, answer: &str) -> std::io::Result<bool> {
    named_exactly(&path(source, id, answer, ".json"))
}

fn with_store_lock<T>(source: &Path, f: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    with_lock(&store(source).join(".lock"), f)
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

fn already_answered() -> ErrorBody {
    error("feed_already_answered", "this card was already answered")
}

/// An answer token as herdr makes them: it names exactly one record.
fn is_token(answer: &str) -> bool {
    is_name(answer) && !answer.contains('@') && answer_time(answer).is_some()
}

/// The record of `answer` to `id`: None when there is none, the reason when it can't be
/// read.
fn load(source: &Path, source_name: &str, id: &str, answer: &str) -> Option<Result<Saved, String>> {
    match try_read(&path(source, id, answer, ".json")) {
        Ok(None) => None,
        Ok(Some(bytes)) => Some(parse_saved(&bytes, source_name, id, answer)),
        Err(err) => Some(Err(err.to_string())),
    }
}

/// A stored answer's bytes, as every reader takes them: in this format, and naming the
/// answer its file is named for.
fn parse_saved(bytes: &[u8], source_name: &str, id: &str, answer: &str) -> Result<Saved, String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
    if value["v"] != VERSION {
        return Err(format!("stored format {}", value["v"]));
    }
    serde_json::from_value::<Saved>(value)
        .map_err(|err| err.to_string())
        .and_then(|saved| {
            (saved.source == source_name
                && saved.id == id
                && saved.answer == answer
                && is_name(&saved.generation)
                && answer_of(&saved.reply).as_deref() == Some(answer))
            .then_some(saved)
            .ok_or_else(|| "the record does not match its name".to_owned())
        })
}

fn read_saved(source: &Path, source_name: &str, id: &str, answer: &str) -> Option<Saved> {
    load(source, source_name, id, answer)?.ok()
}

fn saved_keys(source: &Path) -> impl Iterator<Item = (String, String)> {
    try_saved_keys(source).unwrap_or_default().into_iter()
}

/// The `(answer, id)` of every stored answer, by its file's name; an error when the store
/// can't be listed whole.
fn try_saved_keys(source: &Path) -> std::io::Result<Vec<(String, String)>> {
    Ok(try_names(&store(source))?
        .into_iter()
        .filter_map(|file| {
            let (answer, id) = file.strip_suffix(".json")?.split_once('@')?;
            answer_time(answer)?;
            Some((answer.to_owned(), id.to_owned()))
        })
        .collect())
}

/// Every managed answer under `dir` (of the source `only`, with one).
pub(super) fn all(dir: &Path, only: Option<&str>) -> Store {
    let mut all = Store {
        saved: Vec::new(),
        unreadable: Vec::new(),
    };
    for source in names(dir)
        .into_iter()
        .filter(|source| only.is_none_or(|only| only == source))
    {
        let source_dir = dir.join(&source);
        for (answer, id) in saved_keys(&source_dir) {
            match load(&source_dir, &source, &id, &answer) {
                None => {}
                Some(Ok(saved)) => all.saved.push(saved),
                Some(Err(why)) => all.unreadable.push(Unreadable {
                    modified: std::fs::metadata(path(&source_dir, &id, &answer, ".json"))
                        .and_then(|meta| meta.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH),
                    source: source.clone(),
                    id,
                    answer,
                    why,
                }),
            }
        }
    }
    all
}

/// A managed answer to a card, as a thread reads it.
pub(super) struct Answered {
    pub(super) generation: String,
    pub(super) answer: String,
    /// Orders the answers to one id, also two given in the same second.
    pub(super) sequence: u64,
    /// The round herdr numbered the question (`round` in a card herdr asked again).
    pub(super) round: Option<u64>,
    /// When it was given, to the nanosecond when herdr recorded that.
    pub(super) at_ns: i128,
    /// The card it answered, as the owner saw it, and the reply.
    pub(super) card: String,
    pub(super) reply: String,
    pub(super) receipt: Option<FeedReceipt>,
}

impl Answered {
    fn of(saved: Saved, receipt: Option<FeedReceipt>) -> Self {
        let card = serde_json::from_str::<serde_json::Value>(&saved.card).unwrap_or_default();
        Self {
            round: card["round"].as_u64(),
            at_ns: super::answered_ns(&saved.reply, &saved.answer),
            generation: saved.generation,
            answer: saved.answer,
            sequence: saved.sequence,
            card: saved.card,
            reply: saved.reply,
            receipt,
        }
    }
}

/// The managed answers stored for one id, read whole.
#[derive(Default)]
pub(super) struct Records {
    /// The ones this herdr can read, with their receipts.
    pub(super) answered: Vec<Answered>,
    /// Every one's answer, by its file's name, readable by this herdr or not.
    pub(super) tokens: Vec<String>,
    /// Whether any is one this herdr can't read (another format, or damaged).
    pub(super) damaged: bool,
    /// Whether a receipt of one is there but is not one this herdr can read.
    pub(super) receipt_unreadable: bool,
    /// The receipts of those this herdr can't read, by their answers: taken all the same.
    pub(super) unread_receipts: Vec<(String, FeedReceipt)>,
}

/// The managed answers to `id`, read whole: an error when the store, a record or a receipt
/// can't be read (as opposed to not being there), so nothing is decided on part of them.
pub(super) fn records(source: &Path, source_name: &str, id: &str) -> std::io::Result<Records> {
    let mut records = Records::default();
    for (answer, _) in try_saved_keys(source)?
        .into_iter()
        .filter(|(_, saved_id)| saved_id == id)
    {
        let Some(bytes) = try_read(&path(source, id, &answer, ".json"))? else {
            continue;
        };
        records.tokens.push(answer.clone());
        let receipt = match try_read_receipt(source, id, &answer) {
            Ok(receipt) => receipt,
            // There, but not one this herdr can read: what it says can't be told.
            Err(err) if not_one(&err) => {
                records.receipt_unreadable = true;
                None
            }
            Err(err) => return Err(err),
        };
        match parse_saved(&bytes, source_name, id, &answer) {
            Ok(saved) => records.answered.push(Answered::of(saved, receipt)),
            Err(_) => {
                records.damaged = true;
                records
                    .unread_receipts
                    .extend(receipt.map(|receipt| (answer, receipt)));
            }
        }
    }
    Ok(records)
}

/// Whether any managed answer to `id` is still unresolved: no receipt yet, a failed one, or
/// a record this herdr can't read (taken as unresolved, so nothing is dropped on a guess).
pub(super) fn has_unresolved(source: &Path, id: &str) -> bool {
    saved_keys(source)
        .filter(|(_, saved_id)| saved_id == id)
        .any(|(answer, _)| {
            read_receipt(source, id, &answer)
                .is_none_or(|receipt| receipt.status != FeedReceiptStatus::Done)
        })
}

/// How every reader (listing, admission, history, binding, retention) takes a reply file
/// `raw` beside a card whose question is `card_generation`: the generation it answers and
/// whether that is the card's question now. Which question it answers is the one it names,
/// else the one recorded for its answer id (`kept`: [`answered_generation`]), else (nothing
/// says) the card's. None when it is no owner's
/// answer: the question it answers has a managed answer (`answered`), or a managed record of
/// the id can't be read (`damaged`), so that can't be told.
///
/// A reply there that is not the card's answer still holds the place an answer written
/// beside the card takes: such a card is answered only the managed way.
pub(super) fn reply_reading(
    card_generation: Option<&str>,
    raw: &str,
    kept: impl Fn(&str) -> Option<Option<String>>,
    answered: impl Fn(&str) -> bool,
    damaged: bool,
) -> Option<(Option<String>, bool)> {
    if damaged {
        return None;
    }
    let told = reply_generation(raw)
        .map(Some)
        .or_else(|| answer_of(raw).and_then(|token| kept(&token)));
    let (generation, applies) = match told {
        Some(told) => {
            let applies = told.as_deref() == card_generation;
            (told, applies)
        }
        None => (card_generation.map(str::to_owned), true),
    };
    if generation.as_deref().is_some_and(answered) {
        return None;
    }
    Some((generation, applies))
}

/// The generation of the question the answer `token` to `id` answered, as recorded: on its
/// timeline (the order of record), else in herdr's kept copy of the card it answered
/// ([`super::load_kept`]). None when neither has it.
pub(super) fn answered_generation(source: &Path, id: &str, token: &str) -> Option<Option<String>> {
    recorded_generation(source, id, token).or_else(|| {
        super::load_kept(&source.join(STATE_DIR), token, id)
            .map(|archive| value_generation(&archive.card))
    })
}

/// The generation the timeline of `id` recorded the answer `token` under, when it has it.
pub(super) fn recorded_generation(source: &Path, id: &str, token: &str) -> Option<Option<String>> {
    super::trace::read(source, id)
        .steps
        .iter()
        .find(|step| {
            step.stands()
                && step.event.kind == "answered"
                && step.event.answer.as_deref() == Some(token)
        })
        .map(|step| step.event.generation.clone())
}

/// Whether any managed record of `id` is stored, readable by this herdr or not; also when
/// the store can't be listed, so nothing is dropped on a guess.
pub(super) fn has_records(source: &Path, id: &str) -> bool {
    let entries = match std::fs::read_dir(store(source)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .and_then(|file| file.split_once('@'))
            .and_then(|(_, rest)| rest.strip_prefix(id))
            .is_some_and(|suffix| [".json", ".receipt", ".wake", ".overdue"].contains(&suffix))
    })
}

/// The round live under `id`: a `feed ask --wait` question's generation, else the
/// publisher's card's (none when it names none). None when no card is live under exactly its
/// name; an error when that can't be told.
pub(super) fn live_round(source: &Path, id: &str) -> std::io::Result<Option<Option<String>>> {
    let [card, question] = live_paths(source, id);
    if named_exactly(&question)? {
        if let Some(generation) = generation_at(&question) {
            return Ok(Some(Some(generation)));
        }
    }
    Ok((card.is_file() && named_exactly(&card)?).then(|| generation_at(&card)))
}

/// Binds the live cards in `found` to managed answers by `(source, id, generation)`.
/// A card whose generation has an answer is served as that answer instead. A reply file
/// beside a card is read as every reader reads it ([`reply_reading`]): one that answers
/// another question is not this card's reply, and a card answered beside its reply is
/// served with an error while one holds that place; a reply beside a receipt-mode card
/// (left from before the source's switch, or by an older herdr) that answers it still
/// stands as its answer. An open question in a receipt-mode source
/// without a valid generation, or under an id with an answer this herdr can't read, is
/// served with an error and is not counted, since it can't be answered. Every card with a
/// valid generation is served with its `question`.
pub(super) fn reconcile(
    dir: &Path,
    store: &Store,
    found: &mut Vec<(SystemTime, FeedCardInfo)>,
    now: OffsetDateTime,
) {
    let mut receipt_mode = std::collections::HashMap::new();
    found.retain_mut(|(_, card)| {
        let generation = card.card.as_deref().and_then(card_generation);
        if store.saved.iter().any(|saved| {
            saved.source == card.source
                && saved.id == card.id
                && Some(&saved.generation) == generation.as_ref()
        }) {
            return false;
        }
        let damaged = store
            .unreadable
            .iter()
            .any(|unreadable| unreadable.source == card.source && unreadable.id == card.id);
        let managed = *receipt_mode
            .entry(card.source.clone())
            .or_insert_with(|| mode_enabled(&dir.join(&card.source)));
        let parsed = card
            .card
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Card>(raw).ok());
        // Read as every reader reads it ([`reply_reading`]): a reply that is not the card's
        // answer holds its place, so a card answered beside it can't be answered.
        if let Some(reply) = card.reply.take() {
            let reading = reply_reading(
                generation.as_deref(),
                &reply,
                |token| answered_generation(&dir.join(&card.source), &card.id, token),
                |answered| {
                    store.saved.iter().any(|saved| {
                        saved.source == card.source
                            && saved.id == card.id
                            && saved.generation == answered
                    })
                },
                damaged,
            );
            if reading.is_some_and(|(_, applies)| applies) {
                card.reply = Some(reply);
            } else if !(managed
                && parsed
                    .as_ref()
                    .is_some_and(|card| !card.posted_without_receipts()))
                && waiting(card, now).is_some()
            {
                card.error = Some(REPLY_OCCUPIED.to_owned());
            }
        }
        if damaged {
            card.error = Some(UNREADABLE.to_owned());
        } else if managed
            && generation.is_none()
            && !card
                .card
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Card>(raw).ok())
                .is_some_and(|card| card.posted_without_receipts())
            && waiting(card, now).is_some()
        {
            card.error = Some(MISSING_GENERATION.to_owned());
        }
        card.question = generation.map(|generation| FeedQuestionRef {
            source: card.source.clone(),
            id: card.id.clone(),
            generation,
        });
        true
    });
}

/// The answer `feed.reply` returns for `source/id`: the one to `generation`, or without
/// one, to the generation of the card live under that id, or with no card live, the
/// newest. A live card without a valid generation, or whose generation has no answer yet,
/// has none.
pub(super) fn lookup(
    dir: &Path,
    source: &str,
    id: &str,
    generation: Option<&str>,
) -> Result<Option<serde_json::Value>, ErrorBody> {
    if !is_name(source) || !is_name(id) {
        return Ok(None);
    }
    let Some(source_dir) = super::exact_source(dir, source)? else {
        return Ok(None);
    };
    let wanted = match generation {
        Some(generation) => Some(generation.to_owned()),
        // The live card's; the newest answer stands for the id only once no card is known
        // to be live under it.
        None => {
            let mut live = None;
            for path in live_paths(&source_dir, id) {
                if named_exactly(&path).map_err(|err| error("feed_read_failed", err.to_string()))? {
                    live = Some(path);
                    break;
                }
            }
            match live {
                Some(path) => match generation_at(&path) {
                    Some(generation) => Some(generation),
                    None => return Ok(None),
                },
                None => None,
            }
        }
    };
    Ok(saved_keys(&source_dir)
        .filter(|(_, saved_id)| saved_id == id)
        .filter_map(|(answer, id)| read_saved(&source_dir, source, &id, &answer))
        .filter(|saved| {
            wanted
                .as_ref()
                .is_none_or(|wanted| *wanted == saved.generation)
        })
        .max_by_key(|saved| saved.sequence)
        .and_then(|saved| serde_json::from_str(&saved.reply).ok()))
}

/// The question an owner's answer is for, as `feed.act` checked it.
pub(super) struct Question<'a> {
    pub(super) card_path: &'a Path,
    /// The card as the owner saw it, and parsed.
    pub(super) card: &'a str,
    pub(super) value: Option<&'a serde_json::Value>,
    /// When the card was written.
    pub(super) written: OffsetDateTime,
    pub(super) id: &'a str,
    pub(super) generation: Option<&'a str>,
    /// Whether a reply beside the card would answer it (none answers a `feed ask --wait`
    /// question).
    pub(super) beside: bool,
    /// When the request to answer it came in, at `now`: its expiry counts from then.
    pub(super) started: std::time::Instant,
}

/// Whether an answer to `question` may be written, as things stand at `at`: the card is
/// still the one the owner saw, there under exactly its name, unexpired, and answered the
/// way it was decided to be (`managed`: by the source's receipt mode, or as a `feed ask
/// --wait` question); no managed answer answers its question, none of the id's is one this
/// herdr can't read, and no reply beside it answers it or holds its place ([`reply_reading`]). The sequence
/// the answer takes among the id's managed answers, when it may. Every writer of an owner's
/// answer decides by it in [`answering`], under the locks, right before writing.
fn admit(
    source: &Path,
    question: &Question<'_>,
    managed: bool,
    now: OffsetDateTime,
) -> std::io::Result<Result<u64, ErrorBody>> {
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut sequence = 0;
    let mut answered: Vec<String> = Vec::new();
    for (answer, id) in try_saved_keys(source)?
        .into_iter()
        .filter(|(_, id)| id == question.id)
    {
        match load(source, source_name, &id, &answer) {
            None => {}
            Some(Ok(saved)) if Some(saved.generation.as_str()) == question.generation => {
                return Ok(Err(already_answered()));
            }
            Some(Ok(saved)) => {
                sequence = sequence.max(saved.sequence);
                answered.push(saved.generation);
            }
            Some(Err(_)) => return Ok(Err(error("feed_answer_unreadable", UNREADABLE))),
        }
    }
    let changed = || {
        Ok(Err(error(
            "feed_card_changed",
            "the card changed before the answer was saved",
        )))
    };
    if !named_exactly(question.card_path)?
        || !read_capped(question.card_path).is_ok_and(|text| text == question.card)
    {
        return changed();
    }
    let Ok(card) = serde_json::from_str::<Card>(question.card) else {
        return changed();
    };
    // As it is now: `now` and the time taken since the request came in.
    if card.expired(now + question.started.elapsed()) {
        return Ok(Err(expired()));
    }
    // A card beside its reply is answered as decided only while no `feed ask --wait`
    // question took its id and the source's receipt mode is as it was.
    if question.beside {
        let waiting = waiting_dir(source).join(format!("{}.json", question.id));
        let managed_now = !card.posted_without_receipts() && mode_enabled(source);
        if named_exactly(&waiting)? || managed_now != managed {
            return changed();
        }
    }
    // The reply beside it, as every reader takes it ([`reply_reading`]): one that answers it
    // answered it; any other holds the place an answer beside it would take; one that can't
    // be read can't be told from an answer.
    if question.beside {
        let reply_path = source.join(format!("{}{REPLY_SUFFIX}", question.id));
        if named_exactly(&reply_path)? {
            let read = match try_read_capped(&reply_path, REPLY_MAX_BYTES) {
                Ok(None) => None,
                Ok(Some(bytes)) => Some(String::from_utf8(bytes).ok()),
                Err(err) if not_one(&err) => Some(None),
                Err(err) => return Err(err),
            };
            match read {
                None => {}
                Some(None) => return Ok(Err(error("feed_reply_unreadable", REPLY_UNREADABLE))),
                Some(Some(reply)) => match reply_reading(
                    question.generation,
                    &reply,
                    |token| answered_generation(source, question.id, token),
                    |generation| answered.iter().any(|answered| answered == generation),
                    false,
                ) {
                    Some((_, true)) => return Ok(Err(already_answered())),
                    // A managed answer is written in the store, not beside the card.
                    _ if managed => {}
                    _ => return Ok(Err(error("feed_reply_occupied", REPLY_OCCUPIED))),
                },
            }
        }
    }
    Ok(Ok(sequence.saturating_add(1)))
}

/// Runs `f` (with the sequence the answer takes) to write the owner's answer to `question`,
/// under the thread's lock, once what the files say happened is recorded
/// ([`super::thread::touch`]), the question admitted ([`admit`]) and recorded as the owner
/// saw it: what is checked is what stands while the answer is written. Every answer to an
/// id, managed or not, is written there, so that lock orders them; a `managed` one is
/// written under the store's lock too (taken first), as everything in the store is.
pub(super) fn answering<T>(
    source: &Path,
    question: &Question<'_>,
    managed: bool,
    now: OffsetDateTime,
    f: impl FnOnce(&mut super::trace::Log<'_>, u64, &Deadline) -> std::io::Result<Result<T, ErrorBody>>,
) -> Result<T, ErrorBody> {
    let answer = || {
        super::thread::touch(source, question.id, now, |log, _| {
            let sequence = match admit(source, question, managed, now)? {
                Ok(sequence) => sequence,
                Err(refused) => return Ok(Err(refused)),
            };
            if let Some(card) = question.value {
                if let Err(refused) =
                    super::thread::question_seen(log, source, card, question.written, now)
                {
                    return Ok(Err(refused));
                }
            }
            let deadline = Deadline {
                expires: serde_json::from_str::<Card>(question.card)
                    .ok()
                    .and_then(|card| card.expires_at()),
                now,
                started: question.started,
            };
            f(log, sequence, &deadline)
        })
    };
    if !managed {
        return answer().map_err(write_failed)?;
    }
    private_dir(&source.join(STATE_DIR))
        .and_then(|()| private_dir(&store(source)))
        .map_err(write_failed)?;
    with_store_lock(source, answer).map_err(write_failed)?
}

/// When the question being answered stops being answerable: its card's expiry, against `now`
/// and the time taken since the request came in ([`Question::started`]). [`admit`] checks it
/// before anything is written; every writer checks it again right before it publishes the
/// answer, and drops what it prepared when it has passed.
pub(super) struct Deadline {
    expires: Option<OffsetDateTime>,
    now: OffsetDateTime,
    started: std::time::Instant,
}

impl Deadline {
    pub(super) fn check(&self) -> Result<(), ErrorBody> {
        match self.expires {
            Some(expires) if self.now + self.started.elapsed() >= expires => Err(expired()),
            _ => Ok(()),
        }
    }
}

fn expired() -> ErrorBody {
    error("feed_expired", "the card has expired")
}

/// One answer to commit: what `feed.act` checked.
pub(super) struct NewAnswer<'a> {
    pub(super) card_path: &'a Path,
    pub(super) id: &'a str,
    pub(super) card: &'a str,
    pub(super) generation: &'a str,
    pub(super) answer: &'a str,
    pub(super) reply: &'a [u8],
    /// A `feed ask --wait` question: retired once answered, and never beside a reply file.
    pub(super) question: bool,
    /// Wake the source's `on-reply` with the answer.
    pub(super) wake: bool,
    /// When the request came in ([`Question::started`]).
    pub(super) started: std::time::Instant,
}

/// Saves the owner's answer to a managed card, then wakes the source's `on-reply` once if
/// it has one. A wake that fails does not undo the answer: it is tried again later.
pub(super) fn answer(
    source: &Path,
    new: NewAnswer<'_>,
    now: OffsetDateTime,
    timeout: Duration,
) -> Result<Option<String>, ErrorBody> {
    private_dir(&source.join(STATE_DIR))
        .and_then(|()| private_dir(&store(source)))
        .map_err(write_failed)?;
    let (question, card_path) = (new.question, new.card_path);
    let saved = commit(source, new, now)?;
    if question {
        // The record stands for it now; one left behind is removed on the next tick.
        let _ = std::fs::remove_file(card_path);
    }
    Ok(first_run(source, &saved, now, timeout))
}

/// Wakes `on-reply` once with a new answer, when it is to be woken: what it printed, or
/// how the wake went.
fn first_run(
    source: &Path,
    saved: &Saved,
    now: OffsetDateTime,
    timeout: Duration,
) -> Option<String> {
    if !saved.wake {
        return None;
    }
    match wake(source, saved, timeout, now, false) {
        Woke::Ran(Ok(output)) => output,
        Woke::Ran(Err(why)) => Some(format!(
            "Answer saved; on-reply failed ({why}). herdr wakes it again."
        )),
        Woke::Busy => Some("Answer saved; on-reply is being woken.".to_owned()),
        Woke::Skipped => None,
    }
}

/// Records the answer as the one to its `(source, id, generation)`, under the store lock.
fn commit(source: &Path, new: NewAnswer<'_>, now: OffsetDateTime) -> Result<Saved, ErrorBody> {
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let card = serde_json::from_str::<serde_json::Value>(new.card).ok();
    let question = Question {
        card_path: new.card_path,
        card: new.card,
        value: card.as_ref(),
        written: std::fs::metadata(new.card_path)
            .and_then(|meta| meta.modified())
            .map_or(now, OffsetDateTime::from),
        id: new.id,
        generation: Some(new.generation),
        beside: !new.question,
        started: new.started,
    };
    // Written ahead, under the timeline lock, once the answer is admitted: the answer
    // pending; it stands once its record is saved, before anyone can act on it.
    answering(source, &question, true, now, |log, sequence, deadline| {
        let record = Saved {
            v: VERSION,
            source: source_name.to_owned(),
            id: new.id.to_owned(),
            generation: new.generation.to_owned(),
            answer: new.answer.to_owned(),
            sequence,
            wake: new.wake,
            modified: std::fs::metadata(new.card_path)?.modified()?,
            card: new.card.to_owned(),
            reply: String::from_utf8_lossy(new.reply).into_owned(),
        };
        let saved_path = path(source, new.id, new.answer, ".json");
        let bytes = serde_json::to_vec(&record)?;
        let text = super::thread::answer_text(card.as_ref(), &record.reply);
        let step = super::trace::steps::answered(
            Some(&record.generation),
            &record.answer,
            &text,
            now,
            true,
            false,
        );
        let target = log.answer_target(Some(&record.generation), &record.answer);
        let pending = super::trace::Pending {
            observe: vec![super::trace::Observed::file(source, &saved_path, &bytes)],
            inflight: false,
        };
        let prepared = match log.prepare(step, target, pending, now) {
            Ok(prepared) => prepared,
            Err(refused) => return Ok(Err(refused)),
        };
        // Unexpired as it is published.
        if let Err(refused) = deadline.check() {
            log.abort(prepared);
            return Ok(Err(refused));
        }
        // The wake is due before the answer exists, so no answer is ever left unwoken.
        let written = (if new.wake {
            write_wake(source, &record, &first_wake(now))
        } else {
            Ok(())
        })
        .and_then(|()| write_private(&saved_path, &bytes));
        if let Err(err) = written {
            log.abort(prepared);
            return Err(err);
        }
        log.commit(prepared);
        Ok(Ok(record))
    })
}

fn first_wake(now: OffsetDateTime) -> FeedWake {
    FeedWake {
        status: FeedWakeStatus::Pending,
        attempts: 0,
        at: None,
        next: Some(stamp(now)),
        detail: None,
    }
}

/// How waking `on-reply` with one answer went: `<answer>@<id>.wake`, written only by the
/// holder of the answer's lock (or by the commit that creates the answer). One that can't
/// be read is due now.
fn read_wake(source: &Path, id: &str, answer: &str) -> FeedWake {
    try_read_capped(&path(source, id, answer, ".wake"), SMALL_MAX_BYTES)
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(FeedWake {
            status: FeedWakeStatus::Pending,
            attempts: 0,
            at: None,
            next: None,
            detail: Some("the wake record can't be read".to_owned()),
        })
}

fn write_wake(source: &Path, saved: &Saved, wake: &FeedWake) -> std::io::Result<()> {
    write_private(
        &path(source, &saved.id, &saved.answer, ".wake"),
        &serde_json::to_vec(wake)?,
    )
}

fn backoff(attempts: u32) -> Duration {
    let index = (attempts.max(1) as usize - 1).min(WAKE_BACKOFF_SECS.len() - 1);
    Duration::from_secs(WAKE_BACKOFF_SECS[index])
}

/// What [`wake`] did with one answer.
enum Woke {
    /// Another server is running `on-reply` for it right now.
    Busy,
    /// Not due, or its asker recorded a receipt (a `done` one, for a forced wake).
    Skipped,
    /// `on-reply` ran: what it said, or why it failed.
    Ran(Result<Option<String>, String>),
}

/// Runs the source's `on-reply` once for `saved`, with the card as answered as its
/// argument ([`snapshot`]) and the reply on stdin, unless another server is running it
/// right now, or the answer's receipt says not to: any receipt, or for a `forced` wake a
/// `done` one, read under the answer's lock so a receipt recorded meanwhile counts. A wake
/// that is not forced also waits until it is due. The attempt is recorded before the
/// program starts, so one that is cut short runs again.
fn wake(
    source: &Path,
    saved: &Saved,
    timeout: Duration,
    now: OffsetDateTime,
    forced: bool,
) -> Woke {
    let lock = match open_lock(&path(source, &saved.id, &saved.answer, ".lock"), true) {
        Ok(lock) => lock,
        Err(err) => return Woke::Ran(Err(err.to_string())),
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Woke::Busy,
        Err(std::fs::TryLockError::Error(err)) => return Woke::Ran(Err(err.to_string())),
    }
    // A receipt this herdr can't read could be the done one: taken as one.
    let receipt = try_read_receipt(source, &saved.id, &saved.answer);
    let mut state = read_wake(source, &saved.id, &saved.answer);
    if forced {
        if receipt.as_ref().map_or(true, |receipt| {
            receipt
                .as_ref()
                .is_some_and(|receipt| receipt.status == FeedReceiptStatus::Done)
        }) {
            return Woke::Skipped;
        }
    } else {
        let due = state.status == FeedWakeStatus::Pending
            && state
                .next
                .as_deref()
                .and_then(parse_stamp)
                .is_none_or(|next| next <= now.unix_timestamp());
        if !due || receipt.map_or(true, |receipt| receipt.is_some()) {
            return Woke::Skipped;
        }
    }
    state.attempts = state.attempts.saturating_add(1);
    state.status = FeedWakeStatus::Pending;
    state.at = Some(stamp(now));
    state.next = Some(stamp(now + backoff(state.attempts)));
    state.detail = None;
    if let Err(err) = write_wake(source, saved, &state) {
        return Woke::Ran(Err(format!("couldn't record the attempt: {err}")));
    }
    let result = snapshot(source, saved)
        .map_err(|err| format!("couldn't write the answered card for on-reply: {err}"))
        .and_then(|card| {
            let ran = run_handler(
                &source.join("on-reply"),
                &card,
                saved.reply.as_bytes(),
                timeout,
            );
            let _ = std::fs::remove_dir_all(snapshot_dir(source, &saved.id, &saved.answer));
            ran
        });
    match &result {
        Ok(output) => {
            state.status = FeedWakeStatus::Woken;
            state.next = None;
            state.detail = output.clone();
        }
        Err(why) => {
            if answer_time(&saved.answer)
                .is_some_and(|at| now.unix_timestamp().saturating_sub(at) >= WAKE_GIVE_UP_SECS)
            {
                state.status = FeedWakeStatus::Failed;
                state.next = None;
            }
            state.detail = Some(why.clone());
        }
    }
    if let Err(err) = write_wake(source, saved, &state) {
        tracing::warn!(error = %err, "feed: couldn't record how waking on-reply went");
    }
    Woke::Ran(result)
}

fn snapshot_dir(source: &Path, id: &str, answer: &str) -> PathBuf {
    store(source).join(CARDS).join(format!("{answer}@{id}"))
}

/// Writes the card `saved` answers, as herdr stored it at the answer, for `on-reply`:
/// `<store>/cards/<answer>@<id>/<id>.json`, removed after the run. A hook woken after the
/// publisher asked again under the same id reads the question that was answered, never
/// the new one; anything it writes beside the copy stays in that folder.
fn snapshot(source: &Path, saved: &Saved) -> std::io::Result<PathBuf> {
    private_dir(&store(source).join(CARDS))?;
    let dir = snapshot_dir(source, &saved.id, &saved.answer);
    private_dir(&dir)?;
    let card = dir.join(format!("{}.json", saved.id));
    write_private(&card, saved.card.as_bytes())?;
    Ok(card)
}

/// `feed.recover`: wakes the source's `on-reply` with one answer again now, whatever
/// earlier attempts did. The asker acts once per answer token, so another wake is safe.
pub(crate) fn recover(
    dir: &Path,
    reference: &str,
    answer: &str,
    timeout: Duration,
    now: OffsetDateTime,
) -> Result<(FeedWake, Option<String>), ErrorBody> {
    let (source, id) = reference
        .split_once('/')
        .filter(|(source, id)| is_name(source) && is_name(id))
        .ok_or_else(|| error("invalid_params", "card must be SOURCE/ID"))?;
    if !is_token(answer) {
        return Err(error("invalid_params", "an exact answer token is required"));
    }
    let absent = || {
        error(
            "feed_answer_not_found",
            "no managed answer matches the card and token",
        )
    };
    let source_dir = super::exact_source(dir, source)?.ok_or_else(absent)?;
    // Under exactly its names: another spelling is another card's thread.
    let saved = exact_record(&source_dir, id, answer)
        .map_err(|err| error("feed_read_failed", err.to_string()))?
        .then(|| read_saved(&source_dir, source, id, answer))
        .flatten()
        .ok_or_else(absent)?;
    if !saved.wake {
        return Err(error(
            "feed_recovery_unavailable",
            "this answer wakes nothing: its asker reads it with herdr feed reply",
        ));
    }
    match try_read_receipt(&source_dir, id, answer) {
        Ok(Some(receipt)) if receipt.status == FeedReceiptStatus::Done => {
            return Err(error(
                "feed_recovery_unavailable",
                "the asker already recorded a done receipt for this answer",
            ));
        }
        Ok(_) => {}
        Err(_) => {
            return Err(error(
                "feed_recovery_unavailable",
                "the answer's receipt can't be read: it may be a done one",
            ));
        }
    }
    match wake(&source_dir, &saved, timeout, now, true) {
        Woke::Busy => Err(error(
            "feed_wake_in_progress",
            "on-reply is running for this answer right now",
        )),
        Woke::Skipped => Err(error(
            "feed_recovery_unavailable",
            "the asker already recorded a done receipt for this answer",
        )),
        Woke::Ran(Ok(output)) => Ok((read_wake(&source_dir, id, answer), output)),
        Woke::Ran(Err(why)) => Err(error("feed_wake_failed", why)),
    }
}

/// The Feed host's background work for `dir`, on every server's tick: retention, then
/// every wake that is due. Servers sharing the folder never wake one answer at once.
// ponytail: wakes run one after another, so a slow on-reply delays the rest by up to its
// timeout; a thread per source if that ever matters.
pub(crate) fn tick(dir: &Path, now: OffsetDateTime) {
    for source in names(dir) {
        let source_dir = dir.join(&source);
        if !store(&source_dir).is_dir() {
            continue;
        }
        if let Err(err) = with_store_lock(&source_dir, || {
            prune(&source_dir, &source, now);
            Ok(())
        }) {
            tracing::warn!(error = %err, "feed: couldn't prune old answers");
        }
        let due: Vec<(String, String)> = saved_keys(&source_dir)
            .filter(|(answer, id)| path(&source_dir, id, answer, ".wake").exists())
            .collect();
        for (answer, id) in due {
            let Some(saved) = read_saved(&source_dir, &source, &id, &answer) else {
                continue;
            };
            if let Woke::Ran(Err(why)) = wake(&source_dir, &saved, HANDLER_TIMEOUT, now, false) {
                tracing::warn!(source = %source, id = %id, why = %why, "feed: on-reply failed; it is woken again later");
            }
        }
    }
}

fn parse_stamp(at: &str) -> Option<i64> {
    Some(OffsetDateTime::parse(at, &Rfc3339).ok()?.unix_timestamp())
}

fn read_receipt(source: &Path, id: &str, answer: &str) -> Option<FeedReceipt> {
    try_read_receipt(source, id, answer).ok().flatten()
}

/// Whether a receipt is there for `answer`, read or not: one this herdr can't read could be
/// the done one.
fn receipt_there(source: &Path, id: &str, answer: &str) -> bool {
    !matches!(try_read_receipt(source, id, answer), Ok(None))
}

/// The receipt recorded for `answer`: none when there is none; an error when it can't be
/// read, and an [`std::io::ErrorKind::InvalidData`] one ([`not_one`]) when it is there but
/// is not one this herdr can read (another version's, damaged, or not a regular file
/// within a card's size), so it is never taken for none.
fn try_read_receipt(source: &Path, id: &str, answer: &str) -> std::io::Result<Option<FeedReceipt>> {
    let Some(bytes) = try_read_capped(&path(source, id, answer, ".receipt"), CARD_MAX_BYTES)?
    else {
        return Ok(None);
    };
    serde_json::from_slice::<FeedReceipt>(&bytes)
        .ok()
        .filter(|receipt| {
            valid(&receipt.text, TEXT_MAX)
                && valid(&receipt.by, BY_MAX)
                && parse_stamp(&receipt.at).is_some()
        })
        .map(Some)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the receipt is not one this herdr can read",
            )
        })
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

/// Under the store lock: drops answers whose done receipt is older than [`ANSWERED_KEEP`],
/// unless the same generation is still live (it would read as unanswered again), and the
/// `feed ask --wait` questions whose generation has an answer. An answer that can't be
/// read is never dropped.
fn prune(source: &Path, source_name: &str, now: OffsetDateTime) {
    let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
    let mut answered = std::collections::HashSet::new();
    // The expired answers of each id, to look at once per thread.
    let mut expired: std::collections::BTreeMap<String, Vec<(String, String)>> =
        std::collections::BTreeMap::new();
    for (answer, id) in saved_keys(source).collect::<Vec<_>>() {
        let Some(saved) = read_saved(source, source_name, &id, &answer) else {
            continue;
        };
        let done_long_ago = read_receipt(source, &id, &answer).is_some_and(|receipt| {
            receipt.status == FeedReceiptStatus::Done
                && parse_stamp(&receipt.at).is_some_and(|at| at <= oldest)
        });
        let live = live_paths(source, &id)
            .iter()
            .any(|live| generation_at(live).as_deref() == Some(saved.generation.as_str()));
        if done_long_ago && !live {
            expired
                .entry(id)
                .or_default()
                .push((answer, saved.generation));
        } else {
            answered.insert((saved.id, saved.generation));
        }
    }
    // A thread still going keeps its earlier answers. Decided and removed under the
    // timeline lock once what the files say is recorded (a receipt is never lost with its
    // answer), so no step is recorded on the round in between.
    for (id, answers) in expired {
        let removed = super::thread::touch(source, &id, now, |_, files| {
            // Asked again meanwhile: live again, as the files read under the lock say.
            let live = files.live_generations();
            if live
                .iter()
                .any(|live| answers.iter().any(|(_, generation)| generation == live))
                || super::thread::keeps(source, &id, oldest, now)
            {
                return Ok(false);
            }
            for (answer, _) in &answers {
                for suffix in [".json", ".receipt", ".wake", ".overdue", ".lock"] {
                    let _ = std::fs::remove_file(path(source, &id, answer, suffix));
                }
                let _ = std::fs::remove_dir_all(snapshot_dir(source, &id, answer));
            }
            Ok(true)
        })
        .unwrap_or(false);
        if !removed {
            answered.extend(
                answers
                    .into_iter()
                    .map(|(_, generation)| (id.clone(), generation)),
            );
        }
    }
    // What a commit or prune cut short left beside no answer. The store lock keeps out a
    // commit, which writes the wake before the answer.
    for file in names(&store(source)) {
        let Some(stem) = [".wake", ".overdue", ".receipt", ".lock"]
            .iter()
            .find_map(|suffix| file.strip_suffix(suffix))
        else {
            continue;
        };
        if stem.contains('@') && !store(source).join(format!("{stem}.json")).exists() {
            let _ = std::fs::remove_file(store(source).join(&file));
        }
    }
    // A card copy a wake that died left behind, once its answer is gone. A wake running now
    // has its answer, so this never takes its copy away.
    for stem in names(&store(source).join(CARDS)) {
        if !store(source).join(format!("{stem}.json")).exists() {
            let _ = std::fs::remove_dir_all(store(source).join(CARDS).join(stem));
        }
    }
    let questions = waiting_dir(source);
    for file in names(&questions) {
        let Some(id) = file.strip_suffix(".json") else {
            continue;
        };
        let question = questions.join(&file);
        if generation_at(&question)
            .is_some_and(|generation| answered.contains(&(id.to_owned(), generation)))
        {
            let _ = std::fs::remove_file(question);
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
    if !is_token(answer) || !valid(text, TEXT_MAX) || !valid(by, BY_MAX) {
        return Err(error(
            "invalid_params",
            "answer, nonempty text (up to 8 KiB) and by (up to 256 bytes) are required",
        ));
    }
    let absent = || {
        error(
            "feed_answer_not_found",
            "no managed answer matches the card and token",
        )
    };
    let source_dir = super::exact_source(dir, source)?.ok_or_else(absent)?;
    if !store(&source_dir).is_dir() {
        return Err(absent());
    }
    with_store_lock(&source_dir, || {
        // An answer this herdr can't read still takes its receipt; under exactly its names,
        // as another spelling is another card's thread.
        if !exact_record(&source_dir, id, answer)? {
            return Ok(Err(absent()));
        }
        let Some(saved) = load(&source_dir, source, id, answer) else {
            return Ok(Err(absent()));
        };
        let receipt = FeedReceipt {
            status,
            text: text.trim().to_owned(),
            by: by.trim().to_owned(),
            at: stamp(now),
        };
        // One that can't be read is not taken as none: it could be the done one.
        if let Some(previous) = try_read_receipt(&source_dir, id, answer)? {
            if previous.status == status
                && previous.text == receipt.text
                && previous.by == receipt.by
            {
                // Sent again: what its first sending left pending is decided, and what the
                // files say recorded, before it is answered as taken.
                super::thread::touch(&source_dir, id, now, |_, _| Ok(()))?;
                return Ok(Ok(previous));
            }
            if previous.status == FeedReceiptStatus::Done {
                return Ok(Err(error(
                    "feed_already_done",
                    "the answer already has a done receipt",
                )));
            }
        }
        // Written ahead, under the timeline lock (inside the store lock): every receipt
        // taken is a step, in the order taken, pending until it is saved.
        let generation = saved.as_ref().ok().map(|saved| saved.generation.as_str());
        let done = status == FeedReceiptStatus::Done;
        let receipt_path = path(&source_dir, id, answer, ".receipt");
        let bytes = serde_json::to_vec(&receipt)?;
        super::thread::touch(&source_dir, id, now, |log, _| {
            if let Err(refused) = log.receipt_room(answer, done) {
                return Ok(Err(refused));
            }
            let step = super::trace::steps::receipt(generation, answer, &receipt, now, false);
            let target = log.answer_round(answer);
            let pending = super::trace::Pending {
                observe: vec![super::trace::Observed::file(
                    &source_dir,
                    &receipt_path,
                    &bytes,
                )],
                inflight: false,
            };
            let prepared = match log.prepare(step, target, pending, now) {
                Ok(prepared) => prepared,
                Err(refused) => return Ok(Err(refused)),
            };
            if let Err(err) = write_private(&receipt_path, &bytes) {
                log.abort(prepared);
                return Err(err);
            }
            log.commit(prepared);
            Ok(Ok(receipt))
        })
    })
    .map_err(write_failed)?
}

/// Each overdue alert's claim: how often it was claimed, when last, and whether a device
/// took it.
#[derive(Default, Serialize, Deserialize)]
struct OverdueClaim {
    attempts: u32,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    sent: bool,
}

/// None when the claim can't be read: no alert then, rather than one on every tick.
fn read_claim(marker: &Path) -> Option<OverdueClaim> {
    match try_read_capped(marker, SMALL_MAX_BYTES) {
        Ok(Some(bytes)) => serde_json::from_slice(&bytes).ok(),
        Ok(None) => Some(OverdueClaim::default()),
        Err(_) => None,
    }
}

/// The overdue alerts to push now: one for each answer that has waited 15 minutes for
/// its receipt, claimed under the store lock so of the servers sharing the folder only
/// one sends it. A claim whose push reached no device ([`overdue_sent`] never came) is
/// claimed again after [`OVERDUE_RETRY_SECS`], at most [`OVERDUE_TRIES`] times; one that
/// was sent to no device at all ([`overdue_unsent`]) does not count as a try.
pub(crate) fn claim_overdue(dir: &Path, now: OffsetDateTime) -> Vec<NewCard> {
    let due = |claim: &OverdueClaim| {
        !claim.sent
            && claim.attempts < OVERDUE_TRIES
            && claim
                .at
                .as_deref()
                .and_then(parse_stamp)
                .is_none_or(|at| now.unix_timestamp().saturating_sub(at) >= OVERDUE_RETRY_SECS)
    };
    let mut claimed = Vec::new();
    for source in names(dir) {
        let source_dir = dir.join(&source);
        for (answer, id) in saved_keys(&source_dir) {
            let marker = path(&source_dir, &id, &answer, ".overdue");
            if answer_time(&answer)
                .is_none_or(|at| now.unix_timestamp().saturating_sub(at) < OVERDUE_SECS)
                || !read_claim(&marker).is_some_and(|claim| due(&claim))
                || receipt_there(&source_dir, &id, &answer)
            {
                continue;
            }
            let result = with_store_lock(&source_dir, || {
                let Some(mut claim) = read_claim(&marker).filter(|claim| due(claim)) else {
                    return Ok(None);
                };
                if receipt_there(&source_dir, &id, &answer) {
                    return Ok(None);
                }
                let Some(saved) = load(&source_dir, &source, &id, &answer) else {
                    return Ok(None);
                };
                claim.attempts += 1;
                claim.at = Some(stamp(now));
                write_private(&marker, &serde_json::to_vec(&claim)?)?;
                Ok(Some(saved.ok()))
            });
            match result {
                Ok(Some(saved)) => {
                    let body = saved
                        .as_ref()
                        .and_then(|saved| serde_json::from_str::<Card>(&saved.card).ok())
                        .map_or_else(String::new, |card| card.title.chars().take(200).collect());
                    claimed.push(NewCard {
                        source: source.clone(),
                        id: format!("{id}/{answer}"),
                        title: "你的回复 15 分钟未确认执行".to_owned(),
                        body,
                        urgent: false,
                        generation: saved.map(|saved| saved.generation),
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

/// The overdue alert for `answer` to `source/id` reached a device: it is not sent again.
pub(crate) fn overdue_sent(dir: &Path, source: &str, id: &str, answer: &str) {
    if !is_name(source) || !is_name(id) || !is_token(answer) {
        return;
    }
    let source_dir = dir.join(source);
    let marker = path(&source_dir, id, answer, ".overdue");
    let result = with_store_lock(&source_dir, || {
        if !marker.exists() {
            return Ok(());
        }
        let Some(mut claim) = read_claim(&marker) else {
            return Ok(());
        };
        claim.sent = true;
        write_private(&marker, &serde_json::to_vec(&claim)?)
    });
    if let Err(err) = result {
        tracing::warn!(error = %err, "feed: couldn't record the overdue alert as sent");
    }
}

/// The overdue alert for `answer` to `source/id` was claimed but sent to no device (none
/// takes it, or this server can't push): the claim gives its try back, so the alert still
/// goes out, [`OVERDUE_RETRY_SECS`] later, once a device can take it.
pub(crate) fn overdue_unsent(dir: &Path, source: &str, id: &str, answer: &str) {
    if !is_name(source) || !is_name(id) || !is_token(answer) {
        return;
    }
    let source_dir = dir.join(source);
    let marker = path(&source_dir, id, answer, ".overdue");
    let result = with_store_lock(&source_dir, || {
        let Some(mut claim) = read_claim(&marker).filter(|claim| !claim.sent && claim.attempts > 0)
        else {
            return Ok(());
        };
        claim.attempts -= 1;
        write_private(&marker, &serde_json::to_vec(&claim)?)
    });
    if let Err(err) = result {
        tracing::warn!(error = %err, "feed: couldn't give back the overdue alert's try");
    }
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

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    /// A source in receipt mode.
    fn managed(dir: &Path, name: &str) -> PathBuf {
        let source = dir.join(name);
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        source
    }

    #[cfg(unix)]
    fn install(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn act_as(
        dir: &Path,
        source: &str,
        id: &str,
        generation: Option<&str>,
        at: OffsetDateTime,
    ) -> Result<Option<String>, ErrorBody> {
        act(
            dir,
            &FeedActParams {
                source: source.into(),
                id: id.into(),
                generation: generation.map(str::to_owned),
                action: Some("yes".into()),
                text: None,
            },
            HANDLER_TIMEOUT,
            at,
        )
    }

    fn served_at(dir: &Path, source: &str, id: &str, at: OffsetDateTime) -> FeedCardInfo {
        list(dir, at)
            .into_iter()
            .find(|card| card.source == source && card.id == id)
            .unwrap_or_else(|| panic!("{source}/{id} is not listed"))
    }

    fn served(dir: &Path, source: &str, id: &str) -> FeedCardInfo {
        served_at(dir, source, id, now())
    }

    /// Answers the card with the generation the app shows for it; returns the token.
    fn answer(dir: &Path, source: &str, id: &str, at: OffsetDateTime) -> String {
        let generation = served_at(dir, source, id, at)
            .question
            .map(|question| question.generation);
        act_as(dir, source, id, generation.as_deref(), at).unwrap();
        let reply = lookup(dir, source, id, generation.as_deref())
            .unwrap()
            .unwrap();
        assert_eq!(reply["receipt_required"], true);
        reply["answer"].as_str().unwrap().to_owned()
    }

    #[test]
    fn receipt_states_outlive_publisher_cleanup_and_close_only_with_done() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "morning-brief");
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let view = |at| list(dir, at).remove(0);
        let open = view(now());
        assert_eq!(open.state, FeedState::Unanswered);
        assert_eq!(
            open.question,
            Some(FeedQuestionRef {
                source: "morning-brief".into(),
                id: "q".into(),
                generation: "g1".into(),
            })
        );
        assert_eq!(pending_count(dir, now()), 1);
        let token = answer(dir, "morning-brief", "q", now());
        // The record is the answer: no reply file beside the card.
        assert!(!source.join("q.reply.json").exists());
        let waiting = view(now());
        assert_eq!(waiting.state, FeedState::AnsweredWaiting);
        assert_eq!(waiting.answer.as_deref(), Some(token.as_str()));
        assert_eq!(waiting.question.unwrap().id, "q");
        assert!(waiting.wake.is_none(), "no on-reply: nothing to wake");
        assert_eq!(pending_count(dir, now()), 0);
        std::fs::remove_file(source.join("q.json")).unwrap();

        let threshold = now() + secs(900);
        assert_eq!(view(threshold - secs(1)).state, FeedState::AnsweredWaiting);
        let overdue = view(threshold);
        assert_eq!(overdue.id, format!("q/{token}"));
        assert_eq!(overdue.state, FeedState::Overdue);
        assert!(overdue.read);
        assert_eq!(
            lookup(dir, "morning-brief", "q", None).unwrap().unwrap()["answer"],
            token
        );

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
                much_later + secs(1)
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
            view(much_later + ANSWERED_KEEP - secs(1)).state,
            FeedState::Done
        );
        assert!(list(dir, much_later + ANSWERED_KEEP).is_empty());
    }

    #[test]
    fn receipt_requires_nonempty_evidence_and_the_exact_answer_when_an_id_is_reused() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "fleet");
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let first = answer(dir, "fleet", "q", now());
        std::fs::write(
            source.join("q.json"),
            CARD.replace("Ship?", "Ship the next one?")
                .replace("\"g1\"", "\"second\""),
        )
        .unwrap();
        assert!(lookup(dir, "fleet", "q", None).unwrap().is_none());
        assert_eq!(
            lookup(dir, "fleet", "q", Some("g1")).unwrap().unwrap()["answer"],
            first
        );
        let second = answer(dir, "fleet", "q", now());
        assert_ne!(first, second);
        assert_eq!(
            lookup(dir, "fleet", "q", None).unwrap().unwrap()["answer"],
            second
        );
        // A token with `@` could name another id's record.
        let (time, random) = first.split_once('-').unwrap();
        let aliased = format!("{time}-x@{random}");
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
            apply("fleet/q", &aliased, "done").unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            apply("fleet/other", &first, "done").unwrap_err().code,
            "feed_answer_not_found"
        );
        apply("fleet/q", &first, "Only the first").unwrap();
        let current = served(dir, "fleet", &format!("q/{second}"));
        assert_eq!(current.state, FeedState::AnsweredWaiting);
        assert_eq!(answer_of(current.reply.as_deref().unwrap()), Some(second));
        assert_eq!(
            served(dir, "fleet", &format!("q/{first}")).state,
            FeedState::Done
        );
    }

    #[test]
    fn an_overdue_alert_is_claimed_once_and_again_only_while_no_device_took_it() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "seeding");
        for id in ["waiting", "sent", "done", "failed"] {
            std::fs::write(source.join(format!("{id}.json")), CARD).unwrap();
        }
        let waiting = answer(dir, "seeding", "waiting", now());
        let sent = answer(dir, "seeding", "sent", now());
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
            source.join("legacy.json"),
            r#"{"title":"Old","actions":[{"id":"yes","label":"Yes"}]}"#,
        )
        .unwrap();
        std::fs::write(
            source.join("legacy.reply.json"),
            json!({"action": "yes", "at": stamp(now()), "answer": answer_id(now())}).to_string(),
        )
        .unwrap();
        std::fs::write(
            source.join("expired.json"),
            json!({"title": "Deadline", "input": "Yes?", "expires": stamp(now()), "receipt_generation": "e"})
                .to_string(),
        )
        .unwrap();
        assert_eq!(pending_count(dir, now()), 0);
        assert_eq!(
            served(dir, "seeding", "legacy").state,
            FeedState::LegacyAnswered
        );
        assert_eq!(served(dir, "seeding", "expired").state, FeedState::Expired);
        assert!(claim_overdue(dir, now() + secs(899)).is_empty());

        let threshold = now() + secs(900);
        let mut alerts = std::thread::scope(|scope| {
            let second = scope.spawn(|| claim_overdue(dir, threshold));
            let mut first = claim_overdue(dir, threshold);
            first.extend(second.join().unwrap());
            first
        });
        alerts.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(alerts.len(), 2, "one claim per answer across tickers");
        assert_eq!(alerts[1].id, format!("waiting/{waiting}"));
        assert_eq!(alerts[1].overdue_answer.as_deref(), Some(waiting.as_str()));
        assert_eq!(alerts[1].generation.as_deref(), Some("g1"));
        assert_eq!(alerts[1].body, "Ship?");
        // The push of one reached a device; the other's reached none.
        overdue_sent(dir, "seeding", "sent", &sent);
        assert!(claim_overdue(dir, threshold + secs(20)).is_empty());
        let mut at = threshold;
        for _ in 1..OVERDUE_TRIES {
            at += secs(OVERDUE_RETRY_SECS as u64);
            let again = claim_overdue(dir, at);
            assert_eq!(again.len(), 1);
            assert_eq!(again[0].id, format!("waiting/{waiting}"));
        }
        assert!(
            claim_overdue(dir, at + secs(3600)).is_empty(),
            "a bounded number of tries"
        );
        // An alert sent to no device (no phone takes it yet) keeps its tries.
        std::fs::write(source.join("nophone.json"), CARD).unwrap();
        let nophone = answer(dir, "seeding", "nophone", now());
        let mut at = threshold;
        for _ in 0..OVERDUE_TRIES + 3 {
            let claimed = claim_overdue(dir, at);
            assert_eq!(claimed.len(), 1, "claimed again at {at}");
            assert_eq!(claimed[0].id, format!("nophone/{nophone}"));
            overdue_unsent(dir, "seeding", "nophone", &nophone);
            assert!(
                claim_overdue(dir, at + secs(20)).is_empty(),
                "not before the retry"
            );
            at += secs(OVERDUE_RETRY_SECS as u64);
        }
        overdue_sent(dir, "seeding", "nophone", &nophone);
        overdue_unsent(dir, "seeding", "nophone", &nophone);
        assert!(
            claim_overdue(dir, at + secs(3600)).is_empty(),
            "sent stays sent"
        );
        assert_eq!(
            served_at(dir, "seeding", &format!("waiting/{waiting}"), at).state,
            FeedState::Overdue
        );
    }

    #[test]
    fn act_takes_the_generation_the_app_showed() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "fleet");
        std::fs::write(source.join("q.json"), CARD).unwrap();
        assert_eq!(
            act_as(dir, "fleet", "q", None, now()).unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            act_as(dir, "fleet", "q", Some("g0"), now())
                .unwrap_err()
                .code,
            "feed_card_changed"
        );
        // The publisher asks again under the same id while the app still shows g1.
        std::fs::write(source.join("q.json"), CARD.replace("\"g1\"", "\"g2\"")).unwrap();
        assert_eq!(
            act_as(dir, "fleet", "q", Some("g1"), now())
                .unwrap_err()
                .code,
            "feed_card_changed"
        );
        assert!(lookup(dir, "fleet", "q", None).unwrap().is_none());
        act_as(dir, "fleet", "q", Some("g2"), now()).unwrap();
        assert_eq!(
            lookup(dir, "fleet", "q", None).unwrap().unwrap()["receipt_generation"],
            "g2"
        );
        // A source not in receipt mode takes no generation, and checks one it is sent.
        let legacy = dir.join("kg");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("c.json"), CARD).unwrap();
        assert_eq!(
            act_as(dir, "kg", "c", Some("g9"), now()).unwrap_err().code,
            "feed_card_changed"
        );
        act_as(dir, "kg", "c", Some("g1"), now()).unwrap();
        assert!(legacy.join("c.reply.json").is_file());
        std::fs::write(
            legacy.join("d.json"),
            r#"{"title":"Plain","actions":[{"id":"yes","label":"Yes"}]}"#,
        )
        .unwrap();
        act_as(dir, "kg", "d", None, now()).unwrap();
    }

    #[test]
    fn receipt_mode_types_into_no_pane_and_a_reply_file_left_before_it_still_stands() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "agents");
        // A card a publisher wrote: its answer is a record, no reply file.
        std::fs::write(
            source.join("a.json"),
            json!({
                "title": "Deploy?", "receipt_generation": "ga",
                "actions": [{"id": "yes", "label": "Deploy"}]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(act_as(dir, "agents", "a", Some("ga"), now()).unwrap(), None);
        assert!(!source.join("a.reply.json").exists());
        assert_eq!(
            ask(
                dir,
                "agents",
                json!({"title": "t", "input": "?"}),
                None,
                now()
            )
            .unwrap_err()
            .code,
            "feed_wait_required"
        );
        // A reply file from before the switch still answers its card.
        std::fs::write(source.join("b.json"), CARD.replace("\"g1\"", "\"gb\"")).unwrap();
        std::fs::write(
            source.join("b.reply.json"),
            json!({"action": "yes", "at": stamp(now()), "answer": answer_id(now())}).to_string(),
        )
        .unwrap();
        assert_eq!(served(dir, "agents", "b").state, FeedState::LegacyAnswered);
        assert_eq!(pending_count(dir, now()), 0);
        assert_eq!(
            act_as(dir, "agents", "b", Some("gb"), now())
                .unwrap_err()
                .code,
            "feed_already_answered"
        );
        // One that says it answers another generation is not this card's.
        std::fs::write(
            source.join("b.reply.json"),
            json!({"action": "yes", "answer": answer_id(now()), "receipt_generation": "old"})
                .to_string(),
        )
        .unwrap();
        assert_eq!(served(dir, "agents", "b").state, FeedState::Unanswered);
        act_as(dir, "agents", "b", Some("gb"), now()).unwrap();
        // A reply file appearing after the answer changes nothing.
        std::fs::write(
            source.join("a.reply.json"),
            json!({"action": "no", "answer": answer_id(now())}).to_string(),
        )
        .unwrap();
        let answered = lookup(dir, "agents", "a", None).unwrap().unwrap();
        assert_eq!(answered["action"], "yes");
        assert_eq!(answered["receipt_generation"], "ga");
    }

    #[cfg(unix)]
    #[test]
    fn a_blocking_ask_is_read_with_feed_reply_and_its_question_retired() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("source");
        std::fs::create_dir(&source).unwrap();
        install(&source.join("on-reply"), "#!/bin/sh\ntouch called\n");
        let id = ask_with_mode(
            dir,
            "source",
            serde_json::from_str(CARD).unwrap(),
            None,
            now(),
            true,
        )
        .unwrap();
        let question = waiting_dir(&source).join(format!("{id}.json"));
        assert!(!source.join(format!("{id}.json")).exists());
        let text = std::fs::read(&question).unwrap();
        assert_eq!(pending_count(dir, now()), 1);
        assert_eq!(served(dir, "source", &id).question.unwrap().generation, id);
        let token = answer(dir, "source", &id, now());
        assert!(!source.join("called").exists());
        assert!(!source.join(format!("{id}{REPLY_SUFFIX}")).exists());
        assert!(!question.exists());
        assert_eq!(pending_count(dir, now()), 0);
        assert_eq!(
            lookup(dir, "source", &id, None).unwrap().unwrap()["answer"],
            token
        );
        assert_eq!(
            lookup(dir, "source", &id, Some(&id)).unwrap().unwrap()["answer"],
            token
        );
        // One left behind by a server that died after the answer is retired on the tick.
        std::fs::write(&question, text).unwrap();
        assert_eq!(pending_count(dir, now()), 0);
        tick(dir, now());
        assert!(!question.exists());
        assert!(!source.join("called").exists());
    }

    #[test]
    fn retention_runs_on_the_tick_and_a_done_live_card_never_reopens() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "agents");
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
        tick(dir, later);
        assert!(list(dir, later).is_empty());
        assert!(claim_overdue(dir, later).is_empty());
        assert_eq!(pending_count(dir, later), 0);
        assert!(path(&source, "q", &token, ".receipt").is_file());
        // What a cut-short commit left beside no answer goes on the tick.
        let orphan = path(&source, "q", "1800000000-00000000000000ff", ".wake");
        std::fs::write(&orphan, b"{}").unwrap();
        tick(dir, now());
        assert!(!orphan.exists());
        assert!(path(&source, "q", &token, ".receipt").is_file());
        // Once the card is gone the tick drops the answer, with no new answer needed.
        std::fs::remove_file(source.join("q.json")).unwrap();
        tick(dir, later);
        for suffix in [".json", ".receipt", ".overdue"] {
            assert!(!path(&source, "q", &token, suffix).exists(), "{suffix}");
        }
    }

    #[test]
    fn a_reused_id_binds_listing_answering_lookup_and_pushes_to_its_generation() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "fleet");
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let first = answer(dir, "fleet", "q", now());

        // Another question under the same id, without a generation: never covered by the
        // old answer, never answerable, never counted.
        std::fs::write(
            source.join("q.json"),
            r#"{"title":"Delete prod?","actions":[{"id":"yes","label":"Yes"}]}"#,
        )
        .unwrap();
        let unnamed = served(dir, "fleet", "q");
        assert_eq!(unnamed.error.as_deref(), Some(MISSING_GENERATION));
        assert_eq!(unnamed.state, FeedState::Informational);
        assert!(unnamed.question.is_none());
        assert_eq!(
            served(dir, "fleet", &format!("q/{first}")).state,
            FeedState::AnsweredWaiting
        );
        assert_eq!(pending_count(dir, now()), 0);
        assert!(new_cards(dir, &dir.join("seen-unnamed"), now()).is_empty());
        assert!(lookup(dir, "fleet", "q", None).unwrap().is_none());
        assert_eq!(
            act_as(dir, "fleet", "q", None, now()).unwrap_err().code,
            "feed_card_invalid"
        );

        // Asked again under a new generation: open, and the old answer is not its.
        std::fs::write(source.join("q.json"), CARD.replace("\"g1\"", "\"g2\"")).unwrap();
        let fresh = served(dir, "fleet", "q");
        assert_eq!(fresh.state, FeedState::Unanswered);
        assert_eq!(fresh.question.unwrap().generation, "g2");
        assert_eq!(pending_count(dir, now()), 1);
        assert!(lookup(dir, "fleet", "q", None).unwrap().is_none());
        let second = answer(dir, "fleet", "q", now());
        assert_ne!(first, second);
        assert_eq!(
            lookup(dir, "fleet", "q", None).unwrap().unwrap()["answer"],
            second
        );

        // An edit that keeps the generation is the same question: it stays answered.
        std::fs::write(
            source.join("q.json"),
            CARD.replace("\"g1\"", "\"g2\"")
                .replace("Ship?", "Ship it now?"),
        )
        .unwrap();
        assert_eq!(pending_count(dir, now()), 0);
        assert_eq!(
            act_as(dir, "fleet", "q", Some("g2"), now())
                .unwrap_err()
                .code,
            "feed_already_answered"
        );

        // The question asked again under a new generation is pushed as a new card.
        let seen = dir.join("seen");
        assert!(
            new_cards(dir, &seen, now()).is_empty(),
            "the first look pushes no backlog"
        );
        std::fs::write(source.join("q.json"), CARD.replace("\"g1\"", "\"g4\"")).unwrap();
        let pushed = new_cards(dir, &seen, now());
        assert_eq!(pushed.len(), 1);
        assert_eq!(pushed[0].id, "q");
        assert_eq!(pushed[0].generation.as_deref(), Some("g4"));
        assert!(new_cards(dir, &seen, now()).is_empty());
        // No two questions share a push key: names hold no `/`.
        let key = |id: &str, generation: Option<&str>| {
            push_key(&FeedCardInfo {
                source: "fleet".into(),
                id: id.into(),
                question: generation.map(|generation| FeedQuestionRef {
                    source: "fleet".into(),
                    id: id.into(),
                    generation: generation.into(),
                }),
                ..Default::default()
            })
        };
        assert_eq!(key("a@b", None), "fleet/a@b");
        assert_eq!(key("a", Some("b")), "fleet/a/b");
        assert_eq!(key("ask-1", Some("ask-1")), "fleet/ask-1");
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
        let reply = lookup(dir, "agents", &blocking, None).unwrap().unwrap();
        assert_eq!(reply["answer"], token);
        assert_eq!(reply["receipt_generation"], blocking.as_str());
        assert_eq!(reply["source"], "agents");
        assert_eq!(reply["id"], blocking.as_str());
        let plain = ask(dir, "agents", card, None, now()).unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(source.join(format!("{plain}.json"))).unwrap())
                .unwrap();
        assert_eq!(written["receipt_generation"], plain.as_str());
    }

    #[cfg(unix)]
    #[test]
    fn on_reply_is_woken_until_it_takes_the_answer_and_never_after_a_receipt() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "seeding");
        // Fails until `ok` exists; counts its runs and keeps what it read.
        install(
            &source.join("on-reply"),
            "#!/bin/sh\ncat > stdin.json\necho run >> runs\n[ -f ok ] || { echo not yet >&2; exit 1; }\necho taken\n",
        );
        let runs =
            || std::fs::read_to_string(source.join("runs")).map_or(0, |text| text.lines().count());
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let output = act_as(dir, "seeding", "q", Some("g1"), now())
            .unwrap()
            .unwrap();
        assert!(output.contains("on-reply failed"), "{output}");
        assert_eq!(runs(), 1);
        let stdin: serde_json::Value =
            serde_json::from_slice(&std::fs::read(source.join("stdin.json")).unwrap()).unwrap();
        assert_eq!(stdin["source"], "seeding");
        assert_eq!(stdin["id"], "q");
        assert_eq!(stdin["receipt_generation"], "g1");
        assert_eq!(stdin["receipt_required"], true);
        let token = stdin["answer"].as_str().unwrap().to_owned();
        let wake = served(dir, "seeding", &format!("q/{token}")).wake.unwrap();
        assert_eq!(wake.status, FeedWakeStatus::Pending);
        assert_eq!(wake.attempts, 1);
        assert_eq!(wake.next, Some(stamp(now() + secs(60))));
        assert!(wake.detail.unwrap().contains("not yet"));

        tick(dir, now() + secs(30));
        assert_eq!(runs(), 1, "not due yet");
        std::fs::write(source.join("ok"), b"").unwrap();
        tick(dir, now() + secs(60));
        assert_eq!(runs(), 2);
        let card = served(dir, "seeding", &format!("q/{token}"));
        let wake = card.wake.unwrap();
        assert_eq!(wake.status, FeedWakeStatus::Woken);
        assert_eq!(wake.detail.as_deref(), Some("taken"));
        assert_eq!(wake.next, None);
        assert_eq!(
            card.state,
            FeedState::AnsweredWaiting,
            "a wake is no receipt"
        );
        tick(dir, now() + secs(3600));
        assert_eq!(runs(), 2, "taken: never woken again");

        // An answer whose asker already reported is not woken again.
        std::fs::remove_file(source.join("ok")).unwrap();
        std::fs::write(source.join("r.json"), CARD).unwrap();
        act_as(dir, "seeding", "r", Some("g1"), now()).unwrap();
        assert_eq!(runs(), 3);
        let reported = lookup(dir, "seeding", "r", None).unwrap().unwrap()["answer"]
            .as_str()
            .unwrap()
            .to_owned();
        record(
            dir,
            "seeding/r",
            &reported,
            FeedReceiptStatus::Failed,
            "Draft gone",
            "judge",
            now(),
        )
        .unwrap();
        tick(dir, now() + secs(3600));
        assert_eq!(runs(), 3);

        // A day after the answer herdr stops trying; recovery wakes it again.
        std::fs::write(source.join("s.json"), CARD).unwrap();
        act_as(dir, "seeding", "s", Some("g1"), now()).unwrap();
        assert_eq!(runs(), 4);
        let stuck = lookup(dir, "seeding", "s", None).unwrap().unwrap()["answer"]
            .as_str()
            .unwrap()
            .to_owned();
        tick(dir, now() + secs(24 * 3600));
        assert_eq!(runs(), 5);
        let wake = served(dir, "seeding", &format!("s/{stuck}")).wake.unwrap();
        assert_eq!(wake.status, FeedWakeStatus::Failed);
        tick(dir, now() + secs(48 * 3600));
        assert_eq!(runs(), 5);
        let held = std::fs::OpenOptions::new()
            .write(true)
            .open(path(&source, "s", &stuck, ".lock"))
            .unwrap();
        held.lock().unwrap();
        assert_eq!(
            recover(dir, "seeding/s", &stuck, HANDLER_TIMEOUT, now())
                .unwrap_err()
                .code,
            "feed_wake_in_progress"
        );
        drop(held);
        std::fs::write(source.join("ok"), b"").unwrap();
        let (wake, output) = recover(dir, "seeding/s", &stuck, HANDLER_TIMEOUT, now()).unwrap();
        assert_eq!(output.as_deref(), Some("taken"));
        assert_eq!(wake.status, FeedWakeStatus::Woken);
        assert_eq!(runs(), 6);
        record(
            dir,
            "seeding/s",
            &stuck,
            FeedReceiptStatus::Done,
            "Approved",
            "judge",
            now(),
        )
        .unwrap();
        assert_eq!(
            recover(dir, "seeding/s", &stuck, HANDLER_TIMEOUT, now())
                .unwrap_err()
                .code,
            "feed_recovery_unavailable"
        );
        assert_eq!(
            recover(dir, "seeding/s", "nope", HANDLER_TIMEOUT, now())
                .unwrap_err()
                .code,
            "invalid_params"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_handler_deadline_covers_a_reply_it_never_reads() {
        let root = TestDir::new();
        let handler = root.0.join("on-reply");
        install(&handler, "#!/bin/sh\nexec sleep 30\n");
        let started = Instant::now();
        let failed = run_handler(
            &handler,
            &root.0.join("card.json"),
            &vec![b'x'; 1 << 20],
            secs(1),
        )
        .unwrap_err();
        assert!(failed.contains("was stopped"), "{failed}");
        assert!(started.elapsed() < secs(10));
    }

    #[test]
    fn an_answer_in_another_format_is_listed_kept_and_blocks_a_new_one() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "fleet");
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let token = answer(dir, "fleet", "q", now());
        let stored_path = path(&source, "q", &token, ".json");
        let mut stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&stored_path).unwrap()).unwrap();
        assert_eq!(stored["v"], 1);
        // As a later herdr might store it.
        stored["v"] = json!(2);
        std::fs::write(&stored_path, stored.to_string()).unwrap();
        std::fs::write(source.join("q.json"), CARD.replace("\"g1\"", "\"g2\"")).unwrap();
        let kept = served(dir, "fleet", &format!("q/{token}"));
        assert!(kept
            .error
            .as_deref()
            .unwrap()
            .contains("another herdr version"));
        assert_eq!(kept.state, FeedState::AnsweredWaiting);
        assert_eq!(kept.answer.as_deref(), Some(token.as_str()));
        assert_eq!(served(dir, "fleet", "q").error.as_deref(), Some(UNREADABLE));
        assert_eq!(pending_count(dir, now()), 0);
        assert_eq!(
            act_as(dir, "fleet", "q", Some("g2"), now())
                .unwrap_err()
                .code,
            "feed_answer_unreadable"
        );
        // Its asker can still close it, and retention never drops it.
        record(
            dir,
            "fleet/q",
            &token,
            FeedReceiptStatus::Done,
            "done",
            "worker",
            now(),
        )
        .unwrap();
        std::fs::remove_file(source.join("q.json")).unwrap();
        tick(dir, now() + ANSWERED_KEEP + secs(1));
        assert!(stored_path.exists());
        // A source taken out of receipt mode refuses it too.
        std::fs::remove_file(source.join(".receipt-mode")).unwrap();
        std::fs::write(source.join("q.json"), CARD.replace("\"g1\"", "\"g3\"")).unwrap();
        assert_eq!(
            act_as(dir, "fleet", "q", None, now()).unwrap_err().code,
            "feed_answer_unreadable"
        );
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        // One with no format at all is the same.
        stored.as_object_mut().unwrap().remove("v");
        std::fs::write(&stored_path, stored.to_string()).unwrap();
        assert!(served(dir, "fleet", &format!("q/{token}")).error.is_some());
    }

    #[test]
    fn a_full_mark_request_fits_the_frame_and_a_larger_one_is_refused() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        // The longest names a full request may hold.
        let name = "n".repeat(MARK_MAX_NAME_BYTES / MARK_MAX_CARDS / 2);
        let cards = |count, name: &str| FeedMarkParams {
            cards: (0..count)
                .map(|_| crate::api::schema::FeedCardRef {
                    source: name.to_owned(),
                    id: name.to_owned(),
                    generation: None,
                })
                .collect(),
            read: true,
        };
        let full = crate::api::schema::Request {
            id: "cli:feed:x".into(),
            method: crate::api::schema::Method::FeedMark(cards(MARK_MAX_CARDS, &name)),
        };
        assert!(serde_json::to_vec(&full).unwrap().len() < 1024 * 1024);
        mark(dir, &cards(MARK_MAX_CARDS, &name)).unwrap();
        assert_eq!(
            mark(dir, &cards(MARK_MAX_CARDS + 1, "n")).unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            mark(dir, &cards(MARK_MAX_CARDS, &format!("{name}nn")))
                .unwrap_err()
                .code,
            "invalid_params"
        );
        // One long name alone is fine.
        mark(dir, &cards(1, &"n".repeat(MARK_NAME_MAX))).unwrap();
    }

    #[test]
    fn a_question_keeps_the_mode_it_was_posted_in() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("agents");
        // Asked before the source switched to receipt mode.
        let card = json!({"title": "Ship?", "actions": [{"id": "yes", "label": "Yes"}]});
        let plain = ask(dir, "agents", card.clone(), None, now()).unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(source.join(format!("{plain}.json"))).unwrap())
                .unwrap();
        assert_eq!(written["receipt_mode"], false);
        // An older herdr's pane ask: an asker, no mode.
        std::fs::write(
            source.join("pane.json"),
            json!({
                "title": "Deploy?", "actions": [{"id": "yes", "label": "Deploy"}],
                "asker": {"session": "nowhere", "pane_id": "w1:p1", "agent": "jarvis"}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        // Both are still answered the way they were asked: a reply file, no record.
        assert_eq!(served(dir, "agents", &plain).error, None);
        assert_eq!(served(dir, "agents", "pane").error, None);
        act_as(dir, "agents", &plain, Some(&plain), now()).unwrap();
        assert!(source.join(format!("{plain}.reply.json")).is_file());
        let output = act_as(dir, "agents", "pane", None, now()).unwrap().unwrap();
        assert!(output.starts_with("Not delivered: jarvis"), "{output}");
        assert!(source.join("pane.reply.json").is_file());
        assert!(all(dir, None).saved.is_empty());
        assert_eq!(
            served(dir, "agents", &plain).state,
            FeedState::LegacyAnswered
        );
        // A question asked now takes the marker's way: blocking only, without the mode.
        let blocking = ask_with_mode(dir, "agents", card, None, now(), true).unwrap();
        let written: serde_json::Value = serde_json::from_slice(
            &std::fs::read(waiting_dir(&source).join(format!("{blocking}.json"))).unwrap(),
        )
        .unwrap();
        assert!(written.get("receipt_mode").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn on_reply_reads_the_card_it_answers_even_after_the_publisher_asked_again() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "seeding");
        // Keeps the generation of the card it was given and where that card was; fails once.
        install(
            &source.join("on-reply"),
            "#!/bin/sh\ngrep -o '\"g[0-9]\"' \"$1\" >> cards\nbasename \"$1\" >> names\ndirname \"$1\" > where\n[ -f ok ] || { touch ok; exit 1; }\n",
        );
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let token = answer(dir, "seeding", "q", now());
        // The publisher asks again under the same id before the hook took the answer.
        std::fs::write(source.join("q.json"), CARD.replace("\"g1\"", "\"g2\"")).unwrap();
        tick(dir, now() + secs(60));
        let read = |name: &str| std::fs::read_to_string(source.join(name)).unwrap();
        assert_eq!(
            read("cards"),
            "\"g1\"\n\"g1\"\n",
            "both runs read the answered card"
        );
        assert_eq!(read("names"), "q.json\nq.json\n");
        let copy = PathBuf::from(read("where").trim());
        assert_ne!(copy, source);
        assert!(!copy.exists(), "the copy goes after the run");
        assert_eq!(
            served(dir, "seeding", &format!("q/{token}"))
                .wake
                .unwrap()
                .status,
            FeedWakeStatus::Woken
        );
        // A copy a wake that died left behind goes once its answer is gone.
        let stale = snapshot_dir(&source, "gone", "1800000000-00000000000000ff");
        std::fs::create_dir_all(&stale).unwrap();
        tick(dir, now() + secs(120));
        assert!(!stale.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_forced_wake_checks_for_a_done_receipt_under_the_answers_lock() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = managed(dir, "seeding");
        install(&source.join("on-reply"), "#!/bin/sh\necho run >> runs\n");
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let token = answer(dir, "seeding", "q", now());
        let runs = || {
            std::fs::read_to_string(source.join("runs"))
                .unwrap()
                .lines()
                .count()
        };
        assert_eq!(runs(), 1);
        let saved = read_saved(&source, "seeding", "q", &token).unwrap();
        // A failed receipt leaves recovery open.
        record(
            dir,
            "seeding/q",
            &token,
            FeedReceiptStatus::Failed,
            "Retry later",
            "judge",
            now(),
        )
        .unwrap();
        assert!(matches!(
            wake(&source, &saved, HANDLER_TIMEOUT, now(), true),
            Woke::Ran(Ok(_))
        ));
        assert_eq!(runs(), 2);
        // A done receipt recorded after recovery looked, before it took the lock.
        record(
            dir,
            "seeding/q",
            &token,
            FeedReceiptStatus::Done,
            "Posted",
            "judge",
            now(),
        )
        .unwrap();
        assert!(matches!(
            wake(&source, &saved, HANDLER_TIMEOUT, now(), true),
            Woke::Skipped
        ));
        assert_eq!(runs(), 2);
        assert_eq!(
            recover(dir, "seeding/q", &token, HANDLER_TIMEOUT, now())
                .unwrap_err()
                .code,
            "feed_recovery_unavailable"
        );
    }
}
