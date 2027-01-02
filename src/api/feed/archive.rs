//! Answered cards put away: after [`super::ANSWERED_KEEP`] what herdr keeps of an answer moves
//! to `<source>/.herdr/archive/<month>/`, where nothing but `feed.older` opens it, so a reading
//! of the Feed costs the same however many years are kept. Nothing put away is ever deleted.
//!
//! A month's folder (UTC, of the answer) is laid out as a source's own, so what reads a source
//! reads it too: `.herdr/<answer>@<id>.json` + `.reply.json`, and `.herdr/receipts/`. The
//! images of its questions are beside the months, in `images/<id>/`, and those the owner sent in
//! herdr's own state ([`Owners`]). What tidies the live folders, an older herdr's too, knows
//! nothing of either and removes what no live record names, so [`put_away`] is the one place
//! that takes a record out, and only once every file it needs is there and compared.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use time::OffsetDateTime;

use super::{
    answer_time, images, messages, names, owner_images, private_dir, read_capped, receipts,
    requests, with_lock, write_private, ANSWERED_KEEP, REPLY_SUFFIX, STATE_DIR,
};

const DIR: &str = "archive";
/// Beside the months: the owner's requests the cards put away were published for, one a line,
/// so none of them is taken for one no card has taken on.
const TAKEN: &str = "taken";
/// How long a request is remembered there: longer than one is kept (90 days).
const TAKEN_KEEP_SECS: i64 = 120 * 24 * 60 * 60;

/// Where the images the owner sent with answers are, a folder an answer: as they are kept, and
/// put away.
pub(crate) struct Owners<'a> {
    pub(crate) kept: &'a Path,
    pub(crate) away: &'a Path,
}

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
            months.push((name, entry.path()));
        }
    }
    months.sort_unstable_by(|a, b| b.cmp(a));
    Ok(months)
}

/// The folders of a month that hold records.
pub(super) fn records(month: &Path) -> [PathBuf; 2] {
    [month.join(STATE_DIR), receipts::store(month)]
}

/// Where a source's questions' images are put away, a folder a question.
pub(super) fn images_dir(source_dir: &Path) -> PathBuf {
    root(source_dir).join(images::IMAGES_DIR)
}

/// The month an answer given at `at` is put away under.
pub(super) fn month(at: i64) -> Option<String> {
    let at = OffsetDateTime::from_unix_timestamp(at).ok()?;
    Some(format!("{:04}-{:02}", at.year(), u8::from(at.month())))
}

/// The requests the cards put away were published for.
pub(super) fn taken(source_dir: &Path) -> std::io::Result<Vec<String>> {
    match std::fs::read_to_string(root(source_dir).join(TAKEN)) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(Vec::new())
        }
        Err(err) => Err(err),
    }
}

fn note_taken(source_dir: &Path, card: &str, now: OffsetDateTime) -> std::io::Result<()> {
    let recent = |token: &String| {
        messages::minted(token).is_some_and(|at| at > now.unix_timestamp() - TAKEN_KEEP_SECS)
    };
    let Some(token) = requests::taken_by(card).filter(recent) else {
        return Ok(());
    };
    let path = root(source_dir).join(TAKEN);
    with_lock(&path.with_file_name(".taken.lock"), || {
        let mut all = taken(source_dir)?;
        if all.contains(&token) {
            return Ok(());
        }
        all.retain(recent);
        all.push(token);
        write_private(&path, (all.join("\n") + "\n").as_bytes())
    })
}

/// Whether a regular file is at `path`, no link.
fn is_file(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(std::io::Error::new(ErrorKind::InvalidData, "not a file")),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Gives the file `from` a second name `to`. One there already counts only when it holds the
/// same, and one gone from `from` only when it is there: a tick that died, or another server,
/// moved it. In neither place it may still be with a server that keeps its state elsewhere.
fn second(from: &Path, to: &Path) -> std::io::Result<()> {
    if !is_file(from)? {
        return match is_file(to)? {
            true => Ok(()),
            false => Err(std::io::Error::new(
                ErrorKind::NotFound,
                format!("{} is missing", from.display()),
            )),
        };
    }
    if !is_file(to)? {
        // Another volume, or no links there.
        return std::fs::hard_link(from, to)
            .or_else(|_| std::fs::read(from).and_then(|bytes| write_private(to, &bytes)));
    }
    if std::fs::read(from)? != std::fs::read(to)? {
        return Err(std::io::Error::new(
            ErrorKind::AlreadyExists,
            format!("{} holds something else", to.display()),
        ));
    }
    Ok(())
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

/// Moves a record from the source's `.herdr`, or `inside` it. Every file it needs, its images
/// too, is given its place in the archive and compared there, each time, before the first file
/// leaves the old one: whatever a tick that died, another server or a restore left there, an
/// answer is never half in the archive, and the next tick goes on from any point.
pub(super) fn put_away(
    source_dir: &Path,
    owners: &Owners,
    inside: Option<&str>,
    record: &Record,
    now: OffsetDateTime,
) -> std::io::Result<()> {
    let month = answer_time(record.answer)
        .and_then(month)
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidData, "no time in its name"))?;
    let mut from = source_dir.join(STATE_DIR);
    let mut to = root(source_dir);
    private_dir(&to)?;
    note_taken(source_dir, record.card, now)?;

    let asked = from.join(images::IMAGES_DIR).join(record.id);
    match std::fs::read_dir(&asked) {
        Ok(files) => {
            let away = images_dir(source_dir);
            private_dir(&away)?;
            private_dir(&away.join(record.id))?;
            for file in files {
                let name = file?.file_name();
                second(&asked.join(&name), &away.join(record.id).join(&name))?;
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    // A reply, or an image in it, that can't be read might name one that would be lost.
    let reply: serde_json::Value = serde_json::from_str(record.reply)?;
    let sent = reply["images"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|image| {
            image["sha256"]
                .as_str()
                .filter(|name| images::is_sha256(name))
                .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidData, "an image has no name"))
        })
        .collect::<std::io::Result<Vec<&str>>>()?;
    if !sent.is_empty() {
        let (kept, away) = (
            owners.kept.join(record.answer),
            owners.away.join(record.answer),
        );
        private_dir(owners.away)?;
        private_dir(&away)?;
        for name in sent.into_iter().chain([owner_images::NOTE]) {
            second(&kept.join(name), &away.join(name))?;
        }
    }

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
    Ok(())
}

/// Puts away the old-style answers of a source that are older than [`ANSWERED_KEEP`].
pub(super) fn tick(source_dir: &Path, owners: &Owners, now: OffsetDateTime) {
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
        let reply = std::fs::read_to_string(state.join(&name)).or_else(|_| {
            let month = answer_time(answer).and_then(month).unwrap_or_default();
            std::fs::read_to_string(root(source_dir).join(month).join(STATE_DIR).join(&name))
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
        if let Err(err) = put_away(source_dir, owners, None, &record, now) {
            tracing::warn!(error = %err, "feed: couldn't put an old answer away");
        }
    }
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

    fn owners(feeds: &Path) -> Owners<'static> {
        // As `receipts::tick` has them in tests.
        let kept = Box::leak(feeds.join(".owner").into_boxed_path());
        let away = Box::leak(feeds.join(".owner-away").into_boxed_path());
        Owners { kept, away }
    }

    fn tick_all(feeds: &Path) {
        receipts::tick(feeds, now());
        tick(&feeds.join("fleet"), &owners(feeds), now());
    }

    #[test]
    fn old_answers_are_put_away_whole_and_every_card_is_on_exactly_one_page() {
        let root = std::env::temp_dir().join(crate::persist::gram::new_id());
        let (feeds, source) = (root.join("feeds"), root.join("feeds").join("fleet"));
        let card = r#"{"title":"t","from":"owner/1799999999-00000000000000aa","history":[{"at":"2026-01-01T00:00:00Z","kind":"note","text":"h"}]}"#;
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
        for (id, known) in [("a", true), ("b", true), ("other", false)] {
            assert_eq!(
                messages::card_known(&feeds, "fleet", id).unwrap(),
                known,
                "{id}"
            );
        }
        assert_eq!(taken(&source).unwrap(), ["1799999999-00000000000000aa"]);
        let (_, known) = gather(&feeds, now(), 0, |_| ());
        assert!(known.has("1799999999-00000000000000aa"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_record_moves_only_when_all_of_it_is_there_and_equal() {
        let root = std::env::temp_dir().join(crate::persist::gram::new_id());
        let (feeds, source) = (root.join("feeds"), root.join("feeds").join("fleet"));
        let (kept, away) = (root.join("kept"), root.join("away"));
        let owners = Owners {
            kept: &kept,
            away: &away,
        };
        let at = now().unix_timestamp() - 40 * DAY;
        let (state, folder) = (source.join(STATE_DIR), root_of(&source, at).join(STATE_DIR));
        let answer = format!("{at}-{:016x}", 7);
        let (card, reply) = (
            format!("{answer}@ask-1.json"),
            format!("{answer}@ask-1{REPLY_SUFFIX}"),
        );
        let sent = "a".repeat(64);
        let text = serde_json::json!({"answer": answer, "text": "yes", "at": stamp(at), "images": [{"sha256": sent}]});
        write(state.join(&card), r#"{"title":"t"}"#, at);
        write(state.join(&reply), &text.to_string(), at);
        write(state.join("images").join("ask-1").join("q"), "asked", at);
        write(kept.join(&answer).join(&sent), "sent", at);
        write(kept.join(&answer).join(owner_images::NOTE), "{}", at);

        // Whatever a restore cut short left in the archive, next to a note that says all is well:
        // nothing leaves the live folders.
        write(away.join(&answer).join(owner_images::NOTE), "{}", at);
        for broken in [
            away.join(&answer).join(&sent),
            images_dir(&source).join("ask-1").join("q"),
            folder.join(&card),
            folder.join(&reply),
        ] {
            // A new file: written over, a linked one would change the live one too.
            let _ = std::fs::remove_file(&broken);
            write(broken.clone(), "half", at);
            tick(&source, &owners, now());
            for file in [&card, &reply] {
                assert!(state.join(file).is_file(), "{broken:?}");
            }
            std::fs::remove_file(&broken).unwrap();
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(root.join("elsewhere"), &broken).unwrap();
                tick(&source, &owners, now());
                assert!(state.join(&card).is_file(), "a link at {broken:?}");
                std::fs::remove_file(&broken).unwrap();
            }
        }

        // Nor with an image in neither place, or a reply that can't be read.
        let image = kept.join(&answer).join(&sent);
        let _ = std::fs::remove_file(away.join(&answer).join(&sent));
        std::fs::rename(&image, root.join("elsewhere")).unwrap();
        tick(&source, &owners, now());
        assert!(state.join(&card).is_file(), "an image is missing");
        std::fs::rename(root.join("elsewhere"), &image).unwrap();
        write(state.join(&reply), "{\"answer\":", at);
        tick(&source, &owners, now());
        assert!(state.join(&card).is_file(), "a reply cut short");
        for left in [folder.join(&reply), state.join(&reply)] {
            let _ = std::fs::remove_file(left);
        }
        write(state.join(&reply), &text.to_string(), at);

        // One cut short after its reply left goes on, and a missing image is put there.
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::rename(state.join(&reply), folder.join(&reply)).unwrap();
        tick(&source, &owners, now());
        assert!(!state.join(&card).exists());
        assert!(folder.join(&card).is_file());
        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
        assert_eq!(read(away.join(&answer).join(&sent)), "sent");
        assert_eq!(read(images_dir(&source).join("ask-1").join("q")), "asked");
        assert!(feeds.is_dir());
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
        let (kept, uploads) = (owners(&feeds).kept, root.join("uploads"));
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
            let asked = picture(&state.join("images").join(&id), &format!("asked {n}"));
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
            owner_images::tick(&uploads, kept, &records, now());
            prune(
                &feeds,
                std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
            );
        };
        clean_up();
        assert_eq!(names(kept).len(), 2, "not while the records are there");

        tick_all(&feeds);
        clean_up();
        assert_eq!(names(kept), [""; 0], "the clean-up removes the live ones");
        assert_eq!(names(&receipts::store(&source)), [""; 0]);
        assert!(names(&state.join("images")).is_empty());

        let (page, _) = older(&feeds, None, now()).unwrap();
        for (id, answer, asked, sent) in cards {
            let listed = page.iter().find(|card| card.id == format!("{id}/{answer}"));
            let listed = listed.unwrap_or_else(|| panic!("{id} is not listed"));
            assert_eq!(listed.images.len(), 1, "{id}");
            assert_eq!(listed.images[0].sha256, asked);
            let (_, _, bytes) = chunk(&feeds, "fleet", &id, &asked, 0).unwrap();
            assert_eq!(hex(&Sha256::digest(&bytes)), asked);
            let (_, _, bytes) =
                owner_images::chunk(owners(&feeds).away, &answer, "fleet", &id, &sent, 0).unwrap();
            assert_eq!(hex(&Sha256::digest(&bytes)), sent);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn root_of(source: &Path, at: i64) -> PathBuf {
        root(source).join(month(at).unwrap())
    }
}
