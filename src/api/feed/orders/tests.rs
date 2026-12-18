use std::fs::File;
use std::path::PathBuf;

use time::OffsetDateTime;

use super::*;
use crate::api::feed::messages::LOCK;

/// The Feed's folder with sources `fleet` and `sre`, and herdr's order store, in a temp folder
/// removed when dropped.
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
        std::fs::create_dir_all(feeds.join("sre")).unwrap();
        let store = root.join("state").join("feed-orders");
        Self { root, feeds, store }
    }

    fn set(&self, params: &FeedOrderParams, at: OffsetDateTime) -> (FeedOrder, bool) {
        set(&self.feeds, &self.store, params, at).unwrap()
    }

    fn refused(&self, params: &FeedOrderParams) -> ErrorBody {
        set(&self.feeds, &self.store, params, now()).unwrap_err()
    }

    fn listing(&self) -> (Option<Vec<FeedOrder>>, Option<String>) {
        listed(&self.store, Instant::now() + LOCK_WAIT)
    }

    fn kept(&self, source: &str) -> PathBuf {
        self.store.join(record_name(&key(source)))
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

    /// A record of `fleet`'s order as herdr writes it, with `change` made to it.
    fn forged(&self, change: &dyn Fn(&mut serde_json::Value)) {
        let mut record = serde_json::json!({
            "v": VERSION,
            "source": "fleet",
            "order": ["a", "b"],
            "order_at": stamp(now()),
            "set": now().unix_timestamp(),
        });
        change(&mut record);
        std::fs::create_dir_all(&self.store).unwrap();
        std::fs::write(self.store.join(LOCK), b"").unwrap();
        std::fs::write(self.kept("fleet"), record.to_string()).unwrap();
    }

    /// Holds the store's lock alone, as a writer does, while it lives.
    fn hold(&self) -> File {
        let lock = File::open(self.store.join(LOCK)).unwrap();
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

fn params(source: &str, order: &[&str], base: Option<&str>) -> FeedOrderParams {
    FeedOrderParams {
        source: source.to_owned(),
        order: order.iter().map(|id| (*id).to_owned()).collect(),
        base_order_at: base.map(str::to_owned),
        shown_none: false,
    }
}

fn first(source: &str, order: &[&str]) -> FeedOrderParams {
    FeedOrderParams {
        shown_none: true,
        ..params(source, order, None)
    }
}

fn order(source: &str, ids: &[&str], at: OffsetDateTime) -> FeedOrder {
    FeedOrder {
        source: source.to_owned(),
        order: ids.iter().map(|id| (*id).to_owned()).collect(),
        order_at: stamp(at),
    }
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
fn an_order_is_kept_in_herdrs_own_folder_never_a_sources() {
    let feed = Feed::new();
    std::fs::write(feed.feeds.join("fleet").join("a.json"), "{}").unwrap();
    let feeds = tree(&feed.feeds);
    let (kept, changed) = feed.set(&params("fleet", &["b", "a", "gone"], None), now());
    assert!(changed);
    assert_eq!(kept, order("fleet", &["b", "a", "gone"], now()));
    assert_eq!(tree(&feed.feeds), feeds);
    assert_eq!(feed.names(), [record_name(&key("fleet"))]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&feed.store), 0o700);
        assert_eq!(mode(&feed.kept("fleet")), 0o600);
    }
    assert_eq!(all(&feed.store).unwrap(), std::slice::from_ref(&kept));
    assert_eq!(feed.listing(), (Some(vec![kept]), None));
    // An empty order is an order too: none of the cards first.
    let (kept, _) = feed.set(&params("fleet", &[], None), later(1));
    assert_eq!(kept, order("fleet", &[], later(1)));
}

#[test]
fn what_an_order_must_be() {
    let feed = Feed::new();
    let code = |params: &FeedOrderParams| feed.refused(params).code;
    assert_eq!(code(&params(".x", &["a"], None)), "invalid_params");
    assert_eq!(code(&params("a/b", &["a"], None)), "invalid_params");
    assert_eq!(code(&params("fleet", &["a/b"], None)), "invalid_params");
    assert_eq!(code(&params("fleet", &[".a"], None)), "invalid_params");
    assert_eq!(code(&params("fleet", &["a.reply"], None)), "invalid_params");
    assert_eq!(code(&params("fleet", &[""], None)), "invalid_params");
    assert_eq!(
        code(&params("fleet", &["a", "b", "a"], None)),
        "invalid_params"
    );
    let many: Vec<String> = (0..=ORDER_MAX).map(|n| format!("c{n}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    assert_eq!(code(&params("fleet", &many, None)), "invalid_params");
    assert_eq!(code(&params("oura", &["a"], None)), "feed_source_not_found");
    // A file is no source.
    std::fs::write(feed.feeds.join("note"), b"").unwrap();
    assert_eq!(code(&params("note", &["a"], None)), "feed_source_not_found");
    assert!(!feed.store.exists());
    // The most an order lists is fine.
    feed.set(&params("fleet", &many[..ORDER_MAX], None), now());
}

#[test]
fn order_at_is_herdrs_time_and_always_later_than_the_order_it_replaced() {
    let feed = Feed::new();
    let at = |ids: &[&str], when: OffsetDateTime| feed.set(&params("fleet", ids, None), when).0;
    assert_eq!(at(&["a"], now()), order("fleet", &["a"], now()));
    // Another order in the same second is a second later.
    assert_eq!(at(&["b"], now()), order("fleet", &["b"], later(1)));
    // And one sent with the clock behind is still later than the one it replaces.
    assert_eq!(at(&["c"], later(-100)), order("fleet", &["c"], later(2)));
    assert_eq!(at(&["d"], later(60)), order("fleet", &["d"], later(60)));
    // Each source keeps its own.
    assert_eq!(
        feed.set(&params("sre", &["x"], None), later(5)).0,
        order("sre", &["x"], later(5))
    );
}

#[test]
fn the_same_order_again_changes_nothing() {
    let feed = Feed::new();
    feed.set(&params("fleet", &["a", "b"], None), now());
    let written = std::fs::metadata(feed.kept("fleet")).unwrap();
    let (kept, changed) = feed.set(&params("fleet", &["a", "b"], None), later(30));
    assert!(!changed);
    assert_eq!(kept, order("fleet", &["a", "b"], now()));
    let after = std::fs::metadata(feed.kept("fleet")).unwrap();
    assert_eq!(after.modified().unwrap(), written.modified().unwrap());
    // Another order of the same cards is another order.
    let (kept, changed) = feed.set(&params("fleet", &["b", "a"], None), later(30));
    assert!(changed);
    assert_eq!(kept, order("fleet", &["b", "a"], later(30)));
}

#[test]
fn an_order_sent_over_the_one_shown_is_set_only_over_that_one() {
    let feed = Feed::new();
    // Over none, when none was shown.
    let (first, _) = feed.set(&params("fleet", &["a"], None), now());
    // Over the one shown.
    let (second, changed) = feed.set(&params("fleet", &["b"], Some(&first.order_at)), later(5));
    assert!(changed);
    assert_eq!(second, order("fleet", &["b"], later(5)));
    // Not over another set since: another device's order is never lost.
    let stale = feed.refused(&params("fleet", &["c"], Some(&first.order_at)));
    assert_eq!(stale.code, "feed_order_changed");
    assert_eq!(all(&feed.store).unwrap(), std::slice::from_ref(&second));
    // Nor over none when one was shown.
    let none = feed.refused(&params("sre", &["c"], Some(&first.order_at)));
    assert_eq!(none.code, "feed_order_changed");
    // The same order over the one shown keeps it as it is.
    let (same, changed) = feed.set(&params("fleet", &["b"], Some(&second.order_at)), later(9));
    assert!(!changed);
    assert_eq!(same, second);
    // And so does the request that set it, sent again after its answer was lost: it is no
    // other device's order.
    let (resent, changed) = feed.set(&params("fleet", &["b"], Some(&first.order_at)), later(9));
    assert!(!changed);
    assert_eq!(resent, second);
}

#[test]
fn an_order_sent_over_none_is_set_only_while_there_is_none() {
    let feed = Feed::new();
    // Two devices shown no order: the first to send sets it, the other's is refused, not lost.
    let (set, changed) = feed.set(&first("fleet", &["a", "b"]), now());
    assert!(changed);
    assert_eq!(set, order("fleet", &["a", "b"], now()));
    assert_eq!(
        feed.refused(&first("fleet", &["b", "a"])).code,
        "feed_order_changed"
    );
    // The first, sent again after its answer was lost, is no other device's.
    let (resent, changed) = feed.set(&first("fleet", &["a", "b"]), later(3));
    assert!(!changed);
    assert_eq!(resent, set);
    // Over none and over an order at once is no request.
    let both = FeedOrderParams {
        shown_none: true,
        ..params("sre", &["x"], Some(&set.order_at))
    };
    assert_eq!(feed.refused(&both).code, "invalid_params");
    assert_eq!(all(&feed.store).unwrap(), [set]);
}

#[test]
fn orders_are_served_by_source() {
    let feed = Feed::new();
    assert_eq!(feed.listing(), (Some(Vec::new()), None));
    assert_eq!(all(&feed.store).unwrap(), Vec::<FeedOrder>::new());
    feed.set(&params("sre", &["x"], None), now());
    feed.set(&params("fleet", &["a"], None), later(1));
    let both = vec![
        order("fleet", &["a"], later(1)),
        order("sre", &["x"], now()),
    ];
    assert_eq!(all(&feed.store).unwrap(), both);
    assert_eq!(feed.listing(), (Some(both), None));
}

#[test]
fn only_a_record_herdr_wrote_under_its_name_is_an_order() {
    let feed = Feed::new();
    let served = || all(&feed.store).unwrap();
    feed.forged(&|_| {});
    assert_eq!(served(), [order("fleet", &["a", "b"], now())]);
    let changes: [&dyn Fn(&mut serde_json::Value); 7] = [
        &|record| record["v"] = serde_json::json!(2),
        &|record| record["source"] = serde_json::json!("sre"),
        &|record| record["source"] = serde_json::json!(".x"),
        &|record| record["order"] = serde_json::json!(["a", "a"]),
        &|record| record["order"] = serde_json::json!(["a/b"]),
        &|record| record["order_at"] = serde_json::json!(stamp(later(1))),
        &|record| record["set"] = serde_json::json!(i64::MAX),
    ];
    for change in changes {
        feed.forged(change);
        assert_eq!(served(), Vec::<FeedOrder>::new());
    }
    std::fs::write(
        feed.kept("fleet"),
        "x".repeat(RECORD_MAX_BYTES as usize + 1),
    )
    .unwrap();
    assert_eq!(served(), Vec::<FeedOrder>::new());
    // One herdr can't read is none: shown none, the owner's next order replaces it.
    assert_eq!(
        feed.refused(&params("fleet", &["c"], Some(&stamp(now()))))
            .code,
        "feed_order_changed"
    );
    feed.set(&params("fleet", &["c"], None), now());
    assert_eq!(served(), [order("fleet", &["c"], now())]);
    // A name herdr doesn't give, or a folder, is no order.
    std::fs::write(feed.store.join("fleet.json"), b"{}").unwrap();
    std::fs::create_dir(feed.kept("sre")).unwrap();
    assert_eq!(served(), [order("fleet", &["c"], now())]);
    #[cfg(unix)]
    {
        // A link is not followed, even to a record herdr wrote.
        let outside = feed.root.join("outside.json");
        std::fs::copy(feed.kept("fleet"), &outside).unwrap();
        let before = std::fs::read(&outside).unwrap();
        std::fs::remove_file(feed.kept("fleet")).unwrap();
        std::os::unix::fs::symlink(&outside, feed.kept("fleet")).unwrap();
        assert_eq!(served(), Vec::<FeedOrder>::new());
        // And the next order replaces the link, never writing through it.
        feed.set(&params("fleet", &["d"], None), later(1));
        assert!(!std::fs::symlink_metadata(feed.kept("fleet"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&outside).unwrap(), before);
        assert_eq!(served(), [order("fleet", &["d"], later(1))]);
    }
}

#[test]
fn the_tick_removes_only_what_a_write_cut_short_left() {
    let feed = Feed::new();
    feed.set(&params("fleet", &["a"], None), now());
    feed.set(&params("sre", &["x"], None), now());
    let cut = format!(".{}.{}.tmp", record_name(&key("fleet")), std::process::id());
    std::fs::write(feed.store.join(&cut), b"{").unwrap();
    std::fs::write(feed.store.join("other"), b"").unwrap();
    // A source gone, for a moment or for good, keeps its order: only the owner replaces one.
    std::fs::remove_dir_all(feed.feeds.join("sre")).unwrap();
    tick(&feed.store);
    let mut names = vec![
        record_name(&key("fleet")),
        record_name(&key("sre")),
        "other".to_owned(),
    ];
    names.sort();
    assert_eq!(feed.names(), names);
    assert_eq!(all(&feed.store).unwrap().len(), 2);
    // The tick makes no store.
    let empty = Feed::new();
    tick(&empty.store);
    assert!(!empty.store.exists());
}

#[test]
fn an_order_too_large_to_read_back_is_refused() {
    let feed = Feed::new();
    let long: Vec<String> = (0..300).map(|n| format!("{n:0>1000}")).collect();
    let long: Vec<&str> = long.iter().map(String::as_str).collect();
    assert_eq!(
        feed.refused(&params("fleet", &long, None)).code,
        "invalid_params"
    );
    assert_eq!(all(&feed.store).unwrap(), Vec::<FeedOrder>::new());
    // As large as is kept is read back.
    let fits: Vec<String> = (0..200).map(|n| format!("{n:0>1000}")).collect();
    let fits: Vec<&str> = fits.iter().map(String::as_str).collect();
    let (kept, _) = feed.set(&params("fleet", &fits, None), now());
    assert_eq!(all(&feed.store).unwrap(), [kept]);
}

#[cfg(unix)]
#[test]
fn a_store_that_is_no_folder_of_the_owners_is_never_followed() {
    let feed = Feed::new();
    let elsewhere = feed.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::create_dir_all(feed.store.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &feed.store).unwrap();
    let (listed, error) = feed.listing();
    assert_eq!(listed, Some(Vec::new()));
    assert!(error.is_some());
    assert_eq!(all(&feed.store).unwrap_err().code, "feed_read_failed");
    assert_eq!(
        feed.refused(&params("fleet", &["a"], None)).code,
        "feed_write_failed"
    );
    tick(&feed.store);
    assert_eq!(tree(&elsewhere), Vec::<PathBuf>::new());
    // A file where the store goes is no store either.
    std::fs::remove_file(&feed.store).unwrap();
    std::fs::write(&feed.store, b"").unwrap();
    assert_eq!(
        feed.refused(&params("fleet", &["a"], None)).code,
        "feed_write_failed"
    );
    assert_eq!(all(&feed.store).unwrap_err().code, "feed_read_failed");
}

#[cfg(unix)]
#[test]
fn a_lock_restored_read_only_still_lets_orders_be_read() {
    use std::os::unix::fs::PermissionsExt as _;
    let feed = Feed::new();
    feed.set(&params("fleet", &["a"], None), now());
    std::fs::set_permissions(
        feed.store.join(LOCK),
        std::fs::Permissions::from_mode(0o400),
    )
    .unwrap();
    assert_eq!(all(&feed.store).unwrap(), [order("fleet", &["a"], now())]);
    assert_eq!(feed.listing().1, None);
}

#[test]
fn an_order_waits_only_so_long_for_the_store_another_holds() {
    let feed = Feed::new();
    feed.set(&params("fleet", &["a"], None), now());
    let held = feed.hold();
    let started = Instant::now();
    let (listed, error) = feed.listing();
    assert_eq!(listed, Some(Vec::new()));
    assert!(error.is_some_and(|error| error.contains("busy")));
    assert_eq!(
        feed.refused(&params("fleet", &["b"], None)).code,
        "feed_write_failed"
    );
    assert!(started.elapsed() >= LOCK_WAIT * 2);
    // The tick does not wait: it tidies at its next turn.
    let ticked = Instant::now();
    tick(&feed.store);
    assert!(ticked.elapsed() < LOCK_WAIT);
    drop(held);
    assert_eq!(all(&feed.store).unwrap(), [order("fleet", &["a"], now())]);
}
