use std::fs::File;
use std::path::PathBuf;

use time::OffsetDateTime;

use super::*;
use crate::api::feed::messages::{KEEP_SECS, LOCK};

/// The Feed's folder with source `fleet`, and herdr's request store, in a temp folder removed
/// when dropped.
struct Feed {
    root: PathBuf,
    feeds: PathBuf,
    store: PathBuf,
}

impl Feed {
    fn new() -> Self {
        let root = std::env::temp_dir().join(crate::persist::gram::new_id());
        let feeds = root.join("feeds");
        std::fs::create_dir_all(feeds.join("fleet")).unwrap();
        let store = root.join("state").join("feed-requests");
        Self { root, feeds, store }
    }

    fn open(&self, title: &str, at: OffsetDateTime) -> FeedRequest {
        create(
            &self.feeds,
            &self.store,
            &params("fleet", title, ""),
            None,
            at,
        )
        .unwrap()
    }

    fn refused(&self, params: &FeedCreateParams) -> ErrorBody {
        create(&self.feeds, &self.store, params, None, now()).unwrap_err()
    }

    fn listing(&self, at: OffsetDateTime) -> (Option<Vec<FeedRequest>>, Option<String>) {
        listed(&self.store, at, Instant::now() + LOCK_WAIT)
    }

    fn all(&self, at: OffsetDateTime) -> Result<Vec<FeedRequest>, ErrorBody> {
        all(&self.store, at)
    }

    fn kept(&self, name: &str) -> PathBuf {
        self.store.join(name)
    }

    /// The names in the store, sorted, its lock left out.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.store)
            .unwrap()
            .map(|item| item.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != LOCK)
            .collect();
        names.sort();
        names
    }

    /// A record of request `token` as herdr writes it, with `change` made to it.
    fn forged(&self, token: &str, change: &dyn Fn(&mut serde_json::Value)) {
        let mut record = serde_json::json!({
            "v": VERSION,
            "request": token,
            "source": "fleet",
            "title": "forged",
            "body": "",
            "at": "2027-01-15T08:00:00Z",
            "sent": 1_800_000_000_000_000_000_i64,
        });
        change(&mut record);
        std::fs::create_dir_all(&self.store).unwrap();
        std::fs::write(self.kept(LOCK), b"").unwrap();
        std::fs::write(self.kept(&record_name(token)), record.to_string()).unwrap();
    }

    /// Holds the store's lock alone, as a writer does, while it lives.
    fn hold(&self) -> File {
        let lock = File::open(self.kept(LOCK)).unwrap();
        lock.lock().unwrap();
        lock
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
}

fn later(seconds: i64) -> OffsetDateTime {
    now() + time::Duration::seconds(seconds)
}

fn params(source: &str, title: &str, body: &str) -> FeedCreateParams {
    FeedCreateParams {
        source: source.to_owned(),
        title: title.to_owned(),
        body: body.to_owned(),
        images: None,
    }
}

fn titles(requests: &[FeedRequest]) -> Vec<&str> {
    requests
        .iter()
        .map(|request| request.title.as_str())
        .collect()
}

/// Every path under `folder`, sorted.
fn tree(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for item in std::fs::read_dir(folder).unwrap() {
        let path = item.unwrap().path();
        if path.is_dir() {
            found.extend(tree(&path));
        }
        found.push(path);
    }
    found.sort();
    found
}

#[test]
fn a_request_is_kept_once_in_herdrs_own_folder_never_a_sources() {
    let feed = Feed::new();
    std::fs::write(feed.feeds.join("fleet").join("q.json"), "{}").unwrap();
    let feeds = tree(&feed.feeds);
    let request = create(
        &feed.feeds,
        &feed.store,
        &params("fleet", "Look at the queue", "It is slow."),
        None,
        now(),
    )
    .unwrap();
    assert!(is_token(&request.request));
    assert_eq!(request.source, "fleet");
    assert_eq!(request.title, "Look at the queue");
    assert_eq!(request.body, "It is slow.");
    assert_eq!(request.at, "2027-01-15T08:00:00Z");
    // Nothing in the Feed's folder changed: the request is herdr's alone.
    assert_eq!(tree(&feed.feeds), feeds);
    assert_eq!(feed.names(), [record_name(&request.request)]);
    assert_eq!(feed.listing(now()), (Some(vec![request.clone()]), None));
    assert_eq!(feed.all(now()).unwrap(), std::slice::from_ref(&request));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&feed.store), 0o700);
        assert_eq!(mode(&feed.kept(&record_name(&request.request))), 0o600);
        assert_eq!(mode(&feed.kept(LOCK)), 0o600);
    }
    // No store yet is no requests, and reading makes none.
    let empty = Feed::new();
    assert_eq!(empty.listing(now()), (Some(Vec::new()), None));
    assert_eq!(empty.all(now()).unwrap(), Vec::<FeedRequest>::new());
    tick(&empty.store, now());
    assert!(!empty.store.exists());
}

#[test]
fn what_a_request_must_be() {
    let feed = Feed::new();
    std::fs::write(feed.feeds.join("notes"), "").unwrap();
    for (source, title, body, code) in [
        ("", "t", "", "invalid_params"),
        (".herdr", "t", "", "invalid_params"),
        ("a/b", "t", "", "invalid_params"),
        ("fleet", "", "", "invalid_params"),
        ("fleet", " \n\t", "body", "invalid_params"),
        (
            "fleet",
            &"t".repeat(TITLE_MAX_CHARS + 1),
            "",
            "invalid_params",
        ),
        (
            "fleet",
            "t",
            &"b".repeat(BODY_MAX_CHARS + 1),
            "invalid_params",
        ),
        ("sre", "t", "", "feed_source_not_found"),
        // A file of the Feed's folder is no source.
        ("notes", "t", "", "feed_source_not_found"),
    ] {
        assert_eq!(
            feed.refused(&params(source, title, body)).code,
            code,
            "{source:?} {title:?}"
        );
    }
    assert!(!feed.store.exists());
    let longest = create(
        &feed.feeds,
        &feed.store,
        &params(
            "fleet",
            &"é".repeat(TITLE_MAX_CHARS),
            &"é".repeat(BODY_MAX_CHARS),
        ),
        None,
        now(),
    )
    .unwrap();
    assert_eq!(feed.all(now()).unwrap(), [longest]);
}

#[test]
fn requests_are_served_newest_first_and_the_listing_carries_the_newest() {
    let feed = Feed::new();
    for n in 0..LIST_MAX + 5 {
        feed.open(
            &format!("r{n}"),
            now() + time::Duration::milliseconds(n as i64),
        );
    }
    let all = feed.all(later(1)).unwrap();
    assert_eq!(all.len(), LIST_MAX + 5);
    assert_eq!(all[0].title, format!("r{}", LIST_MAX + 4));
    assert_eq!(all[LIST_MAX + 4].title, "r0");
    let (listed, error) = feed.listing(later(1));
    assert_eq!(error, None);
    assert_eq!(listed.unwrap(), all[..LIST_MAX]);
}

#[test]
fn the_newest_kept_within_90_days_are_the_requests() {
    let feed = Feed::new();
    let first = feed.open("first", now());
    for n in 1..MAX_KEPT {
        feed.open(&format!("r{n}"), later(n as i64));
    }
    assert_eq!(feed.all(later(MAX_KEPT as i64)).unwrap().len(), MAX_KEPT);
    // The next one takes the oldest's place, once it is written.
    feed.open("newest", later(MAX_KEPT as i64));
    let all = feed.all(later(MAX_KEPT as i64)).unwrap();
    assert_eq!(all.len(), MAX_KEPT);
    assert_eq!(all[0].title, "newest");
    assert!(!all.contains(&first));
    assert!(!feed.kept(&record_name(&first.request)).exists());
    // One sent with the clock behind all of them is refused, not kept and then removed.
    assert_eq!(
        create(
            &feed.feeds,
            &feed.store,
            &params("fleet", "late", ""),
            None,
            now()
        )
        .unwrap_err()
        .code,
        "feed_write_failed"
    );
    assert_eq!(feed.names().len(), MAX_KEPT);
    // 90 days after it was sent a request is no longer served, and the tick removes it.
    let past = later(KEEP_SECS + 1);
    assert_eq!(feed.all(past).unwrap().len(), MAX_KEPT - 1);
    tick(&feed.store, past);
    assert_eq!(feed.names().len(), MAX_KEPT - 1);
    tick(&feed.store, later(KEEP_SECS + MAX_KEPT as i64 + 1));
    assert_eq!(feed.names(), Vec::<String>::new());
}

#[test]
fn the_tick_removes_what_a_write_cut_short_left_and_past_the_newest() {
    let feed = Feed::new();
    let request = feed.open("kept", now());
    let temp = format!(".{}.{}.tmp", record_name(&request.request), 4242);
    std::fs::write(feed.kept(&temp), b"{").unwrap();
    // Neither a record nor anything herdr writes: left alone.
    std::fs::write(feed.kept("notes.txt"), b"").unwrap();
    tick(&feed.store, now());
    assert_eq!(
        feed.names(),
        [record_name(&request.request), "notes.txt".to_owned()]
    );
    // More than are kept (written past `feed.create`, by a restore say): the tick keeps the
    // newest.
    for n in 0..MAX_KEPT {
        let token = format!("{}-{:016x}", 1_800_000_001 + n, n);
        feed.forged(&token, &|record| {
            record["sent"] = serde_json::json!(1_800_000_001_000_000_000_i64 + n as i64);
        });
    }
    tick(&feed.store, later(MAX_KEPT as i64 + 1));
    assert!(!feed.kept(&record_name(&request.request)).exists());
    assert_eq!(
        feed.all(later(MAX_KEPT as i64 + 1)).unwrap().len(),
        MAX_KEPT
    );
}

#[test]
fn only_a_record_herdr_wrote_under_its_name_is_a_request() {
    let feed = Feed::new();
    let token = |n: u64| format!("1800000000-{n:016x}");
    feed.forged(&token(1), &|_| {});
    feed.forged(&token(2), &|record| record["v"] = serde_json::json!(2));
    feed.forged(&token(3), &|record| {
        record["request"] = serde_json::json!(token(30))
    });
    feed.forged(&token(4), &|record| {
        record["source"] = serde_json::json!(".x")
    });
    feed.forged(&token(5), &|record| record["title"] = serde_json::json!(""));
    feed.forged(&token(6), &|record| {
        record["body"] = serde_json::json!("b".repeat(BODY_MAX_CHARS + 1))
    });
    std::fs::write(
        feed.kept(&record_name(&token(7))),
        "x".repeat(RECORD_MAX_BYTES as usize + 1),
    )
    .unwrap();
    std::fs::write(feed.kept("1800000000-x.json"), b"{}").unwrap();
    std::fs::create_dir(feed.kept(&record_name(&token(8)))).unwrap();
    // Images not as herdr lists them: too many, a bad name, a type it never takes, too large,
    // one twice.
    let image = |sha256: &str, mime: &str, size: u64| serde_json::json!({"sha256": sha256, "mime": mime, "size": size, "name": "x.png"});
    let a = "a".repeat(64);
    let bad = [
        (0..5)
            .map(|n| image(&n.to_string().repeat(64), "image/png", 10))
            .collect::<Vec<_>>(),
        vec![image("ABC", "image/png", 10)],
        vec![image(&a, "image/gif", 10)],
        vec![image(&a, "image/png", 5 * 1024 * 1024 + 1)],
        vec![image(&a, "image/png", 10), image(&a, "image/jpeg", 10)],
    ];
    for (n, images) in bad.into_iter().enumerate() {
        feed.forged(&token(9 + n as u64), &|record| {
            record["images"] = serde_json::Value::Array(images.clone())
        });
    }
    let all = feed.all(now()).unwrap();
    assert_eq!(titles(&all), ["forged"]);
    assert_eq!(all[0].request, token(1));
    #[cfg(unix)]
    {
        // A link is not followed, even to a record herdr wrote.
        let outside = feed.root.join("outside.json");
        std::fs::copy(feed.kept(&record_name(&token(1))), &outside).unwrap();
        std::fs::remove_file(feed.kept(&record_name(&token(1)))).unwrap();
        std::os::unix::fs::symlink(&outside, feed.kept(&record_name(&token(1)))).unwrap();
        assert_eq!(feed.all(now()).unwrap(), Vec::<FeedRequest>::new());
    }
}

#[cfg(unix)]
#[test]
fn a_store_that_is_no_folder_of_the_owners_is_never_followed() {
    let feed = Feed::new();
    let elsewhere = feed.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::create_dir_all(feed.store.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &feed.store).unwrap();
    let (listed, error) = feed.listing(now());
    assert_eq!(listed, Some(Vec::new()));
    assert!(error.is_some());
    assert_eq!(feed.all(now()).unwrap_err().code, "feed_read_failed");
    assert_eq!(
        feed.refused(&params("fleet", "t", "")).code,
        "feed_write_failed"
    );
    tick(&feed.store, now());
    assert_eq!(tree(&elsewhere), Vec::<PathBuf>::new());
    // A file where the store goes is no store either.
    std::fs::remove_file(&feed.store).unwrap();
    std::fs::write(&feed.store, b"").unwrap();
    assert_eq!(
        feed.refused(&params("fleet", "t", "")).code,
        "feed_write_failed"
    );
    assert_eq!(feed.all(now()).unwrap_err().code, "feed_read_failed");
}

#[cfg(unix)]
#[test]
fn a_lock_restored_read_only_still_lets_requests_be_read() {
    use std::os::unix::fs::PermissionsExt as _;
    let feed = Feed::new();
    feed.open("kept", now());
    std::fs::set_permissions(feed.kept(LOCK), std::fs::Permissions::from_mode(0o400)).unwrap();
    assert_eq!(titles(&feed.all(now()).unwrap()), ["kept"]);
    assert_eq!(feed.listing(now()).1, None);
}

#[test]
fn a_request_waits_only_so_long_for_the_store_another_holds() {
    let feed = Feed::new();
    feed.open("kept", now());
    let held = feed.hold();
    let started = Instant::now();
    let (listed, error) = feed.listing(now());
    assert_eq!(listed, Some(Vec::new()));
    assert!(error.is_some_and(|error| error.contains("busy")));
    assert_eq!(
        feed.refused(&params("fleet", "t", "")).code,
        "feed_write_failed"
    );
    assert!(started.elapsed() >= LOCK_WAIT * 2);
    // The tick does not wait: it tidies at its next turn.
    let ticked = Instant::now();
    tick(&feed.store, now());
    assert!(ticked.elapsed() < LOCK_WAIT);
    drop(held);
    assert_eq!(titles(&feed.all(now()).unwrap()), ["kept"]);
}
