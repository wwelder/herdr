//! `on-message`: a program a source may keep beside its cards, `<source>/on-message`, that
//! herdr wakes when the owner writes a message about one of its cards (`feed.discuss`), so
//! its publisher can answer him without polling for messages.
//!
//! The message is kept first ([`super::messages`]); only then is the program woken, on a
//! thread of its own, so `feed.discuss` answers the owner's device as soon as the message is
//! kept, however long the program runs. A message is never an answer: for one, herdr writes
//! no reply, records no answer, closes no question and never runs `on-reply`. What the
//! program does with the message is its own; it answers the owner, if it does, with a step
//! in its card's `history` whose `re` is the message's token, as any publisher does.
//!
//! The program gets one line of JSON on stdin, [`Payload`], and the card's file as its
//! argument while the card is there (none otherwise); it runs in the source's folder. An
//! exit 0 is done. Exit 75 (`EX_TEMPFAIL`: busy, try again) wakes it again after each wait
//! of [`BACKOFF`], at most that many times. Any other failure, or a program that runs longer
//! than [`TIMEOUT`], is logged and not tried again. Wakes are kept in memory only: a server
//! that stops while one waits drops it, so a publisher that must not miss a message still
//! reads `feed.messages` (or `feed.list`). One source's program runs one wake at a time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;

use super::{is_executable, read_capped, run_program};
use crate::api::schema::FeedMessage;

/// The program's name in a source's folder.
pub(super) const PROGRAM: &str = "on-message";
/// The exit code that asks to be woken again later (`EX_TEMPFAIL`).
pub(super) const TRY_AGAIN: i32 = 75;
/// The waits before each wake again after an exit 75: at most this many more wakes.
pub(super) const BACKOFF: [Duration; 5] = [
    Duration::from_secs(20),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
    Duration::from_secs(600),
];
/// How long one wake may run before it is stopped.
pub(super) const TIMEOUT: Duration = Duration::from_secs(120);

/// What the program reads on stdin, one line of JSON.
#[derive(Debug, Serialize)]
struct Payload<'a> {
    source: &'a str,
    /// The card's own id (`id` in `feed.list`, up to any `/`).
    card: &'a str,
    /// The message's token: a reply step's `re`.
    message: &'a str,
    at: &'a str,
    text: &'a str,
    /// The question the owner saw, or `null`.
    generation: Option<&'a str>,
    /// The pane that asked the card, when herdr wrote it for one (its `asker`).
    #[serde(skip_serializing_if = "Option::is_none")]
    target_pane: Option<String>,
    /// That pane's server session.
    #[serde(skip_serializing_if = "Option::is_none")]
    target_session: Option<String>,
    /// How many images the owner sent with it (`feed.messages` serves them).
    #[serde(skip_serializing_if = "is_zero")]
    images: usize,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// One message to wake a source's program with.
pub(super) struct Wake {
    program: PathBuf,
    card: Option<PathBuf>,
    input: Vec<u8>,
    source: String,
    message: String,
}

/// How waking a program with one message ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Woke {
    /// It exited 0, after this many runs, saying this.
    Took(u32, Option<String>),
    /// It exited 75 on every run, this many.
    GaveUp(u32),
    /// It failed otherwise on the last of this many runs.
    Failed(u32, String),
}

/// The wake of `feeds/<source>/on-message` for `message`, when the source keeps that program
/// and it can be run; none otherwise.
pub(super) fn wake_for(feeds: &Path, message: &FeedMessage) -> Option<Wake> {
    let folder = feeds.join(&message.source);
    let program = folder.join(PROGRAM);
    if !is_executable(&program) {
        return None;
    }
    let card = folder.join(format!("{}.json", message.id));
    let card = card.is_file().then_some(card);
    let (target_pane, target_session) = card.as_deref().map(asker_of).unwrap_or_default();
    let payload = Payload {
        source: &message.source,
        card: &message.id,
        message: &message.message,
        at: &message.at,
        text: &message.text,
        generation: message.generation.as_deref(),
        target_pane,
        target_session,
        images: message.images.len(),
    };
    let mut input = serde_json::to_vec(&payload).ok()?;
    input.push(b'\n');
    Some(Wake {
        program,
        card,
        input,
        source: message.source.clone(),
        message: message.message.clone(),
    })
}

/// The pane and session a card herdr wrote for a pane names as its `asker`.
fn asker_of(card: &Path) -> (Option<String>, Option<String>) {
    let Some(card) = read_capped(card)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
    else {
        return (None, None);
    };
    let field = |name: &str| {
        card["asker"][name]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    (field("pane_id"), field("session"))
}

/// Wakes `feeds/<source>/on-message` for `message` on a thread of its own ([`Wake::run`]),
/// when the source keeps that program; returns at once.
pub(super) fn wake(feeds: &Path, message: &FeedMessage) {
    let Some(wake) = wake_for(feeds, message) else {
        return;
    };
    let spawned = crate::thread_spawn::spawn_named("herdr-feed-on-message", move || {
        let woke = wake.run(&BACKOFF, TIMEOUT, &std::thread::sleep);
        wake.log(&woke);
    });
    if let Err(err) = spawned {
        tracing::warn!(error = %err, "feed: couldn't start on-message");
    }
}

/// The lock that keeps a program to one wake at a time, by its path.
fn running(program: &Path) -> Arc<Mutex<()>> {
    static RUNNING: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut running = RUNNING
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(running.entry(program.to_owned()).or_default())
}

impl Wake {
    /// Runs the program with the message, again after each wait of `backoff` while it exits
    /// 75, each run stopped after `timeout`; `sleep` waits. The source's lock is held while
    /// the program runs, never while it waits.
    pub(super) fn run(
        &self,
        backoff: &[Duration],
        timeout: Duration,
        sleep: &dyn Fn(Duration),
    ) -> Woke {
        let lock = running(&self.program);
        let mut runs = 0u32;
        loop {
            runs += 1;
            let ran = {
                let _held = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                run_program(
                    &self.program,
                    self.card.as_deref(),
                    &self.input,
                    timeout,
                    PROGRAM,
                )
            };
            let finished = match ran {
                Ok(finished) => finished,
                Err(why) => return Woke::Failed(runs, why),
            };
            if finished.status.code() == Some(TRY_AGAIN) {
                match backoff.get(runs as usize - 1) {
                    Some(wait) => {
                        sleep(*wait);
                        continue;
                    }
                    None => return Woke::GaveUp(runs),
                }
            }
            return match finished.outcome(PROGRAM) {
                Ok(said) => Woke::Took(runs, said),
                Err(why) => Woke::Failed(runs, why),
            };
        }
    }

    fn log(&self, woke: &Woke) {
        let (source, message) = (&self.source, &self.message);
        match woke {
            Woke::Took(runs, _) => {
                tracing::info!(%source, %message, runs, "feed: on-message took the owner's message");
            }
            Woke::GaveUp(runs) => {
                tracing::warn!(%source, %message, runs, "feed: on-message was busy every time; the publisher reads the message later");
            }
            Woke::Failed(runs, why) => {
                tracing::warn!(%source, %message, runs, %why, "feed: on-message failed");
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Instant;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "herdr-on-message-{name}-{}-{:?}",
                std::process::id(),
                Instant::now()
            ));
            std::fs::create_dir_all(dir.join("kg")).unwrap();
            Self(dir)
        }

        fn source(&self) -> PathBuf {
            self.0.join("kg")
        }

        fn install(&self, script: &str) {
            let program = self.source().join(PROGRAM);
            std::fs::write(&program, script).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn message(id: &str) -> FeedMessage {
        FeedMessage {
            source: "kg".to_owned(),
            id: id.to_owned(),
            message: "1797600000-0123456789abcdef".to_owned(),
            at: "2026-12-18T12:00:00Z".to_owned(),
            text: "How long will it take?\nAnd why?".to_owned(),
            generation: Some("q-r1".to_owned()),
            images: Vec::new(),
        }
    }

    const NO_WAIT: [Duration; 5] = [Duration::ZERO; 5];

    fn no_sleep(_: Duration) {}

    fn runs(dir: &Dir) -> usize {
        std::fs::read_to_string(dir.source().join("runs"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    #[test]
    fn no_program_no_wake() {
        let dir = Dir::new("none");
        assert!(wake_for(&dir.0, &message("q")).is_none());
        std::fs::write(dir.source().join(PROGRAM), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(
            dir.source().join(PROGRAM),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(wake_for(&dir.0, &message("q")).is_none(), "not executable");
    }

    #[test]
    fn the_program_reads_one_line_of_json_and_the_card_as_its_argument() {
        let dir = Dir::new("payload");
        std::fs::write(
            dir.source().join("q.json"),
            r#"{"title":"Merge?","asker":{"session":"orch","pane_id":"w4:p1","agent":"sre"}}"#,
        )
        .unwrap();
        dir.install("#!/bin/sh\ncat > input\nprintf '%s' \"$1\" > arg\npwd > cwd\necho took it\n");
        let wake = wake_for(&dir.0, &message("q")).unwrap();
        assert_eq!(
            wake.run(&NO_WAIT, TIMEOUT, &no_sleep),
            Woke::Took(1, Some("took it".to_owned()))
        );
        let input = std::fs::read_to_string(dir.source().join("input")).unwrap();
        assert!(input.ends_with('\n'));
        assert_eq!(input.lines().count(), 1, "one line: {input}");
        let payload: serde_json::Value = serde_json::from_str(&input).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "source": "kg",
                "card": "q",
                "message": "1797600000-0123456789abcdef",
                "at": "2026-12-18T12:00:00Z",
                "text": "How long will it take?\nAnd why?",
                "generation": "q-r1",
                "target_pane": "w4:p1",
                "target_session": "orch",
            })
        );
        assert_eq!(
            std::fs::read_to_string(dir.source().join("arg")).unwrap(),
            dir.source().join("q.json").display().to_string()
        );
        assert_eq!(
            std::fs::canonicalize(
                std::fs::read_to_string(dir.source().join("cwd"))
                    .unwrap()
                    .trim()
            )
            .unwrap(),
            std::fs::canonicalize(dir.source()).unwrap()
        );
    }

    #[test]
    fn a_card_that_is_gone_has_no_argument_and_no_target() {
        let dir = Dir::new("gone");
        dir.install("#!/bin/sh\ncat > input\necho \"$#\" > argc\n");
        let mut message = message("q");
        message.generation = None;
        let wake = wake_for(&dir.0, &message).unwrap();
        assert!(matches!(
            wake.run(&NO_WAIT, TIMEOUT, &no_sleep),
            Woke::Took(1, _)
        ));
        assert_eq!(
            std::fs::read_to_string(dir.source().join("argc"))
                .unwrap()
                .trim(),
            "0"
        );
        let payload: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.source().join("input")).unwrap())
                .unwrap();
        assert_eq!(payload["generation"], serde_json::Value::Null);
        assert!(payload.get("target_pane").is_none());
        assert!(payload.get("images").is_none());
    }

    #[test]
    fn busy_is_woken_again_until_it_takes_it_and_never_past_the_backoff() {
        let dir = Dir::new("busy");
        // Busy twice, then it takes the message.
        dir.install(
            "#!/bin/sh\ncat > /dev/null\necho run >> runs\n[ \"$(wc -l < runs)\" -ge 3 ] || exit 75\necho done\n",
        );
        let waits = Mutex::new(Vec::new());
        let sleep = |wait: Duration| waits.lock().unwrap().push(wait);
        let wake = wake_for(&dir.0, &message("q")).unwrap();
        assert_eq!(
            wake.run(&BACKOFF, TIMEOUT, &sleep),
            Woke::Took(3, Some("done".to_owned()))
        );
        assert_eq!(*waits.lock().unwrap(), BACKOFF[..2].to_vec());
        assert_eq!(runs(&dir), 3);

        // Busy every time: one run, then one more for each wait, and no more.
        let dir = Dir::new("always-busy");
        dir.install("#!/bin/sh\ncat > /dev/null\necho run >> runs\nexit 75\n");
        let wake = wake_for(&dir.0, &message("q")).unwrap();
        assert_eq!(
            wake.run(&NO_WAIT, TIMEOUT, &no_sleep),
            Woke::GaveUp(1 + NO_WAIT.len() as u32)
        );
        assert_eq!(runs(&dir), 1 + NO_WAIT.len());
    }

    #[test]
    fn any_other_failure_or_a_slow_program_is_not_tried_again() {
        let dir = Dir::new("fails");
        dir.install("#!/bin/sh\ncat > /dev/null\necho run >> runs\necho broken >&2\nexit 3\n");
        let wake = wake_for(&dir.0, &message("q")).unwrap();
        match wake.run(&NO_WAIT, TIMEOUT, &no_sleep) {
            Woke::Failed(1, why) => assert!(why.contains("broken"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(runs(&dir), 1);

        // A slow one is stopped with what it started: its child never gets to act.
        let dir = Dir::new("slow");
        dir.install("#!/bin/sh\necho run >> runs\n(sleep 1; touch acted-after) &\nsleep 5\n");
        let wake = wake_for(&dir.0, &message("q")).unwrap();
        match wake.run(&NO_WAIT, Duration::from_millis(300), &no_sleep) {
            Woke::Failed(1, why) => assert!(why.contains("stopped"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(runs(&dir), 1);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(
            !dir.source().join("acted-after").exists(),
            "its child ran on"
        );
    }

    #[test]
    fn a_message_answers_nothing_and_never_runs_on_reply() {
        let dir = Dir::new("not-an-answer");
        let card =
            br#"{"title":"Merge?","question":"Merge it?","actions":[{"id":"yes","label":"Yes"}]}"#;
        std::fs::write(dir.source().join("q.json"), card).unwrap();
        std::fs::write(
            dir.source().join("on-reply"),
            "#!/bin/sh\ntouch ran-on-reply\n",
        )
        .unwrap();
        std::fs::set_permissions(
            dir.source().join("on-reply"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        dir.install("#!/bin/sh\ncat > /dev/null\n");
        let before = super::super::pending_count(&dir.0, time::OffsetDateTime::now_utc());
        let wake = wake_for(&dir.0, &message("q")).unwrap();
        assert!(matches!(
            wake.run(&NO_WAIT, TIMEOUT, &no_sleep),
            Woke::Took(1, None)
        ));
        let mut names: Vec<String> = std::fs::read_dir(dir.source())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["on-message", "on-reply", "q.json"]);
        assert_eq!(std::fs::read(dir.source().join("q.json")).unwrap(), card);
        assert_eq!(
            super::super::pending_count(&dir.0, time::OffsetDateTime::now_utc()),
            before
        );
    }

    #[test]
    fn waking_returns_at_once_and_the_program_runs_behind_it() {
        let dir = Dir::new("async");
        dir.install("#!/bin/sh\ncat > /dev/null\nsleep 1\ntouch ran\n");
        let started = Instant::now();
        wake(&dir.0, &message("q"));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.source().join("ran").exists() {
            assert!(Instant::now() < deadline, "on-message never ran");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn one_source_runs_one_wake_at_a_time() {
        let dir = Dir::new("serial");
        // Fails if another run of the program is inside at the same time.
        dir.install(
            "#!/bin/sh\ncat > /dev/null\nmkdir inside 2>/dev/null || { echo overlap >> overlaps; exit 1; }\nsleep 0.3\nrmdir inside\n",
        );
        let threads: Vec<_> = (0..3)
            .map(|_| {
                let wake = wake_for(&dir.0, &message("q")).unwrap();
                std::thread::spawn(move || wake.run(&NO_WAIT, TIMEOUT, &no_sleep))
            })
            .collect();
        for thread in threads {
            assert!(matches!(thread.join().unwrap(), Woke::Took(1, None)));
        }
        assert!(!dir.source().join("overlaps").exists());
    }
}
