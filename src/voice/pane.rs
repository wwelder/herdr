//! The app verifies terminal and foreground identity on every snapshot.
//! Socket ownership is a separate kernel check for each new audio leg.
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use crate::api::client::{ApiClient, ApiClientError, ConnectionTarget};
use crate::api::schema::{Method, Request, VoiceTarget};
use crate::terminal::AgyLive;

#[derive(Debug)]
pub(super) enum PaneError {
    AgentChanged,
    Invalid(io::Error),
}

/// None means a transient transport failure with the local process still
/// alive. Existing audio may continue, but no new socket can be admitted.
pub(super) type PaneCheck = Result<Option<Snapshot>, PaneError>;

pub(super) trait Pane: Send + Sync + 'static {
    fn verify_peer(&self, peer: SocketAddr, local: SocketAddr) -> bool;
    fn checked_snapshot(&self) -> PaneCheck;
}

pub(super) struct LocalPane {
    client: ApiClient,
    target: VoiceTarget,
}

impl LocalPane {
    pub fn new(target: VoiceTarget, socket: Option<PathBuf>) -> Self {
        let client = socket.map_or_else(ApiClient::local, |path| {
            ApiClient::for_target(ConnectionTarget::SocketPath(path))
        });
        Self { client, target }
    }
}

impl Pane for LocalPane {
    fn verify_peer(&self, peer: SocketAddr, local: SocketAddr) -> bool {
        crate::platform::voice_peer_matches(peer, local, self.target.pin.pid)
    }

    fn checked_snapshot(&self) -> PaneCheck {
        if !self.target.pin.alive() {
            return Err(PaneError::AgentChanged);
        }
        let request = Request {
            id: "voice-call-host".into(),
            method: Method::VoiceCallSnapshot(self.target.clone()),
        };
        let response = self.client.request_value_bounded(
            &request,
            1024 * 1024,
            Duration::from_millis(400),
            None,
        );
        // A timeout can span an exit or exec. The local check can disprove
        // identity during an outage, never prove terminal ownership.
        if !self.target.pin.alive() {
            return Err(PaneError::AgentChanged);
        }
        parse_check(response)
    }
}

fn parse_check(response: Result<serde_json::Value, ApiClientError>) -> PaneCheck {
    let response = match response {
        Ok(response) => response,
        Err(ApiClientError::Io(err))
            if matches!(
                err.kind(),
                io::ErrorKind::TimedOut
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::Interrupted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::NotFound
            ) =>
        {
            tracing::debug!(%err, "voice snapshot transport temporarily unavailable");
            return Ok(None);
        }
        Err(err) => return Err(PaneError::Invalid(io::Error::other(err))),
    };
    if let Some(error) = response.get("error") {
        return Err(match error["code"].as_str() {
            Some("agent_changed") => PaneError::AgentChanged,
            _ => PaneError::Invalid(io::Error::other("voice snapshot refused")),
        });
    }
    let screen = &response["result"];
    let (Some(text), Some(pane), Some(working)) = (
        screen["text"].as_str(),
        screen["pane_id"].as_str(),
        screen["working"].as_bool(),
    ) else {
        return Err(PaneError::Invalid(io::Error::other(
            "invalid voice snapshot",
        )));
    };
    // Older same-host servers may lack this private field after an update.
    // No tray evidence is always inconclusive, even if Recent looks idle.
    let live = serde_json::from_value(screen["agy_live"].clone()).unwrap_or_default();
    let mut snapshot = Snapshot::parse(text, live);
    snapshot.pane_id = Some(pane.to_owned());
    snapshot.working = working;
    Ok(Some(snapshot))
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Notice {
    Started(String),
    Stopped(String),
    AlreadyLive,
}

impl Notice {
    fn parse(line: &str) -> Option<Self> {
        let text = line.trim_start_matches(['⎿', '🎤', '●', ' ']);
        if let Some(time) = text.strip_prefix("Started voice chat") {
            Some(Self::Started(time.to_owned()))
        } else if let Some(duration) = text.strip_prefix("Stopped voice chat") {
            Some(Self::Stopped(duration.to_owned()))
        } else if text.starts_with("Live mode is already on") {
            Some(Self::AlreadyLive)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Snapshot {
    pub pane_id: Option<String>,
    pub live: AgyLive,
    pub(super) notices: Vec<Notice>,
    pub stopped: bool,
    pub working: bool,
    pub speaking: bool,
    pub user_caption: Option<String>,
    pub agent_caption: Option<String>,
}

impl Snapshot {
    pub(crate) fn parse(text: &str, live: AgyLive) -> Self {
        let mut snapshot = Self {
            live,
            ..Self::default()
        };
        let styled: Vec<StyledLine> = text.lines().map(StyledLine::parse).collect();
        let lines: Vec<&str> = styled.iter().map(|line| line.plain.trim()).collect();
        let mut last_notice = None;
        for (row, line) in lines.iter().enumerate() {
            if let Some(notice) = Notice::parse(line) {
                last_notice = Some(row);
                snapshot.notices.push(notice);
            }
        }
        // Notices are ordered call events. Recent text alone cannot prove
        // that the agent is live, speaking, or out of live mode.
        let AgyLive::Live(row) = &snapshot.live else {
            snapshot.stopped = matches!(snapshot.notices.last(), Some(Notice::Stopped(_)))
                && last_notice.is_some_and(|index| {
                    !lines[index + 1..]
                        .iter()
                        .any(|line| line.starts_with("> /voice"))
                });
            return snapshot;
        };
        snapshot.speaking = row.split(" · ").nth(1) == Some("speaking");
        snapshot.user_caption = row
            .split_once(" · You:")
            .map(|(_, text)| {
                text.rsplit_once(" · f6 ")
                    .map_or(text, |(caption, _)| caption)
                    .trim()
            })
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        // agy's input starts with a horizontal rule followed by a '>' row.
        let Some(top) = lines
            .windows(2)
            .rposition(|pair| pair[0].starts_with("───") && pair[1].starts_with('>'))
        else {
            return snapshot;
        };
        // Only what was said in this call: after its "Started voice chat".
        let start = lines[..top]
            .iter()
            .rposition(|line| line.contains("Started voice chat"))
            .map_or(0, |row| row + 1);
        // The newest run of the talker's lines (unstyled, possibly wrapped),
        // skipping the user's turns, agy's notices and the call's help line.
        let mut run: Vec<&str> = Vec::new();
        for row in (start..top).rev() {
            let talker = !lines[row].is_empty()
                && !lines[row].starts_with(['>', '─', '⎿', '🎤', '●'])
                && !lines[row].starts_with("Talk to the agent;")
                && styled[row].lead_color.is_none();
            if talker {
                run.push(lines[row]);
            } else if !run.is_empty() {
                break;
            }
        }
        if !run.is_empty() {
            run.reverse();
            snapshot.agent_caption = Some(run.join(" "));
        }
        snapshot
    }
}

/// One screen line without its escape sequences, and whether its first visible
/// character is drawn in a foreground color.
struct StyledLine {
    plain: String,
    lead_color: Option<String>,
}

impl StyledLine {
    fn parse(line: &str) -> Self {
        let mut plain = String::with_capacity(line.len());
        let mut color: Option<String> = None;
        let mut lead_color = None;
        let mut seen_text = false;
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\u{1b}' {
                if chars.peek() != Some(&'[') {
                    chars.next();
                    continue;
                }
                chars.next();
                let mut params = String::new();
                let mut final_byte = None;
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        final_byte = Some(next);
                        break;
                    }
                    params.push(next);
                }
                if final_byte == Some('m') {
                    apply_sgr(&params, &mut color);
                }
                continue;
            }
            if ch == '\r' {
                continue;
            }
            if !seen_text && !ch.is_whitespace() {
                seen_text = true;
                lead_color.clone_from(&color);
            }
            plain.push(ch);
        }
        Self { plain, lead_color }
    }
}

/// Tracks the foreground color through one SGR sequence's parameters.
fn apply_sgr(params: &str, color: &mut Option<String>) {
    let fields: Vec<&str> = params.split(';').collect();
    let mut index = 0;
    while index < fields.len() {
        match fields[index] {
            "" | "0" | "39" => *color = None,
            "38" => {
                let take = match fields.get(index + 1) {
                    Some(&"5") => 3,
                    Some(&"2") => 5,
                    _ => 1,
                };
                let end = (index + take).min(fields.len());
                *color = Some(fields[index..end].join(";"));
                index = end;
                continue;
            }
            code if code.len() == 2
                && (code.starts_with('3') || code.starts_with('9'))
                && code.bytes().all(|byte| byte.is_ascii_digit())
                && code != "38" =>
            {
                *color = Some(code.to_owned());
            }
            _ => {}
        }
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_start_token_skips_snapshot_even_for_the_same_executable() {
        let pid = std::process::id();
        let mut pin = crate::api::schema::AgyPin {
            pid,
            start: crate::platform::process_start_token(pid).unwrap(),
            executable: crate::platform::process_executable(pid).unwrap(),
        };
        assert!(pin.alive());
        pin.start ^= 1;
        let pane = LocalPane::new(
            VoiceTarget {
                terminal_id: "gone".into(),
                pin,
            },
            Some(PathBuf::new()),
        );
        assert!(matches!(
            pane.checked_snapshot(),
            Err(PaneError::AgentChanged)
        ));
    }

    #[test]
    fn voice_snapshot_distinguishes_identity_loss_transport_and_protocol_errors() {
        let error = |code| parse_check(Ok(serde_json::json!({"error":{"code":code}})));
        assert!(matches!(
            error("agent_changed"),
            Err(PaneError::AgentChanged)
        ));
        assert!(matches!(error("forbidden"), Err(PaneError::Invalid(_))));
        assert!(matches!(
            parse_check(Ok(serde_json::json!({}))),
            Err(PaneError::Invalid(_))
        ));
        let transport = |kind| parse_check(Err(ApiClientError::Io(io::Error::from(kind))));
        assert_eq!(transport(io::ErrorKind::TimedOut).unwrap(), None);
        assert!(matches!(
            transport(io::ErrorKind::InvalidData),
            Err(PaneError::Invalid(_))
        ));
    }

    #[test]
    fn voice_snapshot_never_uses_historical_trays_as_evidence_or_captions() {
        let text = "────\n> old\n────\n ● Live 00:14 · speaking · You: old · f6 mute\n────\n? for shortcuts";
        let result = serde_json::json!({"pane_id":"p","text":text,"working":false});
        let unknown = parse_check(Ok(serde_json::json!({"result":result})))
            .unwrap()
            .unwrap();
        assert_eq!(unknown.live, AgyLive::Unknown);
        assert!(!unknown.speaking);
        assert!(unknown.user_caption.is_none());
        let inactive = Snapshot::parse(text, AgyLive::Inactive);
        assert!(!inactive.speaking);
        assert!(inactive.user_caption.is_none());
        assert!(inactive.agent_caption.is_none());
    }

    #[test]
    fn bottom_live_row_supersedes_old_stop_and_skips_draft() {
        let row = Snapshot::parse(
            "🎤 Stopped voice chat · 00:01\nAnswer\n\n────────\n> draft\n────────",
            AgyLive::Live(
                "Live 00:14 · speaking · You: hello there · f6 mute · esc hang up".into(),
            ),
        );
        assert!(row.speaking && !row.stopped);
        assert_eq!(row.user_caption.as_deref(), Some("hello there"));
        assert_eq!(row.agent_caption.as_deref(), Some("Answer"));
        let row = Snapshot::parse(
            "● Live 00:14 · listening · f6 mute · esc hang up\nStopped voice chat · 00:15",
            AgyLive::Inactive,
        );
        assert!(row.stopped);
        assert_eq!(row.user_caption, None);
        assert_eq!(
            Snapshot::parse(
                "> this is a draft\n──────\n? for shortcuts",
                AgyLive::Unknown
            ),
            Snapshot::default()
        );
        // Before the live row, agy's banner is not a caption.
        let banner = Snapshot::parse(
            "      ▄▀▀▄        Antigravity CLI 1.6.0\n> /voice\n────\n>\n────\n? for shortcuts",
            AgyLive::Inactive,
        );
        assert_eq!(banner.agent_caption, None);
        assert_eq!(banner.live, AgyLive::Inactive);
        assert!(!banner.stopped);
    }

    /// agy 1.6.0 on r2, 2026-12-17: the user's spoken turn is bold blue, the
    /// call notices grey, and the talker's reply unstyled.
    #[test]
    fn agent_caption_is_the_talkers_newest_unstyled_lines_in_this_call() {
        let blue = "\u{1b}[0m\u{1b}[1m\u{1b}[38;5;4m";
        let grey = "\u{1b}[0m\u{1b}[38;5;7m";
        let reset = "\u{1b}[0m";
        let rule = "\u{1b}[0m\u{1b}[38;5;8m────────────\u{1b}[0m";
        let live =
            "\u{1b}[0m\u{1b}[38;5;12m  ● Live 00:41 · listening · f6 mute · esc hang up\u{1b}[0m";
        let started = format!("{blue}> /voice{reset}\n{blue}  ⎿  🎤 {grey}Started voice chat · 7:33PM{reset}\n{grey}     Talk to the agent; typed prompts still work.{reset}");
        let user = format!("{blue}> could you tell me what 7 * 6 is and then list{reset}\n{blue}  three colors of the{reset}");
        let screen = |body: &str| {
            format!("Old answer\n{started}\n{body}\n{rule}\n\u{1b}[38;5;12m>\u{1b}[0m\n{rule}\n{live}\n{rule}\n? for shortcuts")
        };

        let parse = |s: &str| {
            Snapshot::parse(
                s,
                AgyLive::Live("Live 00:41 · listening · f6 mute · esc hang up".into()),
            )
        };
        // Only notices so far: no caption, not the help line or the old answer.
        assert_eq!(parse(&screen("")).agent_caption, None);
        // The user's turn alone is not the agent speaking.
        assert_eq!(parse(&screen(&user)).agent_caption, None);
        // A wrapped reply is joined.
        let reply = format!(
            "{user}\n  Hey, could you tell me what 7 times 6 is\n  and then list three colors?"
        );
        let row = parse(&screen(&reply));
        assert!(matches!(row.live, AgyLive::Live(_)));
        assert_eq!(
            row.agent_caption.as_deref(),
            Some("Hey, could you tell me what 7 times 6 is and then list three colors?")
        );
        // The newest reply wins over an older one.
        let later = format!("{reply}\n{blue}> thanks{reset}\n  Any time.");
        assert_eq!(
            parse(&screen(&later)).agent_caption.as_deref(),
            Some("Any time.")
        );
    }

    /// The last call's stop notice is still on screen when the next call is
    /// typed; it must not end the new call before agy draws its live row.
    #[test]
    fn a_new_voice_command_supersedes_the_previous_stop_notice() {
        let old = "  ⎿  🎤 Stopped voice chat · 00:40: the microphone stopped";
        let after = |rows: &[&str]| {
            let mut text = vec!["> /voice", old];
            text.extend_from_slice(rows);
            text.extend_from_slice(&["────", ">", "────", "? for shortcuts"]);
            Snapshot::parse(&text.join("\n"), AgyLive::Inactive)
        };
        assert!(after(&[]).stopped);
        assert!(!after(&["> /voice"]).stopped);
        assert!(!after(&["> /voice", "  ⎿  🎤 Started voice chat · 7:36PM"]).stopped);
        assert!(
            after(&[
                "> /voice",
                "  ⎿  🎤 Started voice chat · 7:36PM",
                "> /voice",
                "  ⎿  🎤 Stopped voice chat · 00:05"
            ])
            .stopped
        );
    }

    #[test]
    fn sgr_tracking_follows_resets_and_palette_colors() {
        let line = StyledLine::parse("\u{1b}[1;38;5;4m> hi\u{1b}[0m");
        assert_eq!(line.plain, "> hi");
        assert_eq!(line.lead_color.as_deref(), Some("38;5;4"));
        let line = StyledLine::parse("\u{1b}[38;5;4m\u{1b}[0m  plain words");
        assert_eq!(line.lead_color, None);
        assert_eq!(
            StyledLine::parse("\u{1b}[31mred").lead_color.as_deref(),
            Some("31")
        );
        assert_eq!(
            StyledLine::parse("\u{1b}[38;2;1;2;3mrgb")
                .lead_color
                .as_deref(),
            Some("38;2;1;2;3")
        );
    }
}
