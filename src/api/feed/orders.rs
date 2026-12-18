//! The owner's order of a source's cards: the order the owner drags them into, set with
//! `feed.order`, which a source reads (`feed.orders`, `feed.list`) and applies to what it
//! publishes, as fleet renumbers its priorities.
//!
//! Like the owner's messages and requests, an order is the owner's say, so herdr keeps it in
//! its own state folder ([`super::orders_dir`]), never in a source's folder. A source has one
//! order, `<store>/<key>.json` ([`key`] of the source's name), which each `feed.order`
//! replaces whole. The store is made and checked as the message store is ([`own_store`]),
//! with one lock, `.lock`, taken the same way ([`lock_of`]): a writer holds it alone, a reader
//! shares it, and a request waits at most [`LOCK_WAIT`] for it. A record is read only as a
//! regular file of the owner's that reads as one herdr wrote under its name ([`read`]); one
//! that doesn't counts as no order, and the next `feed.order` replaces it.
//!
//! **`order_at` is herdr's time, never a client's:** when the order was set, to the second,
//! and later than the order it replaced (a second later when the clock says otherwise; a
//! record herdr can't read, a newer herdr's say, is replaced as if there were none), so a
//! source tells a newer order from one it already applied by comparing it with its own record
//! of what it applied. A client that sends the `order_at` it was shown (`base_order_at`, as
//! served), or that it was shown none (`shown_none`), sets its order only over that one: one
//! set since on another device is `feed_order_changed`, never silently replaced. The same order again changes nothing, not
//! even `order_at`, whatever it was sent over, so a request resent after its answer was lost
//! is never taken for another device's.
//!
//! An order is kept until the owner sets another, one per source, each at most
//! [`RECORD_MAX_BYTES`]: an order that would be larger is refused, so every order kept can be
//! read back. The tick removes only what a write cut short left.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::messages::{
    holds, is_card_id, is_key, is_source, key, lock_by, lock_of, own_store, LOCK_WAIT,
};
use super::{error, stamp, write_private};
use crate::api::schema::{ErrorBody, FeedOrder, FeedOrderParams};

const VERSION: u32 = 1;
/// The most cards one order lists.
pub(super) const ORDER_MAX: usize = 1000;
/// The largest record kept, and read back: a larger order is refused.
const RECORD_MAX_BYTES: u64 = 256 * 1024;
const GONE: &str = "the order store is gone";

/// One source's order as herdr keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    v: u32,
    source: String,
    order: Vec<String>,
    /// When it was set, as every Feed time is served: [`stamp`] of `set`.
    order_at: String,
    /// When it was set, in Unix seconds.
    set: i64,
}

impl Record {
    fn info(self) -> FeedOrder {
        FeedOrder {
            source: self.source,
            order: self.order,
            order_at: self.order_at,
        }
    }
}

/// What an order must be; none when it is fine.
fn refusal(order: &[String]) -> Option<String> {
    if order.len() > ORDER_MAX {
        return Some(format!("order lists more than {ORDER_MAX} cards"));
    }
    if !order.iter().all(|id| is_card_id(id)) {
        return Some("order lists only cards' ids".to_owned());
    }
    let mut seen = std::collections::HashSet::new();
    if !order.iter().all(|id| seen.insert(id)) {
        return Some("order lists a card twice".to_owned());
    }
    None
}

/// [`stamp`] of Unix second `set`; none past what a time holds.
fn stamp_of(set: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(set).ok().map(stamp)
}

fn record_name(key: &str) -> String {
    format!("{key}.json")
}

/// What an entry of the store is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// `<key>.json`: a source's order.
    Record,
    /// `.<key>.json.<pid>.tmp`: what [`write_private`] leaves when it is cut short.
    Temp,
}

struct Entry {
    part: Part,
    key: String,
    path: PathBuf,
}

/// What the entry `name` is; none for anything herdr does not write there.
fn entry(name: &str) -> Option<(Part, String)> {
    let (part, record) = match name.strip_prefix('.') {
        Some(hidden) => {
            let (written, pid) = hidden.strip_suffix(".tmp")?.rsplit_once('.')?;
            if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            (Part::Temp, written)
        }
        None => (Part::Record, name),
    };
    let key = record.strip_suffix(".json")?;
    is_key(key).then(|| (part, key.to_owned()))
}

/// The entries of `store` herdr names, regular files only.
fn entries(store: &Path) -> std::io::Result<Vec<Entry>> {
    let mut found = Vec::new();
    for item in std::fs::read_dir(store)? {
        let item = item?;
        if !item.file_type()?.is_file() {
            continue;
        }
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if let Some((part, key)) = entry(&name) {
            found.push(Entry {
                part,
                key,
                path: item.path(),
            });
        }
    }
    Ok(found)
}

/// The record at `path` of the source whose [`key`] is `of`: none when it is not one herdr
/// wrote there (another version, a source whose key disagrees, an order herdr would refuse, a
/// time that disagrees, too large, a link, no regular file, another user's). An error reading
/// it is said. The one way a record is read.
fn read(path: &Path, of: &str) -> std::io::Result<Option<Record>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    match crate::platform::open_own_file(path, false) {
        Ok(file) => file.take(RECORD_MAX_BYTES + 1).read_to_end(&mut bytes)?,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
            ) =>
        {
            return Ok(None)
        }
        Err(err) => return Err(err),
    };
    if bytes.len() as u64 > RECORD_MAX_BYTES {
        return Ok(None);
    }
    Ok(serde_json::from_slice::<Record>(&bytes)
        .ok()
        .filter(|record| {
            record.v == VERSION
                && is_source(&record.source)
                && key(&record.source) == of
                && refusal(&record.order).is_none()
                && stamp_of(record.set).as_deref() == Some(record.order_at.as_str())
        }))
}

/// Every order in `store`, for one who holds its lock, each read and checked ([`read`]), by
/// source.
fn locked(store: &Path) -> std::io::Result<Vec<Record>> {
    let mut found = Vec::new();
    for entry in entries(store)? {
        if entry.part == Part::Record {
            if let Some(record) = read(&entry.path, &entry.key)? {
                found.push(record);
            }
        }
    }
    found.sort_by(|a, b| a.source.cmp(&b.source));
    Ok(found)
}

/// Every order in `store`, by source, read under its lock, shared, taken by `deadline`. No
/// store is no orders; one that is no folder of the owner's, or a link, is an error, never
/// followed.
fn kept(store: &Path, deadline: Instant) -> std::io::Result<Vec<Record>> {
    if !crate::platform::own_folder(store)? {
        return Ok(Vec::new());
    }
    let lock = lock_of(store, false)?;
    lock_by(deadline, || lock.try_lock_shared())?;
    locked(store)
}

fn unreadable(err: std::io::Error) -> String {
    format!("orders can't be read: {err}")
}

/// What `feed.list` carries of the orders: every one, by source, and why they can't be
/// listed, when they can't, read by `deadline`. Always some: this host keeps orders.
pub(super) fn listed(store: &Path, deadline: Instant) -> (Option<Vec<FeedOrder>>, Option<String>) {
    match kept(store, deadline) {
        Ok(records) => (Some(records.into_iter().map(Record::info).collect()), None),
        Err(err) => (Some(Vec::new()), Some(unreadable(err))),
    }
}

/// `feed.orders`: every order kept, by source. A store that can't be read is an error, never
/// an empty list.
pub(super) fn all(store: &Path) -> Result<Vec<FeedOrder>, ErrorBody> {
    kept(store, Instant::now() + LOCK_WAIT)
        .map(|records| records.into_iter().map(Record::info).collect())
        .map_err(|err| error("feed_read_failed", unreadable(err)))
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// `feed.order`: keeps in `store` the owner's order of a source of the Feed's folder `feeds`,
/// set `now`, in place of the one it had. No source's folder is touched and nothing runs.
/// Returns the order kept, and whether it is new: the same order again is kept as it was.
pub(super) fn set(
    feeds: &Path,
    store: &Path,
    params: &FeedOrderParams,
    now: OffsetDateTime,
) -> Result<(FeedOrder, bool), ErrorBody> {
    let invalid = |message: &str| error("invalid_params", message);
    if !is_source(&params.source) {
        return Err(invalid("source must be a source's name"));
    }
    if let Some(refused) = refusal(&params.order) {
        return Err(invalid(&refused));
    }
    if params.shown_none && params.base_order_at.is_some() {
        return Err(invalid("send base_order_at or shown_none, not both"));
    }
    let known = holds(feeds, &|name| name == params.source, true).map_err(|err| {
        error(
            "feed_read_failed",
            format!("couldn't look for source {}: {err}", params.source),
        )
    })?;
    if !known {
        return Err(error(
            "feed_source_not_found",
            format!("no source {} on this machine", params.source),
        ));
    }
    own_store(store, GONE).map_err(write_failed)?;
    let lock = lock_of(store, true).map_err(write_failed)?;
    lock_by(Instant::now() + LOCK_WAIT, || lock.try_lock()).map_err(write_failed)?;
    let of = key(&params.source);
    let path = store.join(record_name(&of));
    let was = read(&path, &of).map_err(|err| error("feed_read_failed", unreadable(err)))?;
    // The order there already is kept as it is, whatever it was sent over: a request resent
    // after its answer was lost is never taken for another device's.
    if let Some(was) = was.as_ref().filter(|was| was.order == params.order) {
        return Ok((was.clone().info(), false));
    }
    let shown = match (&params.base_order_at, params.shown_none) {
        (Some(base), _) => Some(Some(base)),
        (None, true) => Some(None),
        (None, false) => None,
    };
    if let Some(shown) = shown {
        if was.as_ref().map(|was| &was.order_at) != shown {
            return Err(error(
                "feed_order_changed",
                format!(
                    "the order of {} was set again since it was shown; order the cards as they are now",
                    params.source
                ),
            ));
        }
    }
    // Later than the order it replaces, whatever the clock says.
    let set = was.as_ref().map_or(now.unix_timestamp(), |was| {
        now.unix_timestamp().max(was.set.saturating_add(1))
    });
    let order_at =
        stamp_of(set).ok_or_else(|| write_failed("the order's time is past what herdr can say"))?;
    let record = Record {
        v: VERSION,
        source: params.source.clone(),
        order: params.order.clone(),
        order_at,
        set,
    };
    let bytes = serde_json::to_vec(&record).map_err(write_failed)?;
    if bytes.len() as u64 > RECORD_MAX_BYTES {
        return Err(invalid(&format!(
            "the order is larger than {} KiB",
            RECORD_MAX_BYTES / 1024
        )));
    }
    write_private(&path, &bytes).map_err(write_failed)?;
    Ok((record.info(), true))
}

/// The Feed host's work on orders, on every server's tick, under the store's lock (one another
/// holds waits for the next tick): what a write cut short left is removed. The tick makes no
/// store, and in it no more than its lock.
pub(super) fn tick(store: &Path) {
    if let Err(err) = tidy(store) {
        tracing::debug!(error = %err, "feed: the orders can't be tidied");
    }
}

fn tidy(store: &Path) -> std::io::Result<()> {
    match crate::platform::own_folder(store) {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(err) => return Err(err),
    }
    let lock = lock_of(store, true)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(err)) => return Err(err),
    }
    for entry in entries(store)? {
        // Every write is made under the lock held here, so a temp file now is one whose write
        // was cut short.
        if entry.part == Part::Temp {
            if let Err(err) = std::fs::remove_file(&entry.path) {
                tracing::debug!(path = %entry.path.display(), error = %err, "feed: an order's temp file can't be removed");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
