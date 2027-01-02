//! Answered cards put away: after [`super::ANSWERED_KEEP`] what herdr keeps of an answer moves
//! to `<source>/.herdr/archive/<month>/`, where nothing but `feed.older` opens it, so a reading
//! of the Feed costs the same however many years are kept. Nothing put away is ever deleted.
//!
//! A month's folder (UTC, of the answer) is laid out as a source's own, so what reads a source
//! reads it too: `.herdr/<answer>@<id>.json` + `.reply.json`, and `.herdr/receipts/`. The
//! images of its cards are beside the months, the question's in `images/<id>/` and the owner's
//! in `owner-images/<answer>/`, put there before the records go: what tidies the live folders,
//! an older herdr's too, knows nothing of the archive and removes what no live record names.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use time::OffsetDateTime;

use super::{
    answer_time, images::IMAGES_DIR, is_name, messages, names, owner_images, private_dir,
    read_capped, receipts, requests, write_private, ANSWERED_KEEP, REPLY_SUFFIX, STATE_DIR,
};

const DIR: &str = "archive";
/// Beside the months: the owner's requests the cards put away were published for, one a line,
/// so none of them is taken for one no card has taken on.
const TAKEN: &str = "taken";
const OWNERS: &str = "owner-images";

fn root(source_dir: &Path) -> PathBuf {
    source_dir.join(STATE_DIR).join(DIR)
}

/// The months put away of a source, newest first, each with its folder; an error when they can't
/// all be told, so a missing one is never taken for none.
pub(super) fn months(source_dir: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(root(source_dir)) {
        Ok(entries) => entries,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Vec::new())
        }
        Err(err) => return Err(err),
    };
    let mut months = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() == 7 && name.starts_with(|first: char| first.is_ascii_digit()) {
            // Its records are read leniently after this, so that they can be is asked here.
            for dir in [entry.path().join(STATE_DIR), receipts::store(&entry.path())] {
                match std::fs::read_dir(&dir) {
                    Err(err) if err.kind() != ErrorKind::NotFound => return Err(err),
                    _ => {}
                }
            }
            months.push((name, entry.path()));
        }
    }
    months.sort_unstable_by(|a, b| b.cmp(a));
    Ok(months)
}

/// The folders of a source's archive that hold images: of questions, and the owner's.
pub(super) fn images(source_dir: &Path) -> PathBuf {
    root(source_dir).join(IMAGES_DIR)
}
pub(super) fn owners_images(source_dir: &Path) -> PathBuf {
    root(source_dir).join(OWNERS)
}

/// The month an answer given at `at` is put away under.
pub(super) fn month(at: i64) -> Option<String> {
    let at = OffsetDateTime::from_unix_timestamp(at).ok()?;
    Some(format!("{:04}-{:02}", at.year(), u8::from(at.month())))
}

/// The requests the cards put away were published for.
pub(super) fn taken(source_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(root(source_dir).join(TAKEN))
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

fn note_taken(source_dir: &Path, card: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let Some(token) = requests::taken_by(card).filter(|token| !token.contains(['\n', '\r'])) else {
        return Ok(());
    };
    if taken(source_dir).contains(&token) {
        return Ok(());
    }
    private_dir(&root(source_dir))?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root(source_dir).join(TAKEN))?
        .write_all(format!("{token}\n").as_bytes())
}

/// Gives the file `from` a second name `to`. One there already counts only when it holds the
/// same, and one gone from `from` only when it is at `to`: put there by a tick that died, or by
/// another server.
fn second(from: &Path, to: &Path) -> std::io::Result<()> {
    let linked = std::fs::hard_link(from, to);
    let Err(err) = linked else { return Ok(()) };
    let here = match std::fs::read(from) {
        Ok(here) => here,
        Err(gone) if gone.kind() == ErrorKind::NotFound && to.is_file() => return Ok(()),
        Err(err) => return Err(err),
    };
    match std::fs::read(to) {
        Ok(there) if there == here => Ok(()),
        // Another volume, or no links there.
        Err(none) if none.kind() == ErrorKind::NotFound => write_private(to, &here),
        _ => Err(err),
    }
}

/// Gives every file of the folder `from`, if there is one, a second name in `parent/<name>/`,
/// the owner's images' note ([`owner_images::NOTE`]) last: once it is there, all are.
fn second_folder(from: &Path, parent: &Path, name: &str) -> std::io::Result<()> {
    let mut files = match std::fs::read_dir(from) {
        Ok(files) => files.collect::<std::io::Result<Vec<_>>>()?,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    files.sort_by_key(|file| file.file_name() == owner_images::NOTE);
    private_dir(parent)?;
    private_dir(&parent.join(name))?;
    for file in files {
        second(&file.path(), &parent.join(name).join(file.file_name()))?;
    }
    Ok(())
}

/// Puts the images the owner sent with answers about to be put away (two days before) into the
/// archive of their card's source. Before [`put_away`], which waits for them.
pub(super) fn keep_owners_images(kept: &Path, feeds: &Path, now: OffsetDateTime) {
    let soon = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64 + 2 * 24 * 60 * 60;
    for token in names(kept) {
        if messages::minted(&token).is_none_or(|at| at > soon) {
            continue;
        }
        let Some(of) = owner_images::note(&kept.join(&token)).filter(|of| of.kind == "answer")
        else {
            continue;
        };
        let source_dir = feeds.join(&of.source);
        if !is_name(&of.source) || !source_dir.join(STATE_DIR).is_dir() {
            continue;
        }
        let parent = owners_images(&source_dir);
        if has_owners_images(&source_dir, &token) {
            continue;
        }
        let done = private_dir(&root(&source_dir))
            .and_then(|()| second_folder(&kept.join(&token), &parent, &token));
        if let Err(err) = done {
            tracing::warn!(error = %err, "feed: couldn't put the owner's images away");
        }
    }
}

fn has_owners_images(source_dir: &Path, answer: &str) -> bool {
    owners_images(source_dir)
        .join(answer)
        .join(owner_images::NOTE)
        .is_file()
}

/// One answer's record, on its way to the archive.
pub(super) struct Record<'a> {
    pub(super) id: &'a str,
    pub(super) answer: &'a str,
    pub(super) card: &'a str,
    pub(super) reply: &'a str,
    /// Its files, in the order they leave.
    pub(super) files: &'a [String],
}

/// Moves a record from the source's `.herdr`, or `inside` it. All of it is in both places before
/// the first file leaves the old one, its images too, so an answer is never half there, whenever
/// herdr dies; the next tick goes on from any point. False when its images are not there yet.
pub(super) fn put_away(
    source_dir: &Path,
    inside: Option<&str>,
    record: &Record,
) -> std::io::Result<bool> {
    let Some(month) = answer_time(record.answer).and_then(month) else {
        return Ok(false);
    };
    let with_images = serde_json::from_str::<serde_json::Value>(record.reply).is_ok_and(|reply| {
        reply["images"]
            .as_array()
            .is_some_and(|images| !images.is_empty())
    });
    if with_images && !has_owners_images(source_dir, record.answer) {
        return Ok(false);
    }
    let mut from = source_dir.join(STATE_DIR);
    let mut to = root(source_dir);
    private_dir(&to)?;
    note_taken(source_dir, record.card)?;
    second_folder(
        &from.join(IMAGES_DIR).join(record.id),
        &images(source_dir),
        record.id,
    )?;
    for part in [month.as_str(), STATE_DIR].into_iter().chain(inside) {
        to.push(part);
        private_dir(&to)?;
    }
    from.extend(inside);
    for file in record.files {
        second(&from.join(file), &to.join(file))?;
    }
    for file in record.files {
        match std::fs::remove_file(from.join(file)) {
            Err(err) if err.kind() != ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    Ok(true)
}

/// Puts away the old-style answers of a source that are older than [`ANSWERED_KEEP`].
pub(super) fn tick(source_dir: &Path, now: OffsetDateTime) {
    let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
    let state = source_dir.join(STATE_DIR);
    for file in names(&state) {
        let Some((answer, id)) = file
            .strip_suffix(".json")
            .filter(|_| !file.ends_with(REPLY_SUFFIX))
            .and_then(|name| name.split_once('@'))
            .filter(|(answer, _)| answer_time(answer).is_some_and(|at| at <= oldest))
        else {
            continue;
        };
        let name = format!("{answer}@{id}{REPLY_SUFFIX}");
        // The reply leaves first: gone here it is in the archive, or the answer never stood, and
        // then it stays where it is, listed nowhere.
        let reply = read_capped(&state.join(&name)).or_else(|_| {
            let month = answer_time(answer).and_then(month).unwrap_or_default();
            read_capped(&root(source_dir).join(month).join(STATE_DIR).join(&name))
        });
        let (Ok(card), Ok(reply)) = (read_capped(&state.join(&file)), reply) else {
            continue;
        };
        let record = Record {
            id,
            answer,
            card: &card,
            reply: &reply,
            files: &[name, file.clone()],
        };
        if let Err(err) = put_away(source_dir, None, &record) {
            tracing::warn!(error = %err, "feed: couldn't put an old answer away");
        }
    }
}

/// Whether an answer of card `id` of `source_dir` is put away.
pub(super) fn holds(source_dir: &Path, id: &str) -> std::io::Result<bool> {
    let of_card = |name: &String| {
        name.strip_suffix(".json")
            .and_then(|stem| stem.split_once('@'))
            .is_some_and(|(answer, of)| of == id && messages::is_token(answer))
    };
    for (_, month) in months(source_dir)? {
        for dir in [month.join(STATE_DIR), receipts::store(&month)] {
            if messages::names(&dir)?.iter().any(of_card) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::feed::{gather, list, older, MAX_CARDS, OLDER_PAGE};

    const DAY: i64 = 24 * 60 * 60;

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
    }

    fn write(path: PathBuf, text: &str, at: i64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        let at = OffsetDateTime::from_unix_timestamp(at).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(at.into())
            .unwrap();
    }

    fn stamp(at: i64) -> String {
        OffsetDateTime::from_unix_timestamp(at)
            .unwrap()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    }

    /// An old-style answer, and one in receipt mode, done the same second; their records' names.
    fn answers(source: &Path, n: u64, at: i64, card: &str) -> [String; 2] {
        let [old, new] = [n * 2, n * 2 + 1].map(|n| format!("{at}-{n:016x}"));
        let reply = |answer: &str| {
            serde_json::json!({"answer": answer, "text": "yes", "at": stamp(at)}).to_string()
        };
        let state = source.join(STATE_DIR);
        write(state.join(format!("{old}@a.json")), card, at - 60);
        write(state.join(format!("{old}@a.reply.json")), &reply(&old), at);
        let saved = serde_json::json!({
            "v": 1, "source": "fleet", "id": "b", "generation": format!("g{n}"), "answer": new,
            "sequence": n, "wake": false, "card": card, "reply": reply(&new),
            "modified": std::time::SystemTime::from(OffsetDateTime::from_unix_timestamp(at - 60).unwrap()),
        });
        let store = receipts::store(source);
        write(store.join(format!("{new}@b.json")), &saved.to_string(), at);
        let done =
            serde_json::json!({"status": "done", "text": "did it", "by": "x", "at": stamp(at)});
        write(
            store.join(format!("{new}@b.receipt")),
            &done.to_string(),
            at,
        );
        [format!("{old}@a"), format!("{new}@b")]
    }

    fn tick_all(feeds: &Path) {
        receipts::tick(feeds, now());
        tick(&feeds.join("fleet"), now());
    }

    #[test]
    fn old_answers_are_put_away_whole_and_every_card_is_on_exactly_one_page() {
        let root = std::env::temp_dir().join(crate::persist::gram::new_id());
        let (feeds, source) = (root.join("feeds"), root.join("feeds").join("fleet"));
        let card = r#"{"title":"t","from":"owner/req-1","history":[{"at":"2026-01-01T00:00:00Z","kind":"note","text":"h"}]}"#;
        let t = now().unix_timestamp();
        let mut records = Vec::new();
        for n in 0..80 {
            records.extend(answers(&source, n, t - (20 + n as i64 * 4) * DAY, card));
        }
        for n in 0..MAX_CARDS + 70 {
            let text = format!(r#"{{"title":"news {n}"}}"#);
            write(
                source.join(format!("news-{n}.json")),
                &text,
                t - n as i64 * 3600,
            );
        }
        let everything = || {
            let mut ids: Vec<String> = list(&feeds, now())
                .into_iter()
                .map(|card| card.id)
                .collect();
            assert_eq!(ids.len(), MAX_CARDS);
            let (mut before, mut last, mut pages) = (None, i64::MAX, 0);
            loop {
                let (cards, next) = older(&feeds, before.as_ref(), now()).unwrap();
                assert!(cards.len() == OLDER_PAGE || next.is_none());
                for card in &cards {
                    assert!(
                        card.id.starts_with("news") || !card.history.is_empty(),
                        "{}",
                        card.id
                    );
                    assert!(!card.id.starts_with("b/") || card.receipt.is_some());
                }
                ids.extend(cards.into_iter().map(|card| card.id));
                pages += 1;
                let Some(next) = next else { break };
                assert!(next.0 <= last);
                last = next.0;
                before = Some(next);
            }
            assert_eq!(pages, 5, "230 cards");
            ids.sort();
            ids
        };
        let before = everything();
        assert_eq!(before.len(), MAX_CARDS + 70 + 160);
        let text = |record: &str, suffix: &str, dir: PathBuf| {
            std::fs::read(dir.join(format!("{record}{suffix}")))
        };
        let old = text(&records[158], ".reply.json", source.join(STATE_DIR)).unwrap();

        // A tick that died between the two places: nothing twice, and the next one goes on.
        let at = t - (20 + 79 * 4) * DAY;
        let folder = root_of(&source, at);
        std::fs::create_dir_all(folder.join(STATE_DIR)).unwrap();
        let half = format!("{}.json", records[158]);
        std::fs::hard_link(
            source.join(STATE_DIR).join(&half),
            folder.join(STATE_DIR).join(&half),
        )
        .unwrap();
        assert_eq!(everything(), before);

        tick_all(&feeds);
        assert_eq!(everything(), before);
        assert_eq!(
            text(&records[158], ".reply.json", folder.join(STATE_DIR)).unwrap(),
            old
        );
        assert!(text(&records[159], ".receipt", receipts::store(&folder)).is_ok());
        // Only those younger than 29 days stay where every reading opens them.
        let left = |dir: PathBuf| names(&dir).iter().filter(|name| name.contains('@')).count();
        assert_eq!(left(source.join(STATE_DIR)), 3 * 2);
        assert_eq!(left(receipts::store(&source)), 3 * 2);
        tick_all(&feeds);
        assert_eq!(everything(), before);

        // What belongs to a card put away is still known to.
        assert!(holds(&source, "a").unwrap() && holds(&source, "b").unwrap());
        assert!(!holds(&source, "other").unwrap());
        assert_eq!(taken(&source), ["req-1"]);
        let (_, known) = gather(&feeds, now(), 0, |_| ());
        assert!(known.has("req-1"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn images_are_put_away_first_and_no_record_goes_over_another() {
        let root = std::env::temp_dir().join(crate::persist::gram::new_id());
        let (feeds, source) = (root.join("feeds"), root.join("feeds").join("fleet"));
        let kept = root.join("owner");
        let at = now().unix_timestamp() - 40 * DAY;
        let state = source.join(STATE_DIR);
        let answer = format!("{at}-{:016x}", 7);
        let record = format!("{answer}@ask-1");
        let reply = serde_json::json!({"answer": answer, "text": "yes", "at": stamp(at), "images": [{"sha256": "x"}]});
        write(state.join(format!("{record}.json")), r#"{"title":"t"}"#, at);
        write(
            state.join(format!("{record}.reply.json")),
            &reply.to_string(),
            at,
        );
        write(
            state.join(IMAGES_DIR).join("ask-1").join("question"),
            "q",
            at,
        );
        write(kept.join(&answer).join("image"), "o", at);
        let of = serde_json::json!({"kind": "answer", "source": "fleet", "id": "ask-1"});
        write(kept.join(&answer).join(".of.json"), &of.to_string(), at);

        // Not before the owner's images are safe.
        tick(&source, now());
        assert!(state.join(format!("{record}.json")).is_file());
        keep_owners_images(&kept, &feeds, now());

        // Nor over a record that is there and says something else.
        let folder = root_of(&source, at).join(STATE_DIR);
        write(folder.join(format!("{record}.json")), "{", at);
        tick(&source, now());
        assert!(state.join(format!("{record}.json")).is_file());
        assert!(state.join(format!("{record}.reply.json")).is_file());
        std::fs::remove_file(folder.join(format!("{record}.json"))).unwrap();

        // And one cut short after its reply left goes on.
        std::fs::rename(
            state.join(format!("{record}.reply.json")),
            folder.join(format!("{record}.reply.json")),
        )
        .unwrap();
        tick(&source, now());
        assert!(!state.join(format!("{record}.json")).exists());
        assert!(folder.join(format!("{record}.json")).is_file());

        // Whatever tidies the live folders now, both are still there.
        std::fs::remove_dir_all(state.join(IMAGES_DIR)).unwrap();
        std::fs::remove_dir_all(&kept).unwrap();
        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
        assert_eq!(read(images(&source).join("ask-1").join("question")), "q");
        assert_eq!(
            read(owners_images(&source).join(&answer).join("image")),
            "o"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// What the owner fears most: the clean-up that removes the pictures of records that are gone
    /// runs for real, as an older herdr's does too, and the card still shows both its pictures.
    #[test]
    fn the_real_clean_up_leaves_the_pictures_of_a_card_put_away() {
        use crate::api::feed::images::{chunk, hex, prune};
        use sha2::{Digest as _, Sha256};
        let root = std::env::temp_dir().join(crate::persist::gram::new_id());
        let (feeds, source) = (root.join("feeds"), root.join("feeds").join("fleet"));
        let (kept, uploads) = (root.join("owner"), root.join("uploads"));
        let at = now().unix_timestamp() - 40 * DAY;
        let state = source.join(STATE_DIR);
        let picture = |path: &Path, what: &str| {
            let bytes = [b"\x89PNG\r\n\x1a\n", what.as_bytes()].concat();
            let sha256 = hex(&Sha256::digest(&bytes));
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join(&sha256), &bytes).unwrap();
            sha256
        };
        let mut cards = Vec::new();
        for (n, managed) in [(1, false), (2, true)] {
            let (id, answer) = (format!("ask-{n}"), format!("{at}-{n:016x}"));
            let asked = picture(&state.join(IMAGES_DIR).join(&id), &format!("asked {n}"));
            let sent = picture(&kept.join(&answer), &format!("sent {n}"));
            let of = serde_json::json!({"kind": "answer", "source": "fleet", "id": id});
            std::fs::write(kept.join(&answer).join(owner_images::NOTE), of.to_string()).unwrap();
            let card = serde_json::json!({"title": "t", "receipt_generation": id,
                "images": [{"sha256": asked, "name": "a.png"}]})
            .to_string();
            let reply = serde_json::json!({"answer": answer, "text": "yes", "at": stamp(at),
                "images": [{"sha256": sent}]})
            .to_string();
            if managed {
                let modified =
                    std::time::SystemTime::from(OffsetDateTime::from_unix_timestamp(at).unwrap());
                let saved = serde_json::json!({"v": 1, "source": "fleet", "id": id, "generation": id,
                    "answer": answer, "sequence": 1, "wake": false, "card": card, "reply": reply,
                    "modified": modified});
                let done = serde_json::json!({"status": "done", "text": "did it", "by": "x", "at": stamp(at)});
                let store = receipts::store(&source);
                write(
                    store.join(format!("{answer}@{id}.json")),
                    &saved.to_string(),
                    at,
                );
                write(
                    store.join(format!("{answer}@{id}.receipt")),
                    &done.to_string(),
                    at,
                );
            } else {
                write(state.join(format!("{answer}@{id}.json")), &card, at);
                write(
                    state.join(format!("{answer}@{id}{REPLY_SUFFIX}")),
                    &reply,
                    at,
                );
            }
            cards.push((id, answer, asked, sent));
        }
        let clean_up = || {
            let records = owner_images::Records {
                feeds: &feeds,
                messages: &root.join("messages"),
                requests: &root.join("requests"),
            };
            owner_images::tick(&uploads, &kept, &records, now());
            prune(
                &feeds,
                std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
            );
        };
        clean_up();
        assert_eq!(names(&kept).len(), 2, "not while the records are there");

        keep_owners_images(&kept, &feeds, now());
        tick_all(&feeds);
        clean_up();
        assert_eq!(names(&kept), [""; 0], "the clean-up removes the live ones");
        assert_eq!(names(&receipts::store(&source)), [""; 0]);
        assert!(names(&state.join(IMAGES_DIR)).is_empty());

        let (page, _) = older(&feeds, None, now()).unwrap();
        for (id, answer, asked, sent) in cards {
            let listed = page.iter().find(|card| card.id == format!("{id}/{answer}"));
            let listed = listed.unwrap_or_else(|| panic!("{id} is not listed"));
            assert_eq!(listed.images.len(), 1, "{id}");
            assert_eq!(listed.images[0].sha256, asked);
            let (_, _, bytes) = chunk(&feeds, "fleet", &id, &asked, 0).unwrap();
            assert_eq!(hex(&Sha256::digest(&bytes)), asked);
            let (_, _, bytes) =
                owner_images::chunk(&owners_images(&source), &answer, "fleet", &id, &sent, 0)
                    .unwrap();
            assert_eq!(hex(&Sha256::digest(&bytes)), sent);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn root_of(source: &Path, at: i64) -> PathBuf {
        root(source).join(month(at).unwrap())
    }
}
