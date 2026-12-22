use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use time::OffsetDateTime;

use super::*;

/// A whole 2x2 PNG.
const PNG: &[u8] = b"\x89PNG\x0d\x0a\x1a\x0a\x00\x00\x00\x0dIHDR\x00\x00\x00\x02\x00\x00\x00\x02\x08\x02\x00\x00\x00\xfd\xd4\x9as\x00\x00\x00\x11IDATx\xdac\xf8\xcf\xc0\x00D\x0c`\xf2?\x00\x1b\xf2\x03\xfd\x8e\x08\xd4\xaf\x00\x00\x00\x00IEND\xaeB`\x82";

/// herdr's upload store and image store, in a temp folder removed when dropped.
struct Stores {
    root: PathBuf,
    uploads: PathBuf,
    kept: PathBuf,
}

impl Stores {
    fn new() -> Self {
        let root = std::env::temp_dir().join(crate::persist::gram::new_id());
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();
        Self {
            uploads: state.join("feed-uploads"),
            kept: state.join("feed-owner-images"),
            root,
        }
    }

    /// Stages `bytes` as upload `id`, in two chunks when it has more than one byte.
    fn stage(&self, id: &str, bytes: &[u8]) {
        let half = bytes.len() / 2;
        append(&self.uploads, id, 0, &bytes[..half.max(1).min(bytes.len())]).unwrap();
        if half > 0 {
            append(&self.uploads, id, half as u64, &bytes[half..]).unwrap();
        }
    }

    fn claim(&self, of: &Of, uploads: &[FeedImageUpload]) -> Result<Option<Claimed>, ErrorBody> {
        claim(&self.uploads, &self.kept, of, Some(uploads))
    }

    /// The folders of the image store, by name.
    fn kept_folders(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.kept)
            .map(|items| {
                items
                    .filter_map(|item| item.ok()?.file_name().into_string().ok())
                    .filter(|name| name != LOCK)
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
}

impl Drop for Stores {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn upload(id: &str, name: &str) -> FeedImageUpload {
    FeedImageUpload {
        upload_id: id.into(),
        name: name.into(),
    }
}

fn answer_of(source: &str, id: &str) -> Of {
    Of {
        kind: "answer".into(),
        source: source.into(),
        id: id.into(),
    }
}

fn token() -> String {
    super::super::answer_id(OffsetDateTime::now_utc())
}

fn sha(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// Sets `path`'s modified time `ago` in the past: a file's anywhere, a folder's on unix.
fn age(path: &Path, ago: Duration) {
    let at = SystemTime::now() - ago;
    let opened = if path.is_dir() {
        std::fs::File::open(path)
    } else {
        std::fs::OpenOptions::new().write(true).open(path)
    };
    if let Err(err) = opened.and_then(|file| file.set_modified(at)) {
        panic!("{}: {err}", path.display());
    }
}

#[test]
fn an_upload_is_staged_in_chunks_and_a_chunk_resent_is_taken_once() {
    let stores = Stores::new();
    assert_eq!(append(&stores.uploads, "u1", 0, b"abc").unwrap(), 3);
    assert_eq!(append(&stores.uploads, "u1", 3, b"def").unwrap(), 6);
    // An acknowledgement lost: the same chunk again is taken once.
    assert_eq!(append(&stores.uploads, "u1", 3, b"def").unwrap(), 6);
    assert_eq!(append(&stores.uploads, "u1", 0, b"abc").unwrap(), 6);
    assert_eq!(std::fs::read(stores.uploads.join("u1")).unwrap(), b"abcdef");
    // A chunk dropped or out of order is refused, and nothing is written.
    for offset in [2, 7, 9] {
        assert_eq!(
            append(&stores.uploads, "u1", offset, b"xyz")
                .unwrap_err()
                .code,
            "invalid_params"
        );
    }
    assert_eq!(std::fs::read(stores.uploads.join("u1")).unwrap(), b"abcdef");
    // From offset 0 with other bytes, it starts again, a new file.
    assert_eq!(append(&stores.uploads, "u1", 0, b"xy").unwrap(), 2);
    assert_eq!(std::fs::read(stores.uploads.join("u1")).unwrap(), b"xy");
}

#[test]
fn what_an_upload_must_be() {
    let stores = Stores::new();
    let too_long = "a".repeat(129);
    for id in ["", ".hidden", "a/b", "a b", "..", too_long.as_str()] {
        assert_eq!(
            append(&stores.uploads, id, 0, b"x").unwrap_err().code,
            "invalid_params",
            "{id:?}"
        );
        assert_eq!(
            discard(&stores.uploads, id).unwrap_err().code,
            "invalid_params"
        );
    }
    assert!(append(&stores.uploads, &"a".repeat(128), 0, b"x").is_ok());
    let chunk = vec![0u8; CHUNK_MAX_BYTES + 1];
    assert_eq!(
        append(&stores.uploads, "big", 0, &chunk).unwrap_err().code,
        "invalid_params"
    );
    // An image is at most 5 MiB, however it is chunked.
    let chunk = vec![0u8; CHUNK_MAX_BYTES];
    let mut offset = 0;
    while offset + CHUNK_MAX_BYTES as u64 <= MAX_IMAGE_BYTES {
        offset = append(&stores.uploads, "big", offset, &chunk).unwrap();
    }
    assert_eq!(offset, MAX_IMAGE_BYTES);
    assert_eq!(
        append(&stores.uploads, "big", offset, b"x")
            .unwrap_err()
            .code,
        "invalid_params"
    );
}

#[test]
fn every_upload_counts_toward_what_may_be_staged() {
    let stores = Stores::new();
    std::fs::create_dir_all(&stores.uploads).unwrap();
    // Uploads that fill the store (sparse, so the test writes little).
    for n in 0..12 {
        let file = std::fs::File::create(stores.uploads.join(format!("full{n}"))).unwrap();
        file.set_len(MAX_IMAGE_BYTES).unwrap();
    }
    const { assert!(12 * MAX_IMAGE_BYTES + 1024 <= STAGED_MAX_BYTES) };
    assert!(append(&stores.uploads, "one", 0, &[0u8; 1024]).is_ok());
    let file = std::fs::File::create(stores.uploads.join("over")).unwrap();
    file.set_len(STAGED_MAX_BYTES - 12 * MAX_IMAGE_BYTES - 1024)
        .unwrap();
    // Full: nothing more grows, a new upload or an old one.
    assert_eq!(
        append(&stores.uploads, "two", 0, b"x").unwrap_err().code,
        "feed_write_failed"
    );
    assert_eq!(
        append(&stores.uploads, "one", 1024, b"x").unwrap_err().code,
        "feed_write_failed"
    );
    // Starting one again counts only what it will be.
    assert!(append(&stores.uploads, "one", 0, &[0u8; 1024]).is_ok());
    // A discarded upload makes room.
    assert!(discard(&stores.uploads, "full0").unwrap());
    assert!(append(&stores.uploads, "two", 0, b"x").is_ok());
}

#[test]
fn an_upload_is_discarded_once() {
    let stores = Stores::new();
    // No store, no upload; and none is made.
    assert!(!discard(&stores.uploads, "u1").unwrap());
    assert!(!stores.uploads.exists());
    stores.stage("u1", PNG);
    assert!(discard(&stores.uploads, "u1").unwrap());
    assert!(!stores.uploads.join("u1").exists());
    assert!(!discard(&stores.uploads, "u1").unwrap());
}

#[test]
fn an_action_takes_the_bytes_it_checked_and_leaves_the_uploads_staged() {
    let stores = Stores::new();
    let jpeg = crate::gram_thumbnail::tests::jpeg_of(8, 8);
    stores.stage("u1", PNG);
    stores.stage("u2", &jpeg);
    stores.stage("u3", PNG);
    let of = answer_of("fleet", "q");
    // No images, nothing taken and no store made.
    assert!(claim(&stores.uploads, &stores.kept, &of, None)
        .unwrap()
        .is_none());
    assert!(stores.claim(&of, &[]).unwrap().is_none());
    assert!(!stores.kept.exists());
    let claimed = stores
        .claim(
            &of,
            &[
                upload("u1", "/home/me/shot\u{7}.png"),
                upload("u2", "C:\\photos\\cat.jpg"),
                // The same image again is listed once.
                upload("u3", "again.png"),
            ],
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        claimed.images,
        [
            FeedCardImage {
                sha256: sha(PNG),
                mime: "image/png".into(),
                size: PNG.len() as u64,
                name: "shot.png".into(),
            },
            FeedCardImage {
                sha256: sha(&jpeg),
                mime: "image/jpeg".into(),
                size: jpeg.len() as u64,
                name: "cat.jpg".into(),
            },
        ]
    );
    // Copied into a pending folder of the image store, with what they are for.
    let [pending] = stores.kept_folders().try_into().unwrap();
    assert!(pending.starts_with(PENDING_PREFIX));
    let pending = stores.kept.join(pending);
    assert_eq!(std::fs::read(pending.join(sha(PNG))).unwrap(), PNG);
    assert_eq!(std::fs::read(pending.join(sha(&jpeg))).unwrap(), jpeg);
    assert_eq!(note(&pending), Some(of));
    // The uploads stay, to be sent again if the action is refused.
    for id in ["u1", "u2", "u3"] {
        assert!(stores.uploads.join(id).is_file());
    }
    claimed.discard();
    assert_eq!(stores.kept_folders(), Vec::<String>::new());
}

#[test]
fn an_action_whose_upload_is_refused_takes_nothing() {
    let stores = Stores::new();
    stores.stage("u1", PNG);
    stores.stage("cut", &PNG[..PNG.len() - 4]);
    stores.stage("text", b"not an image");
    let of = answer_of("fleet", "q");
    let refused = |uploads: &[FeedImageUpload]| stores.claim(&of, uploads).unwrap_err();
    // No store of uploads at all.
    let other = Stores::new();
    assert_eq!(
        other.claim(&of, &[upload("u1", "a.png")]).unwrap_err().code,
        "invalid_params"
    );
    for uploads in [
        vec![upload("u1", "a.png"), upload("missing", "b.png")],
        vec![upload("u1", "a.png"), upload("cut", "b.png")],
        vec![upload("text", "b.png")],
        vec![upload(".lock", "b.png")],
        vec![upload("../u1", "b.png")],
        vec![upload("u1", "a.png"); MAX_IMAGES + 1],
    ] {
        assert_eq!(refused(&uploads).code, "invalid_params", "{uploads:?}");
        assert_eq!(stores.kept_folders(), Vec::<String>::new(), "{uploads:?}");
    }
    assert!(refused(&[upload("u1", "a.png"), upload("cut", "b.png")])
        .message
        .contains("b.png is not a whole PNG or JPEG"));
    // An upload over 5 MiB, however it got there.
    let file = std::fs::File::create(stores.uploads.join("huge")).unwrap();
    file.set_len(MAX_IMAGE_BYTES + 1).unwrap();
    assert_eq!(refused(&[upload("huge", "h.png")]).code, "invalid_params");
    assert!(stores.uploads.join("u1").is_file());
}

#[cfg(unix)]
#[test]
fn an_upload_that_is_no_file_of_the_owners_is_never_taken() {
    let stores = Stores::new();
    stores.stage("u1", PNG);
    let elsewhere = stores.root.join("elsewhere.png");
    std::fs::write(&elsewhere, PNG).unwrap();
    std::os::unix::fs::symlink(&elsewhere, stores.uploads.join("link")).unwrap();
    std::fs::create_dir(stores.uploads.join("folder")).unwrap();
    for id in ["link", "folder"] {
        assert_eq!(
            stores
                .claim(&answer_of("fleet", "q"), &[upload(id, "a.png")])
                .unwrap_err()
                .code,
            "invalid_params"
        );
    }
    assert_eq!(stores.kept_folders(), Vec::<String>::new());
    // Nor is a link appended through, or discarded as an upload.
    assert!(append(&stores.uploads, "link", PNG.len() as u64, b"x").is_err());
    assert_eq!(std::fs::read(&elsewhere).unwrap(), PNG);
    assert!(discard(&stores.uploads, "link").is_err());
    assert!(elsewhere.is_file());
}

#[test]
fn kept_images_are_served_for_their_card_only_while_they_are_what_was_kept() {
    let stores = Stores::new();
    stores.stage("u1", PNG);
    let claimed = stores
        .claim(&answer_of("fleet", "q"), &[upload("u1", "a.png")])
        .unwrap()
        .unwrap();
    let token = token();
    claimed.attach(&token).unwrap();
    assert_eq!(stores.kept_folders(), std::slice::from_ref(&token));
    assert_eq!(
        claimed.path(&token, &sha(PNG)),
        stores.kept.join(&token).join(sha(PNG))
    );
    let served = |token: &str, source: &str, id: &str, sha256: &str, offset: u64| {
        chunk(&stores.kept, token, source, id, sha256, offset)
    };
    let (mime, size, bytes) = served(&token, "fleet", "q", &sha(PNG), 0).unwrap();
    assert_eq!(
        (mime, size, bytes.as_slice()),
        ("image/png", PNG.len() as u64, PNG)
    );
    // An answer's images, by the id `feed.list` lists the answer with too.
    assert!(served(&token, "fleet", &format!("q/{token}"), &sha(PNG), 0).is_ok());
    let (_, _, rest) = served(&token, "fleet", "q", &sha(PNG), 10).unwrap();
    assert_eq!(rest, &PNG[10..]);
    assert_eq!(
        served(&token, "fleet", "q", &sha(PNG), PNG.len() as u64 + 1)
            .unwrap_err()
            .code,
        "invalid_params"
    );
    // Never for another card or source, or an image it doesn't have.
    for (source, id, sha256) in [
        ("sre", "q", sha(PNG)),
        ("fleet", "other", sha(PNG)),
        ("fleet", "q", sha(b"other")),
    ] {
        assert_eq!(
            served(&token, source, id, &sha256, 0).unwrap_err().code,
            "not_found"
        );
    }
    for (token, sha256) in [
        ("../x", sha(PNG)),
        // A plain name that is no token, though a folder may have it.
        ("other", sha(PNG)),
        (".pending-1", sha(PNG)),
        (token.as_str(), "ABC".to_owned()),
    ] {
        assert_eq!(
            served(token, "fleet", "q", &sha256, 0).unwrap_err().code,
            "invalid_params"
        );
    }
    // A pending folder is never served, whatever its note says.
    stores.stage("u2", PNG);
    let pending = stores
        .claim(&answer_of("fleet", "q"), &[upload("u2", "a.png")])
        .unwrap()
        .unwrap();
    let name = pending
        .dir
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        served(&name, "fleet", "q", &sha(PNG), 0).unwrap_err().code,
        "invalid_params"
    );
    pending.discard();
    // An image changed since it was kept is no longer served, another whole image too.
    std::fs::write(
        stores.kept.join(&token).join(sha(PNG)),
        crate::gram_thumbnail::tests::jpeg_of(8, 8),
    )
    .unwrap();
    assert_eq!(
        served(&token, "fleet", "q", &sha(PNG), 0).unwrap_err().code,
        "not_found"
    );
    // Nor is one whose note is gone.
    claimed.detach(&token);
    assert_eq!(stores.kept_folders(), Vec::<String>::new());
    assert_eq!(
        served(&token, "fleet", "q", &sha(PNG), 0).unwrap_err().code,
        "not_found"
    );
}

#[test]
fn a_messages_images_are_served_for_its_card_by_the_cards_own_id() {
    let stores = Stores::new();
    stores.stage("u1", PNG);
    let of = Of {
        kind: "message".into(),
        source: "fleet".into(),
        id: "q".into(),
    };
    let claimed = stores
        .claim(&of, &[upload("u1", "a.png")])
        .unwrap()
        .unwrap();
    let token = token();
    claimed.attach(&token).unwrap();
    assert!(chunk(&stores.kept, &token, "fleet", "q", &sha(PNG), 0).is_ok());
    // Only an answer is listed as `<id>/<token>`.
    assert_eq!(
        chunk(
            &stores.kept,
            &token,
            "fleet",
            &format!("q/{token}"),
            &sha(PNG),
            0
        )
        .unwrap_err()
        .code,
        "not_found"
    );
}

#[test]
fn a_requests_images_are_served_for_the_request_itself() {
    let stores = Stores::new();
    stores.stage("u1", PNG);
    let of = Of {
        kind: "request".into(),
        source: "fleet".into(),
        id: String::new(),
    };
    let claimed = stores
        .claim(&of, &[upload("u1", "a.png")])
        .unwrap()
        .unwrap();
    let token = token();
    claimed.attach(&token).unwrap();
    assert!(chunk(&stores.kept, &token, "fleet", &token, &sha(PNG), 0).is_ok());
    let listed = format!("q/{token}");
    for (source, id) in [
        ("fleet", ""),
        ("fleet", "q"),
        ("fleet", listed.as_str()),
        ("sre", token.as_str()),
    ] {
        assert_eq!(
            chunk(&stores.kept, &token, source, id, &sha(PNG), 0)
                .unwrap_err()
                .code,
            "not_found"
        );
    }
}

#[test]
fn an_action_done_removes_only_the_uploads_still_as_it_took_them() {
    let stores = Stores::new();
    stores.stage("u1", PNG);
    stores.stage("u2", PNG);
    stores.stage("other", PNG);
    let claimed = stores
        .claim(
            &answer_of("fleet", "q"),
            &[upload("u1", "a.png"), upload("u2", "b.png")],
        )
        .unwrap()
        .unwrap();
    // The client started `u2` again meanwhile: that one is its own now.
    std::thread::sleep(Duration::from_millis(25));
    append(&stores.uploads, "u2", 0, b"new").unwrap();
    claimed.consume(&stores.uploads);
    assert!(!stores.uploads.join("u1").exists());
    assert_eq!(std::fs::read(stores.uploads.join("u2")).unwrap(), b"new");
    assert!(stores.uploads.join("other").is_file());
}

#[test]
fn the_tick_keeps_a_tokens_images_while_a_record_names_them() {
    let stores = Stores::new();
    let feeds = stores.root.join("feeds");
    let messages = stores.root.join("state").join("feed-messages");
    let requests = stores.root.join("state").join("feed-requests");
    let records = Records {
        feeds: &feeds,
        messages: &messages,
        requests: &requests,
    };
    let now = OffsetDateTime::now_utc();
    // No stores: none made.
    tick(&stores.uploads, &stores.kept, &records, now);
    assert!(!stores.uploads.exists() && !stores.kept.exists());
    // Uploads and pending folders left go.
    stores.stage("old", PNG);
    stores.stage("new", PNG);
    age(
        &stores.uploads.join("old"),
        STAGED_KEEP + Duration::from_secs(60),
    );
    let left = stores
        .claim(&answer_of("kg", "q"), &[upload("new", "a.png")])
        .unwrap()
        .unwrap();
    let fresh = stores
        .claim(&answer_of("kg", "q"), &[upload("new", "a.png")])
        .unwrap()
        .unwrap();
    #[cfg(unix)]
    age(&left.dir, STAGED_KEEP + Duration::from_secs(60));
    // Tokens' images, each kept as what `of` says.
    let minted = |ago: i64, n: u64| format!("{}-{n:016x}", now.unix_timestamp() - ago);
    let keep = |of: Of, token: &str| {
        stores.stage("t", PNG);
        stores
            .claim(&of, &[upload("t", "a.png")])
            .unwrap()
            .unwrap()
            .attach(token)
            .unwrap();
    };
    let message_of = Of {
        kind: "message".into(),
        source: "kg".into(),
        id: "q".into(),
    };
    let request_of = Of {
        kind: "request".into(),
        source: "kg".into(),
        id: String::new(),
    };
    let past = ATTACH_GRACE.as_secs() as i64 + 60;
    let kg = feeds.join("kg");
    let receipts = super::super::receipts::store(&kg);
    std::fs::create_dir_all(receipts.join(super::super::receipts::CARDS)).unwrap();
    std::fs::create_dir_all(messages.join(super::super::messages::key("kg"))).unwrap();
    std::fs::create_dir_all(&requests).unwrap();
    let write = |path: PathBuf, text: &str| std::fs::write(path, text).unwrap();
    // An answer named by its receipt record, its wake's copy of the card, herdr's kept copy
    // of the card, or the reply file that is its.
    let receipted = minted(past, 1);
    keep(answer_of("kg", "q"), &receipted);
    write(receipts.join(format!("{receipted}@q.json")), "{}");
    let waking = minted(past, 2);
    keep(answer_of("kg", "q"), &waking);
    write(
        receipts
            .join(super::super::receipts::CARDS)
            .join(format!("{waking}@q")),
        "{}",
    );
    let copied = minted(past, 3);
    keep(answer_of("kg", "q"), &copied);
    write(
        kg.join(super::super::STATE_DIR)
            .join(format!("{copied}@q.json")),
        "{}",
    );
    let replied = minted(past, 4);
    keep(answer_of("kg", "r"), &replied);
    write(
        kg.join("r.reply.json"),
        &serde_json::json!({ "answer": replied }).to_string(),
    );
    // However old: an answer still waiting for its receipt is kept until it is done.
    let waiting = minted(super::super::messages::KEEP_SECS + 60, 5);
    keep(answer_of("kg", "q"), &waiting);
    write(receipts.join(format!("{waiting}@q.json")), "{}");
    // A message or a request named by its record.
    let said = minted(past, 6);
    keep(message_of.clone(), &said);
    write(
        messages
            .join(super::super::messages::key("kg"))
            .join(format!("{said}@card.json")),
        "{}",
    );
    let asked = minted(past, 7);
    keep(request_of.clone(), &asked);
    write(requests.join(format!("{asked}.json")), "{}");
    // Not yet named, but just kept: its record is being written.
    let recent = minted(60, 8);
    keep(answer_of("kg", "q"), &recent);
    // Named by nothing: an answer whose reply file is another's, one whose records are gone,
    // a message or request past its store's limits.
    let superseded = minted(past, 9);
    keep(answer_of("kg", "s"), &superseded);
    write(
        kg.join("s.reply.json"),
        &serde_json::json!({ "answer": minted(past, 99) }).to_string(),
    );
    keep(answer_of("kg", "q"), &minted(past, 10));
    keep(message_of, &minted(past, 11));
    keep(request_of, &minted(past, 12));
    // Not herdr's: a file, and a folder that is no token.
    std::fs::write(stores.kept.join("note.txt"), b"").unwrap();
    std::fs::create_dir(stores.kept.join("other")).unwrap();

    tick(&stores.uploads, &stores.kept, &records, now);
    assert!(!stores.uploads.join("old").exists());
    assert!(stores.uploads.join("new").is_file());
    assert!(fresh.dir.exists());
    let pending = |claimed: &Claimed| {
        claimed
            .dir
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    };
    let mut expected = vec![
        receipted,
        waking,
        copied,
        replied,
        waiting,
        said,
        asked,
        recent,
        "note.txt".to_owned(),
        "other".to_owned(),
        pending(&fresh),
    ];
    if cfg!(unix) {
        assert!(!left.dir.exists());
    } else {
        expected.push(pending(&left));
    }
    expected.sort();
    assert_eq!(stores.kept_folders(), expected);
}

/// The folders of herdr's image store that are tokens': what was kept.
fn tokens(kept: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(kept)
        .map(|items| {
            items
                .filter_map(|item| item.ok()?.file_name().into_string().ok())
                .filter(|name| !name.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn the_owners_images_go_with_what_they_were_sent_with() {
    use crate::api::schema::{
        FeedActParams, FeedActShownParams, FeedCreateParams, FeedDiscussParams, FeedImageParams,
        FeedUploadChunkParams, FeedUploadDiscardParams,
    };
    use crate::api::EventHub;
    use base64::Engine as _;

    let _guard = crate::config::test_config_env_lock().lock().unwrap();
    let root = std::env::temp_dir().join(crate::persist::gram::new_id());
    let previous = ["XDG_CONFIG_HOME", "XDG_STATE_HOME"].map(std::env::var_os);
    std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
    std::env::set_var("XDG_STATE_HOME", root.join("state"));
    let feed = super::super::feeds_dir();
    let (uploads, kept) = (
        super::super::uploads_dir(),
        super::super::owner_images_dir(),
    );
    let kg = feed.join("kg");
    std::fs::create_dir_all(&kg).unwrap();
    std::fs::write(kg.join(".receipt-mode"), b"").unwrap();
    let card =
        r#"{"title":"Ship?","receipt_generation":"g1","actions":[{"id":"yes","label":"Yes"}]}"#;
    std::fs::write(kg.join("q.json"), card).unwrap();
    let plain = feed.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::write(
        plain.join("a.json"),
        r#"{"title":"Add?","actions":[{"id":"add","label":"Add"}]}"#,
    )
    .unwrap();
    let hub = EventHub::default();
    let result = |response: String| -> serde_json::Value {
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert!(response.get("result").is_some(), "{response}");
        response["result"].clone()
    };
    let refused = |response: String| -> String {
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        response["error"]["code"].as_str().unwrap().to_owned()
    };
    let stage = |id: &str| {
        let staged = result(super::super::upload_chunk_response(
            "1".into(),
            &FeedUploadChunkParams {
                upload_id: id.into(),
                offset: 0,
                data_base64: base64::engine::general_purpose::STANDARD.encode(PNG),
            },
        ));
        assert_eq!(staged["size"], PNG.len());
    };
    let images = |id: &str| Some(vec![upload(id, "shot.png")]);
    let served = |source: &str, id: &str, token: &str| {
        let image = result(super::super::image_response(
            "2".into(),
            &FeedImageParams {
                source: source.into(),
                id: id.into(),
                sha256: sha(PNG),
                offset: 0,
                token: Some(token.into()),
            },
        ));
        base64::engine::general_purpose::STANDARD
            .decode(image["data_base64"].as_str().unwrap())
            .unwrap()
    };
    assert_eq!(
        refused(super::super::upload_chunk_response(
            "1".into(),
            &FeedUploadChunkParams {
                upload_id: "u1".into(),
                offset: 0,
                data_base64: "not base64!".into(),
            },
        )),
        "invalid_params"
    );
    stage("u1");

    // An answer refused takes nothing, and leaves the upload to be sent again.
    let shown = FeedActShownParams {
        source: "kg".into(),
        id: "q".into(),
        revision: "0".repeat(64),
        generation: "g1".into(),
        action: Some("yes".into()),
        text: None,
        images: images("u1"),
    };
    assert_eq!(
        refused(super::super::act_shown_response("3".into(), &shown, &hub)),
        "feed_card_changed"
    );
    assert_eq!(tokens(&kept), Vec::<String>::new());
    assert!(uploads.join("u1").is_file());

    // Kept with the answer, which says where; and the server says it kept them.
    let answered = result(super::super::act_shown_response(
        "4".into(),
        &FeedActShownParams {
            revision: super::super::revision(card),
            ..shown
        },
        &hub,
    ));
    assert_eq!(answered["images"][0]["sha256"], sha(PNG));
    let reply = super::super::receipts::lookup(&feed, "kg", "q", None).unwrap();
    let answer = reply["answer"].as_str().unwrap().to_owned();
    assert_eq!(reply["images"][0]["sha256"], sha(PNG));
    assert_eq!(reply["images"][0]["name"], "shot.png");
    let path = PathBuf::from(reply["images"][0]["path"].as_str().unwrap());
    assert_eq!(path, kept.join(&answer).join(sha(PNG)));
    assert_eq!(std::fs::read(&path).unwrap(), PNG);
    assert_eq!(served("kg", "q", &answer), PNG);
    // The upload taken is gone.
    assert!(!uploads.join("u1").exists());

    // With a message.
    stage("u2");
    let message = result(super::super::discuss_response(
        "5".into(),
        &FeedDiscussParams {
            source: "kg".into(),
            id: "q".into(),
            text: "See this".into(),
            generation: None,
            images: images("u2"),
        },
        &hub,
    ));
    let token = message["message"]["message"].as_str().unwrap().to_owned();
    assert_eq!(message["message"]["images"][0]["sha256"], sha(PNG));
    assert_eq!(served("kg", "q", &token), PNG);
    let listed = result(super::super::messages_response(
        "6".into(),
        &crate::api::schema::FeedMessagesParams {
            source: "kg".into(),
            id: "q".into(),
        },
    ));
    assert_eq!(listed["messages"][0]["images"][0]["sha256"], sha(PNG));

    // With a request, served for the request itself.
    stage("u3");
    let request = result(super::super::create_response(
        "7".into(),
        &FeedCreateParams {
            source: "kg".into(),
            title: "Look at this".into(),
            body: String::new(),
            images: images("u3"),
        },
        &hub,
    ));
    let token = request["request"]["request"].as_str().unwrap().to_owned();
    assert_eq!(request["request"]["images"][0]["sha256"], sha(PNG));
    assert_eq!(served("kg", &token, &token), PNG);

    // With an answer by reply file, the old way; a second answer, refused, keeps nothing.
    stage("u4");
    let act = FeedActParams {
        source: "plain".into(),
        id: "a".into(),
        generation: None,
        action: Some("add".into()),
        text: None,
        images: images("u4"),
    };
    result(super::super::act_response("8".into(), &act, &hub));
    let reply: serde_json::Value =
        serde_json::from_slice(&std::fs::read(plain.join("a.reply.json")).unwrap()).unwrap();
    let path = PathBuf::from(reply["images"][0]["path"].as_str().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), PNG);
    let before = tokens(&kept);
    assert_eq!(before.len(), 4);
    stage("u5");
    refused(super::super::act_response(
        "9".into(),
        &FeedActParams {
            images: images("u5"),
            ..act
        },
        &hub,
    ));
    assert_eq!(tokens(&kept), before);
    assert!(uploads.join("u5").is_file());

    // A card that asks nothing takes no images: nothing is kept, and the upload stays.
    std::fs::write(plain.join("info.json"), r#"{"title":"News"}"#).unwrap();
    let images_alone = |source: &str, id: &str, generation: Option<&str>, upload: &str| {
        super::super::act_response(
            "9a".into(),
            &FeedActParams {
                source: source.into(),
                id: id.into(),
                generation: generation.map(str::to_owned),
                action: None,
                text: None,
                images: images(upload),
            },
            &hub,
        )
    };
    assert_eq!(
        refused(images_alone("plain", "info", None, "u5")),
        "invalid_params"
    );
    assert!(!plain.join("info.reply.json").exists());
    assert_eq!(tokens(&kept), before);
    assert!(uploads.join("u5").is_file());

    // A card with one choice and no `input` takes images alone, in receipt mode too.
    std::fs::write(
        kg.join("ack.json"),
        r#"{"title":"Done","receipt_generation":"g2","actions":[{"id":"ack","label":"OK"}]}"#,
    )
    .unwrap();
    stage("u6");
    result(images_alone("kg", "ack", Some("g2"), "u6"));
    assert_eq!(tokens(&kept).len(), 5);
    assert!(!uploads.join("u6").exists());

    // So does one whose answer a script takes: the script gets them, and the owner's words.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let scripted = feed.join("scripted");
        std::fs::create_dir_all(&scripted).unwrap();
        let handler = scripted.join("on-reply");
        std::fs::write(&handler, "#!/bin/sh\ncat > \"$1.got\"\n").unwrap();
        std::fs::set_permissions(&handler, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (id, action, text) in [
            ("alone", None, None),
            ("words", None, Some("like this")),
            ("both", Some("ack"), Some("noted")),
        ] {
            let card = scripted.join(format!("{id}.json"));
            std::fs::write(
                &card,
                r#"{"title":"Done","actions":[{"id":"ack","label":"OK"}]}"#,
            )
            .unwrap();
            stage(id);
            result(super::super::act_response(
                "9b".into(),
                &FeedActParams {
                    source: "scripted".into(),
                    id: id.into(),
                    generation: None,
                    action: action.map(str::to_owned),
                    text: text.map(str::to_owned),
                    images: images(id),
                },
                &hub,
            ));
            let got: serde_json::Value = serde_json::from_slice(
                &std::fs::read(scripted.join(format!("{id}.json.got"))).unwrap(),
            )
            .unwrap();
            assert_eq!(got["action"].as_str(), action, "{id}");
            assert_eq!(got["text"].as_str(), text, "{id}");
            assert_eq!(got["images"][0]["sha256"], sha(PNG), "{id}");
        }
    }
    let before = tokens(&kept);

    // An upload discarded is not there to send.
    let discarded = result(super::super::upload_discard_response(
        "10".into(),
        &FeedUploadDiscardParams {
            upload_id: "u5".into(),
        },
    ));
    assert_eq!(discarded["discarded"], true);
    assert_eq!(
        refused(super::super::discuss_response(
            "11".into(),
            &FeedDiscussParams {
                source: "kg".into(),
                id: "q".into(),
                text: "again".into(),
                generation: None,
                images: images("u5"),
            },
            &hub,
        )),
        "invalid_params"
    );
    assert_eq!(tokens(&kept), before);

    for (name, value) in ["XDG_CONFIG_HOME", "XDG_STATE_HOME"].iter().zip(previous) {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}
