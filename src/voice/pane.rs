//! The host is a local JSON API client. It never interacts with a PTY directly.
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use crate::api::client::{ApiClient, ConnectionTarget};
use crate::api::schema::{
    AgentPromptParams, AgentReadParams, AgentTarget, Method, PaneProcessInfoParams,
    PaneSendKeysParams, ReadFormat, ReadSource, Request,
};
use serde_json::Value;

pub(super) trait Pane: Send + Sync + 'static {
    fn shell_pid(&self) -> Option<u32>;
    fn prompt(&self, text: &str) -> io::Result<()>;
    fn toggle_mute(&self) -> io::Result<()>;
    fn snapshot(&self) -> io::Result<Snapshot>;
}

pub(super) struct LocalPane {
    client: ApiClient,
    id: String,
}

impl LocalPane {
    pub fn new(id: String, socket: Option<PathBuf>) -> Self {
        let client = socket.map_or_else(ApiClient::local, |path| {
            ApiClient::for_target(ConnectionTarget::SocketPath(path))
        });
        Self { client, id }
    }

    fn request(&self, method: Method, timeout: Duration) -> io::Result<Value> {
        let request = Request {
            id: "voice-call-host".into(),
            method,
        };
        let mut response = self
            .client
            .request_value_bounded(&request, 1024 * 1024, timeout, None)
            .map_err(io::Error::other)?;
        if let Some(error) = response.get("error") {
            return Err(io::Error::other(
                error["code"].as_str().unwrap_or("api_error").to_owned(),
            ));
        }
        response
            .get_mut("result")
            .map(Value::take)
            .ok_or_else(|| io::Error::other("missing API result"))
    }
}

impl Pane for LocalPane {
    fn shell_pid(&self) -> Option<u32> {
        let result = self
            .request(
                Method::PaneProcessInfo(PaneProcessInfoParams {
                    pane_id: Some(self.id.clone()),
                }),
                Duration::from_millis(500),
            )
            .ok()?;
        u32::try_from(result["process_info"]["shell_pid"].as_u64()?)
            .ok()
            .filter(|id| *id > 1)
    }

    fn prompt(&self, text: &str) -> io::Result<()> {
        // This method submits Enter itself and fails closed for an unread box
        // or a draft. Never retry a refusal through the unconditional method.
        self.request(
            Method::AgentPromptIntoEmptyBox(AgentPromptParams {
                target: self.id.clone(),
                text: text.to_owned(),
                wait: None,
                input_source: None,
                guest_prompt: None,
                resize_settling: None,
            }),
            // Startup can span a resize retry and delayed Enter. Leave the
            // server's four-second stop budget room for the leg drain.
            if text == "/voice live" {
                Duration::from_secs(2)
            } else {
                Duration::from_millis(750)
            },
        )?;
        Ok(())
    }

    fn toggle_mute(&self) -> io::Result<()> {
        self.request(
            Method::PaneSendKeys(PaneSendKeysParams {
                pane_id: self.id.clone(),
                keys: vec!["F6".into()],
                input_source: None,
            }),
            Duration::from_millis(400),
        )?;
        Ok(())
    }

    fn snapshot(&self) -> io::Result<Snapshot> {
        let screen = self.request(
            Method::AgentRead(AgentReadParams {
                target: self.id.clone(),
                source: ReadSource::Detection,
                lines: Some(32),
                // Styles tell the talker's words (unstyled) from the user's
                // turn (blue) and agy's own notices (grey).
                format: ReadFormat::Ansi,
                strip_ansi: false,
            }),
            Duration::from_millis(220),
        )?;
        let mut snapshot = Snapshot::parse(
            screen["read"]["text"]
                .as_str()
                .ok_or_else(|| io::Error::other("missing pane read"))?,
        );
        snapshot.working = self
            .request(
                Method::AgentGet(AgentTarget {
                    target: self.id.clone(),
                }),
                Duration::from_millis(220),
            )
            .is_ok_and(|result| result["agent"]["agent_status"] == "working");
        Ok(snapshot)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Snapshot {
    pub live: bool,
    pub stopped: bool,
    pub working: bool,
    pub speaking: bool,
    pub user_caption: Option<String>,
    pub agent_caption: Option<String>,
}

impl Snapshot {
    fn parse(text: &str) -> Self {
        let mut snapshot = Self::default();
        let styled: Vec<StyledLine> = text.lines().map(StyledLine::parse).collect();
        let lines: Vec<&str> = styled.iter().map(|line| line.plain.trim()).collect();
        // Newest first. A previous call's stop notice stays on screen above a
        // new `/voice` and its "Started voice chat", which supersede it.
        for line in lines.iter().rev().filter(|line| !line.is_empty()).take(12) {
            if line.starts_with("● Live ") {
                snapshot.live = true;
                for part in line.split('·').map(str::trim) {
                    if part == "speaking" {
                        snapshot.speaking = true;
                    } else if let Some(caption) = part
                        .strip_prefix("You:")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        snapshot.user_caption = Some(caption.to_owned());
                    }
                }
                break;
            }
            if line
                .trim_start_matches(['⎿', '🎤', '●', ' '])
                .starts_with("Stopped voice chat")
            {
                snapshot.stopped = true;
                return snapshot;
            }
            if line.starts_with("> /voice") || line.contains("Started voice chat") {
                break;
            }
        }
        // Captions only once the call is live: before that the screen holds
        // whatever preceded it (agy's banner, an earlier answer).
        if !snapshot.live {
            return snapshot;
        }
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
    fn bottom_live_row_supersedes_old_stop_and_skips_draft() {
        let row = Snapshot::parse("🎤 Stopped voice chat · 00:01\nAnswer\n\n────────\n> draft\n────────\n ● Live 00:14 · speaking · You: hello there · f6 mute · esc hang up");
        assert!(row.live && row.speaking && !row.stopped);
        assert_eq!(row.user_caption.as_deref(), Some("hello there"));
        assert_eq!(row.agent_caption.as_deref(), Some("Answer"));
        let row = Snapshot::parse(
            "● Live 00:14 · listening · f6 mute · esc hang up\nStopped voice chat · 00:15",
        );
        assert!(row.stopped);
        assert_eq!(row.user_caption, None);
        assert_eq!(
            Snapshot::parse("> this is a draft\n──────\n? for shortcuts"),
            Snapshot::default()
        );
        // Before the live row, agy's banner is not a caption.
        let banner = Snapshot::parse(
            "      ▄▀▀▄        Antigravity CLI 1.6.0\n> /voice\n────\n>\n────\n? for shortcuts",
        );
        assert_eq!(banner.agent_caption, None);
        assert!(!banner.live && !banner.stopped);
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

        // Only notices so far: no caption, not the help line or the old answer.
        assert_eq!(Snapshot::parse(&screen("")).agent_caption, None);
        // The user's turn alone is not the agent speaking.
        assert_eq!(Snapshot::parse(&screen(&user)).agent_caption, None);
        // A wrapped reply is joined.
        let reply = format!(
            "{user}\n  Hey, could you tell me what 7 times 6 is\n  and then list three colors?"
        );
        let row = Snapshot::parse(&screen(&reply));
        assert!(row.live);
        assert_eq!(
            row.agent_caption.as_deref(),
            Some("Hey, could you tell me what 7 times 6 is and then list three colors?")
        );
        // The newest reply wins over an older one.
        let later = format!("{reply}\n{blue}> thanks{reset}\n  Any time.");
        assert_eq!(
            Snapshot::parse(&screen(&later)).agent_caption.as_deref(),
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
            Snapshot::parse(&text.join("\n"))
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
