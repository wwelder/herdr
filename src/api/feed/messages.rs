//! The owner's messages about a card: what the owner says with `feed.discuss` without
//! answering it, a discussion on a card still open or a follow-up on one answered or done.
//!
//! The owner's words are herdr's, what an agent did is its publisher's. herdr writes each
//! message once, in the source's `.herdr/messages/`, and never changes it. A message never
//! answers its card: the card, its answer and its state stay as they are, and nothing herdr
//! decides reads a message. herdr runs nothing for one either: a publisher reads its
//! messages (`feed.messages`, `feed.list`) and replies with a step in its card's `history`
//! whose `re` is the message's token.
//!
//! The store is passive. A message is written once, under the store's lock; a card keeps its
//! newest 200 messages, the oldest going when another comes, and a message goes 90 days after
//! it was sent. Nothing else removes one, and nothing is decided from whether its card is
//! still there.
//!
//! The store is kept on unix only ([`store`]): it is used only through handles to its
//! folders, which std offers on unix alone. A Windows Feed host keeps no messages and
//! refuses `feed.discuss`.

#[cfg(unix)]
mod store;
#[cfg(unix)]
pub(super) use store::{about, discuss, listed, tick};
#[cfg(not(unix))]
pub(super) use unsupported::{about, discuss, listed, tick};

/// A token as herdr mints them ([`super::answer_id`]): Unix seconds, `-`, then 16 lowercase
/// hex digits. It names exactly one message.
pub(super) fn is_token(token: &str) -> bool {
    token_time(token).is_some()
}

/// When the message `token` names was sent, in Unix seconds; none for anything that is not
/// a token as herdr mints them.
fn token_time(token: &str) -> Option<i64> {
    let (seconds, random) = token.split_once('-')?;
    let plain_seconds = !seconds.is_empty()
        && seconds.bytes().all(|byte| byte.is_ascii_digit())
        && (seconds == "0" || !seconds.starts_with('0'));
    let plain_random = random.len() == 16
        && random
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !plain_seconds || !plain_random {
        return None;
    }
    seconds.parse().ok()
}

/// Where no message store is kept: `feed.list` sends no `messages`, and `feed.discuss` and
/// `feed.messages` are refused.
#[cfg(not(unix))]
mod unsupported {
    use std::path::Path;

    use time::OffsetDateTime;

    use crate::api::feed::error;
    use crate::api::schema::{ErrorBody, FeedCardInfo, FeedDiscussParams, FeedMessage};

    fn unsupported() -> ErrorBody {
        error(
            "feed_unsupported",
            "the owner's messages are kept only on a macOS or Linux Feed host",
        )
    }

    pub(in crate::api::feed) fn discuss(
        _dir: &Path,
        _params: &FeedDiscussParams,
        _now: OffsetDateTime,
    ) -> Result<FeedMessage, ErrorBody> {
        Err(unsupported())
    }

    pub(in crate::api::feed) fn about(
        _dir: &Path,
        _source: &str,
        _id: &str,
        _now: OffsetDateTime,
    ) -> Result<Vec<FeedMessage>, ErrorBody> {
        Err(unsupported())
    }

    pub(in crate::api::feed) fn listed(
        _dir: &Path,
        _cards: &[FeedCardInfo],
        _now: OffsetDateTime,
    ) -> (Option<Vec<FeedMessage>>, Option<String>) {
        (None, None)
    }

    pub(in crate::api::feed) fn tick(_dir: &Path, _now: OffsetDateTime) {}
}
