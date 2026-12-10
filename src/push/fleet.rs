//! One Live Activity for the whole machine. Each herdr session is its own server, and all of
//! them push to the same registered activities, so a server alone would show only its own
//! session. Instead every server records its own aggregate as `live-activity/<pid>.json`
//! under the config dir and pushes the merge of every live server's file.
//!
//! The lowest live pid also measures host APM every [`TICK`], with or without an activity (the
//! home-screen widget reads it through `accounts.list`): Claude + Codex tool calls per
//! minute over the last five minutes, summed over every user's home on the machine, counted
//! from their transcripts with the same rules as the wezterm status bar's `ai-usage --apm`.
//!
//! The pushed APM is this host's plus what other machines reported to it. A machine reports
//! by writing its own figure to `live-activity/remote/<name>` here, once a minute from cron:
//!
//! ```sh
//! herdr fleet-apm "$HOME" | ssh <this host> 'd=~/.config/herdr/live-activity/remote; \
//!   mkdir -p $d && cat > $d/.<name> && mv $d/.<name> $d/<name>'
//! ```
//!
//! So the phone, registered with one machine, shows the APM of all of them.
//!
//! Unanswered Feed cards travel the same way (HerdrUp's island shows only them, and the app
//! ends the activity at zero; a push never ends it, since it could not start it again): this machine's own count plus what the
//! others reported in `live-activity/remote-cards/<name>` (a separate folder, so a herdr
//! that predates it never reads a card count as APM).

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const TICK: Duration = Duration::from_secs(20);

/// Whether this server can push new cards: set at start and on every config reload.
static CARD_PUSHES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn set_card_pushes(on: bool) {
    CARD_PUSHES.store(on, std::sync::atomic::Ordering::Relaxed);
}
/// How long a machine's reported APM counts. Reports come once a minute, so a machine that
/// misses two drops out of the sum.
const REPORT_MAX_AGE: Duration = Duration::from_secs(150);
/// How long `herdr fleet-apm` under `sudo -n` may take before this host counts only its own.
const SUDO_TIMEOUT: Duration = Duration::from_secs(5);
const APM_WINDOW_SECS: u64 = 5 * 60;
// ponytail: reads only the last 8 MiB of each transcript touched in the window; an agent
// that writes more than that in five minutes is undercounted.
const TAIL_BYTES: u64 = 8 << 20;

fn dir() -> PathBuf {
    crate::config::config_dir().join("live-activity")
}

/// Record this server's own content-state, then return the merge of every live server's
/// with the host APM (`null` when no server has measured it in the last minute).
// Tests push this session alone; see `emit_live_activity`.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn merge_with_peers(own: &Value) -> Value {
    let dir = dir();
    let me = std::process::id();
    write_atomic(&dir.join(format!("{me}.json")), &own.to_string());
    let mut states = vec![own.clone()];
    for (pid, path) in peers(&dir) {
        if pid == me {
            continue;
        }
        if !alive(pid) {
            let _ = std::fs::remove_file(path);
        } else if let Some(state) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_object)
        {
            states.push(state);
        }
    }
    let mut merged = merge(&states);
    merged["apm"] = read_apm(&dir).map_or(Value::Null, Value::from);
    merged["pendingCards"] = pending_cards().into();
    merged
}

/// The APM the Live Activity shows, for the home-screen widget (`accounts.list`).
pub(crate) fn fleet_apm() -> Option<f64> {
    read_apm(&dir())
}

/// Unanswered Feed cards here (the feeds dir is shared by every session) plus what the
/// other machines reported while it is fresh.
fn pending_cards() -> usize {
    let own = crate::api::feed::pending_count(
        &crate::api::feed::feeds_dir(),
        time::OffsetDateTime::now_utc(),
    );
    own + reported_cards(&dir().join("remote-cards"))
}

/// Whether HerdrUp's icon badge has to be sent `cards`: it is not the count the icon was
/// last sent. Records `cards` as sent, in a file every session's server shares, so the
/// session that pushes a new card's alert (which carries the badge) and the others, which
/// all watch the count, do not each push it. With no record yet the count is sent once.
// ponytail: recorded before the push leaves; see `push::dispatch_badge`.
fn badge_moved(dir: &Path, cards: usize) -> bool {
    let path = dir.join("badge");
    let sent = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| text.trim().parse::<usize>().ok());
    if sent == Some(cards) {
        return false;
    }
    write_atomic(&path, &cards.to_string());
    true
}

/// A push that carried the badge `cards` has gone to every device. Sends overlap (each batch
/// is its own thread, in any session), so a newer count may have reached a device before
/// this one did: when the record has moved on, it is forgotten and the next tick sends the
/// count again.
pub(crate) fn badge_sent(cards: usize) {
    forget_badge_unless(&dir(), cards);
}

fn forget_badge_unless(dir: &Path, cards: usize) {
    let path = dir.join("badge");
    if std::fs::read_to_string(&path).is_ok_and(|text| text.trim() != cards.to_string()) {
        let _ = std::fs::remove_file(path);
    }
}

fn reported_cards(remote: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(remote) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|entry| fresh_apm(&entry.path(), REPORT_MAX_AGE))
        .map(|cards| cards as usize)
        .sum()
}

/// Counts add up; the headline, status and timer come from the session whose lead ranks
/// highest (needs you, then working, then idle), as one server already picks its own.
fn merge(states: &[Value]) -> Value {
    fn rank(state: &Value) -> u8 {
        match state["status"].as_str() {
            Some("needsYou") => 0,
            Some("working") => 1,
            _ => 2,
        }
    }
    let sum = |key: &str| states.iter().filter_map(|s| s[key].as_u64()).sum::<u64>();
    let mut merged = states
        .iter()
        .filter(|s| s["totalCount"].as_u64().unwrap_or(0) > 0)
        .min_by_key(|s| rank(s))
        .or(states.first())
        .cloned()
        .unwrap_or_else(
            || json!({ "headline": "No agents", "status": "idle", "workingSince": null }),
        );
    for key in ["needsYouCount", "workingCount", "totalCount"] {
        merged[key] = sum(key).into();
    }
    merged
}

/// Start the ticker that measures APM (on the lowest live pid only) and asks the app loop
/// to push whenever it changes. Every server also pushes once at start, so a session that
/// stays quiet after a restart or live handoff is still in the merge.
///
/// While this server can push ([`set_card_pushes`]) it also hands the app loop each new card
/// that waits for the owner, once across all sessions (`feed::new_cards`), within one
/// [`TICK`]. That is HerdrUp's one notification, so cards a script writes straight into the
/// feeds folder (the fleet orchestrator's `q-*.json`) notify as `herdr feed ask` cards do.
pub(crate) fn start(events: tokio::sync::mpsc::Sender<crate::events::AppEvent>) {
    let spawned = crate::thread_spawn::spawn_named("herdr-fleet", move || {
        let mut last: Option<String> = None;
        let mut last_cards: Option<usize> = None;
        let mut first = true;
        let mut sudo = true;
        loop {
            // Checked every tick: a server that cannot push must not claim cards a peer could.
            let can_push = CARD_PUSHES.load(std::sync::atomic::Ordering::Relaxed);
            let mut counted = None;
            if can_push {
                let feeds = crate::api::feed::feeds_dir();
                let now = time::OffsetDateTime::now_utc();
                let mut alerts = crate::api::feed::new_cards(
                    &feeds,
                    &crate::config::config_dir().join("feeds-pushed"),
                    now,
                );
                alerts.extend(crate::api::feed::claim_overdue(&feeds, now));
                let cards = pending_cards();
                counted = Some(cards);
                // HerdrUp's icon badge follows the count with the app closed. A new card's
                // alert carries it; a card answered (in the app, by text), withdrawn or
                // expired sends the new count alone, 0 included. Every session that can push
                // looks, not only the one that measures (which may be on an older herdr that
                // sends none); the record keeps it to one push.
                // ponytail: up to one TICK late; a push from feed.ask/act would make it instant.
                let moved = badge_moved(&dir(), cards);
                let event = if !alerts.is_empty() {
                    Some(crate::events::AppEvent::FeedAlerts(alerts, cards))
                } else {
                    moved.then_some(crate::events::AppEvent::FeedBadge(cards))
                };
                if event.is_some_and(|event| events.blocking_send(event).is_err()) {
                    return;
                }
            }
            let mut changed = std::mem::take(&mut first);
            let pushing = !crate::persist::activities::load().is_empty();
            // Measured with or without a registered activity: `accounts.list` hands the same
            // APM to the home-screen widget, which must not freeze when the island ends. Only
            // where pushes can go out: leaders are found by the files a pushing server writes,
            // so without push every session would measure.
            if (pushing || can_push) && should_measure(&dir()) {
                // A card written or answered moves no agent, so the ticker notices it.
                // ponytail: up to one TICK late; a push from feed.ask/act would make it instant.
                let cards = counted.unwrap_or_else(pending_cards);
                changed |= last_cards != Some(cards);
                last_cards = Some(cards);
                if let Some(home) = std::env::var_os("HOME") {
                    let apm = format!("{:.1}", host_apm(Path::new(&home), &mut sudo));
                    // Rewritten every tick: its age is how peers know a leader is alive.
                    write_atomic(&dir().join("apm"), &apm);
                    // What the push will carry: ours plus what other machines reported.
                    let total = read_apm(&dir()).map(|total| format!("{total:.1}"));
                    changed |= last != total;
                    last = total;
                }
            }
            if changed
                && pushing
                && events
                    .blocking_send(crate::events::AppEvent::LiveActivityTick)
                    .is_err()
            {
                return;
            }
            std::thread::sleep(TICK);
        }
    });
    if let Err(err) = spawned {
        tracing::warn!(error = %err, "failed to start the live-activity ticker");
    }
}

/// Our own APM plus every other home beside ours. Other users' transcripts are 0600, so
/// they are counted by `herdr fleet-apm` through `sudo -n`; on a machine without
/// passwordless sudo the first refusal leaves only our own.
// ponytail: one sudo per tick (an auth-log line every 20 s); a long-lived helper if that matters.
fn host_apm(home: &Path, sudo: &mut bool) -> f64 {
    let own = apm(home, unix_secs());
    let others: Vec<PathBuf> = home
        .parent()
        .and_then(|parent| std::fs::read_dir(parent).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path != home && path.is_dir())
        .collect();
    if !*sudo || others.is_empty() {
        return own;
    }
    let counted = std::env::current_exe().ok().and_then(|exe| {
        let mut command = std::process::Command::new("sudo");
        command
            .arg("-n")
            .arg(exe)
            .arg("fleet-apm")
            .args(&others)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        // Its own session, so sudo has no terminal to open: with one (a server started from a
        // shell) macOS sudo held it and never returned, even with -n.
        #[cfg(unix)]
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = command.spawn().ok()?;
        // A `sudo -n` that neither answers nor refuses (seen on macOS) must not hold the
        // ticker, which also sends the card pushes: give up, and `*sudo = false` below
        // stops asking. The child is not reaped: a setuid sudo may not be ours to kill.
        let deadline = std::time::Instant::now() + SUDO_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(None) => {
                    let _ = child.kill();
                    return None;
                }
                _ => return None,
            }
        }
        let mut text = String::new();
        child.stdout.take()?.read_to_string(&mut text).ok()?;
        text.trim().parse::<f64>().ok()
    });
    *sudo = counted.is_some();
    own + counted.unwrap_or(0.0)
}

/// `herdr fleet-apm <home>...`: the APM of these homes together, printed for a leader that
/// cannot read them itself.
pub(crate) fn print_apm(homes: &[String]) {
    let now = unix_secs();
    let total: f64 = homes.iter().map(|home| apm(Path::new(home), now)).sum();
    println!("{total:.1}");
}

fn is_leader(dir: &Path) -> bool {
    let me = std::process::id();
    peers(dir)
        .into_iter()
        .all(|(pid, _)| pid >= me || !alive(pid))
}

/// The leader measures. Anyone else does when the leader's figure is overdue: a leader on an
/// older build measures only while an activity runs, and one with push off not at all.
fn should_measure(dir: &Path) -> bool {
    // Well inside the minute `read_apm` accepts, so the figure never lapses in between.
    is_leader(dir) || fresh_apm(&dir.join("apm"), TICK * 3 / 2).is_none()
}

/// This host's APM, when a leader measured it in the last minute, plus what other machines
/// reported. `None` when there is neither.
fn read_apm(dir: &Path) -> Option<f64> {
    let own = fresh_apm(&dir.join("apm"), TICK * 3);
    let reported = reported_apm(&dir.join("remote"));
    if own.is_none() && reported.is_empty() {
        return None;
    }
    let total = own.unwrap_or(0.0) + reported.iter().sum::<f64>();
    Some((total * 10.0).round() / 10.0)
}

/// The figure each reporting machine last wrote into `remote`, while it is still fresh.
/// Hidden files are a report being written (see the module comment).
fn reported_apm(remote: &Path) -> Vec<f64> {
    let Ok(entries) = std::fs::read_dir(remote) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|entry| fresh_apm(&entry.path(), REPORT_MAX_AGE))
        .collect()
}

/// The figure (an APM, or a card count) written in `path` no longer than `max_age` ago.
fn fresh_apm(path: &Path, max_age: Duration) -> Option<f64> {
    let age = std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .ok()?;
    if age > max_age {
        return None;
    }
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|apm| apm.is_finite() && *apm >= 0.0)
}

fn peers(dir: &Path) -> Vec<(u32, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let pid = path
                .file_name()?
                .to_str()?
                .strip_suffix(".json")?
                .parse()
                .ok()?;
            Some((pid, path))
        })
        .collect()
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    crate::platform::process_alive(pid)
}

#[cfg(not(unix))]
fn alive(_pid: u32) -> bool {
    true
}

fn write_atomic(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(tmp);
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Tool calls per minute over the last [`APM_WINDOW_SECS`] across `~/.claude/projects` and
/// `~/.codex/sessions`.
fn apm(home: &Path, now_secs: u64) -> f64 {
    let since = now_secs.saturating_sub(APM_WINDOW_SECS);
    // Transcripts stamp UTC as "2026-11-02T10:11:12.345Z"; the second-resolution prefix
    // compares correctly as a string.
    let Ok(cutoff) = time::OffsetDateTime::from_unix_timestamp(since as i64)
        .map_err(|_| ())
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .map_err(|_| ())
        })
    else {
        return 0.0;
    };
    let cutoff = &cutoff[..19.min(cutoff.len())];
    let since = UNIX_EPOCH + Duration::from_secs(since);
    let mut calls = 0;
    for root in [".claude/projects", ".codex/sessions"] {
        count_tree(&home.join(root), since, cutoff, &mut calls);
    }
    calls as f64 / (APM_WINDOW_SECS as f64 / 60.0)
}

fn count_tree(dir: &Path, since: SystemTime, cutoff: &str, calls: &mut usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            count_tree(&path, since, cutoff, calls);
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.modified().is_ok_and(|modified| modified >= since) {
                *calls += count_file(&path, meta.len(), cutoff);
            }
        }
    }
}

fn count_file(path: &Path, len: u64, cutoff: &str) -> usize {
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0;
    };
    let start = len.saturating_sub(TAIL_BYTES);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_to_end(&mut bytes).is_err() {
        return 0;
    }
    let text = String::from_utf8_lossy(&bytes);
    // A tail read starts mid-line; that partial first line is not JSON.
    text.lines()
        .skip(usize::from(start > 0))
        .filter(|line| line.contains("\"tool_use\"") || line.contains("_call\""))
        .map(|line| calls_in(line, cutoff))
        .sum()
}

fn calls_in(line: &str, cutoff: &str) -> usize {
    let Ok(record) = serde_json::from_str::<Value>(line) else {
        return 0;
    };
    if record["timestamp"].as_str().unwrap_or("") < cutoff {
        return 0;
    }
    if record["type"] == "response_item" {
        // Codex
        return usize::from(matches!(
            record["payload"]["type"].as_str(),
            Some("function_call" | "custom_tool_call")
        ));
    }
    // Claude Code
    record["message"]["content"]
        .as_array()
        .map_or(0, |content| {
            content.iter().filter(|c| c["type"] == "tool_use").count()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reported_cards_sum_fresh_reports_only() {
        let remote = std::env::temp_dir().join(format!("herdr-cards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&remote);
        std::fs::create_dir_all(&remote).unwrap();
        assert_eq!(reported_cards(&remote.join("missing")), 0);
        std::fs::write(remote.join("fleet"), "3\n").unwrap();
        std::fs::write(remote.join(".fleet"), "9\n").unwrap();
        std::fs::write(remote.join("junk"), "x\n").unwrap();
        assert_eq!(
            reported_cards(&remote),
            3,
            "hidden files are reports being written"
        );
    }

    #[test]
    fn the_badge_is_pushed_when_the_count_is_not_what_the_icon_was_last_sent() {
        let dir = std::env::temp_dir().join(format!("herdr-badge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            badge_moved(&dir, 0),
            "nothing sent yet: even zero is sent once"
        );
        assert!(!badge_moved(&dir, 0));
        assert!(badge_moved(&dir, 2), "a count that moved");
        assert!(
            !badge_moved(&dir, 2),
            "by another session too: the record is a file"
        );
        assert!(badge_moved(&dir, 1), "and moved back down");
        forget_badge_unless(&dir, 1);
        assert!(!badge_moved(&dir, 1), "the push that carried it has gone");
        forget_badge_unless(&dir, 2);
        assert!(
            badge_moved(&dir, 1),
            "an older count went out last: sent again"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_follower_measures_only_when_the_leaders_figure_is_overdue() {
        let dir = std::env::temp_dir().join(format!("herdr-measure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(should_measure(&dir), "alone, so the leader");
        std::fs::write(dir.join("1.json"), "{}").unwrap();
        assert!(!is_leader(&dir), "pid 1 is alive and lower");
        assert!(should_measure(&dir), "nobody has measured");
        std::fs::write(dir.join("apm"), "3.0").unwrap();
        assert!(!should_measure(&dir), "the leader just measured");
        std::fs::File::options()
            .write(true)
            .open(dir.join("apm"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - TICK * 2)
            .unwrap();
        assert!(should_measure(&dir), "the leader missed a tick");
        assert_eq!(read_apm(&dir), Some(3.0), "and the figure has not lapsed");
    }

    #[test]
    fn apm_counts_recent_claude_and_codex_tool_calls() {
        let home = std::env::temp_dir().join(format!("herdr-fleet-{}", std::process::id()));
        let claude = home.join(".claude/projects/p");
        let codex = home.join(".codex/sessions/2026/11/02");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::create_dir_all(&codex).unwrap();
        let now = 1_793_613_600; // 2026-11-02T10:00:00Z
        std::fs::write(
            claude.join("a.jsonl"),
            concat!(
                r#"{"timestamp":"2026-11-02T09:58:00.100Z","message":{"content":[{"type":"tool_use"},{"type":"tool_use"},{"type":"text"}]}}"#, "\n",
                r#"{"timestamp":"2026-11-02T09:50:00.000Z","message":{"content":[{"type":"tool_use"}]}}"#, "\n",
                "not json \"tool_use\"\n",
            ),
        )
        .unwrap();
        std::fs::write(
            codex.join("b.jsonl"),
            concat!(
                r#"{"timestamp":"2026-11-02T09:59:00.000Z","type":"response_item","payload":{"type":"function_call"}}"#, "\n",
                r#"{"timestamp":"2026-11-02T09:59:01.000Z","type":"response_item","payload":{"type":"function_call_output"}}"#, "\n",
            ),
        )
        .unwrap();
        // Two Claude calls and one Codex call inside the window: 3 calls / 5 min.
        assert_eq!(apm(&home, now), 0.6);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn pushed_apm_is_this_hosts_plus_what_other_machines_reported() {
        let dir = std::env::temp_dir().join(format!("herdr-fleet-sum-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let remote = dir.join("remote");
        std::fs::create_dir_all(&remote).unwrap();
        assert_eq!(read_apm(&dir), None);

        std::fs::write(dir.join("apm"), "1.2").unwrap();
        assert_eq!(read_apm(&dir), Some(1.2));

        std::fs::write(remote.join("mac"), "0.4\n").unwrap();
        std::fs::write(remote.join("mini"), "2.0").unwrap();
        std::fs::write(remote.join(".mini"), "50").unwrap(); // a report being written
        std::fs::write(remote.join("junk"), "-3").unwrap();
        std::fs::write(remote.join("gone"), "9.0").unwrap(); // stopped reporting
        let old = SystemTime::now() - REPORT_MAX_AGE - Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(remote.join("gone"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(read_apm(&dir), Some(3.6));

        // No leader has measured here in the last minute: the reports still count.
        std::fs::remove_file(dir.join("apm")).unwrap();
        assert_eq!(read_apm(&dir), Some(2.4));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn merge_sums_counts_and_leads_with_the_most_urgent_session() {
        let quiet = json!({"headline": "No agents", "status": "idle", "needsYouCount": 0,
                           "workingCount": 0, "totalCount": 0, "workingSince": null});
        let busy = json!({"headline": "api", "status": "working", "needsYouCount": 0,
                          "workingCount": 2, "totalCount": 3, "workingSince": 5.0});
        let blocked = json!({"headline": "deploy", "status": "needsYou", "needsYouCount": 1,
                             "workingCount": 1, "totalCount": 4, "workingSince": null,
                             "question": "Do you want to proceed?", "agentID": "w2-1",
                             "session": "bot-r"});
        let merged = merge(&[quiet.clone(), busy.clone(), blocked]);
        assert_eq!(merged["headline"], "deploy");
        assert_eq!(merged["question"], "Do you want to proceed?");
        assert_eq!(merged["agentID"], "w2-1");
        assert_eq!(merged["session"], "bot-r");
        assert_eq!(merged["needsYouCount"], 1);
        assert_eq!(merged["workingCount"], 3);
        assert_eq!(merged["totalCount"], 7);
        assert_eq!(merge(&[quiet.clone(), busy])["headline"], "api");
        assert_eq!(merge(&[quiet])["headline"], "No agents");
    }
}
