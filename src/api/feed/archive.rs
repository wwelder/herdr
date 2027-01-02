//! Answered cards put away: after [`super::ANSWERED_KEEP`] what herdr keeps of an answer moves
//! to `<source>/.herdr/archive/<month>/`, where nothing but `feed.older` opens it, so a reading
//! of the Feed costs the same however many years are kept. Nothing put away is ever deleted.
//!
//! A month's folder (UTC, of the answer) is laid out as a source's own, so what reads a source
//! reads it too: `.herdr/<answer>@<id>.json` + `.reply.json`, and `.herdr/receipts/`.

use std::path::{Path, PathBuf};

use time::OffsetDateTime;

use super::{
    answer_time, names, private_dir, read_capped, receipts, requests, ANSWERED_KEEP, REPLY_SUFFIX,
    STATE_DIR,
};

const DIR: &str = "archive";
/// Beside the months: the owner's requests the cards put away were published for, one a line,
/// so none of them is taken for one no card has taken on.
const TAKEN: &str = "taken";

fn root(source_dir: &Path) -> PathBuf {
    source_dir.join(STATE_DIR).join(DIR)
}

/// The months put away of a source, newest first, each with its folder.
pub(super) fn months(source_dir: &Path) -> Vec<(String, PathBuf)> {
    let root = root(source_dir);
    let mut months: Vec<String> = names(&root)
        .into_iter()
        .filter(|name| name.len() == 7 && name.as_bytes()[4] == b'-')
        .collect();
    months.sort_unstable_by(|a, b| b.cmp(a));
    months
        .into_iter()
        .map(|month| {
            let dir = root.join(&month);
            (month, dir)
        })
        .collect()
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

/// Moves the record `files` of one answer, given at `at`, from `from` (the source's `.herdr`, or
/// `inside` it). All are in both places before the first leaves the old one, so an answer is
/// never half there, whenever herdr dies; the next tick goes on from any point.
pub(super) fn put_away(
    source_dir: &Path,
    inside: Option<&str>,
    at: i64,
    card: &str,
    files: &[String],
) -> std::io::Result<()> {
    let Some(month) = month(at) else {
        return Ok(());
    };
    note_taken(source_dir, card)?;
    let mut from = source_dir.join(STATE_DIR);
    let mut to = root(source_dir);
    private_dir(&to)?;
    for part in [month.as_str(), STATE_DIR].into_iter().chain(inside) {
        to.push(part);
        private_dir(&to)?;
    }
    from.extend(inside);
    for file in files {
        match std::fs::hard_link(from.join(file), to.join(file)) {
            Ok(()) => {}
            // Put there by a tick that died, or by another server; or gone with that one.
            Err(_) if to.join(file).exists() => {}
            Err(err) => return Err(err),
        }
    }
    for file in files {
        match std::fs::remove_file(from.join(file)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    Ok(())
}

/// Puts away the old-style answers of a source that are older than [`ANSWERED_KEEP`].
pub(super) fn tick(source_dir: &Path, now: OffsetDateTime) {
    let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
    let state = source_dir.join(STATE_DIR);
    for file in names(&state) {
        let Some(name) = file
            .strip_suffix(".json")
            .filter(|_| !file.ends_with(REPLY_SUFFIX))
        else {
            continue;
        };
        let Some(at) = name
            .split_once('@')
            .and_then(|(answer, _)| answer_time(answer))
            .filter(|at| *at <= oldest)
        else {
            continue;
        };
        let reply = format!("{name}{REPLY_SUFFIX}");
        // An answer that never stood has no reply: it stays where it is not listed.
        let Ok(card) = read_capped(&state.join(&file)) else {
            continue;
        };
        if !state.join(&reply).exists() {
            continue;
        }
        if let Err(err) = put_away(source_dir, None, at, &card, &[file.clone(), reply]) {
            tracing::warn!(error = %err, "feed: couldn't put an old answer away");
            return;
        }
    }
}

/// Whether a record put away of `source_dir` has a name `matches` takes; true when that can't be
/// told, so nothing that belongs to one is removed on a doubt.
pub(super) fn any(source_dir: &Path, matches: &dyn Fn(&str) -> bool) -> bool {
    months(source_dir).iter().any(|(_, month)| {
        [month.join(STATE_DIR), receipts::store(month)]
            .iter()
            .any(|dir| match std::fs::read_dir(dir) {
                Ok(entries) => entries.into_iter().any(|entry| {
                    entry.map_or(true, |entry| matches(&entry.file_name().to_string_lossy()))
                }),
                Err(err) => err.kind() != std::io::ErrorKind::NotFound,
            })
    })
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
                let (cards, next) = older(&feeds, before.as_ref(), now());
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
        assert!(any(&source, &|name| name == half));
        assert!(!any(&source, &|name| name == "other"));
        assert_eq!(taken(&source), ["req-1"]);
        let (_, known) = gather(&feeds, now(), 0, |_| ());
        assert!(known.has("req-1"));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn root_of(source: &Path, at: i64) -> PathBuf {
        root(source).join(month(at).unwrap())
    }
}
