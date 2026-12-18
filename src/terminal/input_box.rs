//! Reads an agent's input box from a screen snapshot, for
//! `agent.prompt_into_empty_box`: a prompt submits whatever already sits in the
//! box together with its own text.
//!
//! Claude Code, Codex and Antigravity (agy) draw the box the same way (checked
//! live with Claude Code 2.1.349, Codex 0.177.1 and agy 1.5.32): a pure rule of
//! `─` from the first column, a line that starts in the first column with the
//! agent's prompt glyph, the draft's further lines indented, and a closing rule
//! from the first column. An empty box shows a hint drawn faint or in palette
//! grey 8; typed text is never drawn that way. While the box has the agent's
//! focus, all three show the cursor in it: in an empty box, right after the
//! glyph and its space. Viewers and panels that take keys hide the cursor or
//! move it, so an empty box counts only with the cursor there. Codex may
//! animate that space with a sparkle, which is not typed text. agy prints each
//! past user prompt in the transcript under a 60-column `─` rule as `> <text>`,
//! so for agy the live box is the bottom-most rule+glyph pair on screen; agy
//! also lists the background tasks and subagents still running in a tray
//! between rules directly below the box, one `●` row each (the tray takes no
//! keys).

use std::time::Duration;

use crate::detect::Agent;

/// Kinds whose input box herdr reads. Any other kind is refused unread.
pub(crate) const INPUT_BOX_AGENTS: [Agent; 3] = [Agent::Claude, Agent::Codex, Agent::Antigravity];
/// The longest `agent.prompt_into_empty_box` may wait for a pane to redraw
/// its input box after an actual PTY resize or redraw nudge: agy's wait. On
/// `SIGWINCH` agy wipes its live region at once, clears the screen ~150ms
/// later and only then redraws its whole conversation: up to 1.9s on agy
/// 1.6.0 (390 full redraws in fleet logs, p99 1.75s).
pub(crate) const INPUT_BOX_RESIZE_SETTLE: Duration = Duration::from_secs(3);
/// The wait for kinds that redraw at once on `SIGWINCH` (Claude, Codex), and
/// for any kind on a screen a shrink cuts lines off. Waiting longer would only
/// let unrelated output pass for their redraw.
pub(crate) const INPUT_BOX_FAST_REDRAW_SETTLE: Duration = Duration::from_millis(500);

/// How long `agent.prompt_into_empty_box` may wait for `agent` to redraw its
/// input box after an actual PTY resize or redraw nudge. agy's long wait is for
/// a redraw it has begun, and only on a screen a shrink rewraps: where a shrink
/// cuts lines off, unrelated output during it could pass for that redraw.
pub(crate) fn input_box_resize_settle(agent: Agent, shrink_reflows: bool) -> Duration {
    if agent == Agent::Antigravity && shrink_reflows {
        INPUT_BOX_RESIZE_SETTLE
    } else {
        INPUT_BOX_FAST_REDRAW_SETTLE
    }
}
/// Polling cadence while `agent.prompt_into_empty_box` waits for a recently
/// resized pane to finish redrawing its input box.
pub(crate) const INPUT_BOX_RESIZE_POLL: Duration = Duration::from_millis(40);
/// A child that has drawn nothing this long after a resize did not see it (a
/// size change that cancelled out before reaching the PTY): agy answers
/// `SIGWINCH` within milliseconds.
pub(crate) const INPUT_BOX_RESIZE_OUTPUT_GRACE: Duration = Duration::from_millis(500);
/// Kinds that redraw their whole screen, input box included, when herdr nudges
/// the PTY size, so a box herdr cannot find may be stale rather than gone:
/// left blank or offset by a live handoff, or by a resize the child never saw.
pub(crate) const INPUT_BOX_REDRAW_NUDGE_AGENTS: [Agent; 1] = [Agent::Antigravity];
/// The least time between two redraw nudges of one pane: a box still missing
/// after one is a real dialog, and agy's full redraw costs it up to ~2s.
pub(crate) const INPUT_BOX_REDRAW_NUDGE_COOLDOWN: Duration = Duration::from_secs(30);

/// A pure rule shorter than this is not taken for the box's edge.
const MIN_RULE_CELLS: usize = 4;
/// Any leading `─` run of at least this many cells counts as a horizontal
/// divider (such as `─── Commands ───`) when scanning for the box's end or
/// rejecting dividers below it.
const MIN_DIVIDER_CELLS: usize = 3;
/// Non-blank lines allowed below the box: its footer and status lines. More
/// is a panel or menu drawn under the box, which may take keys meant for it.
const MAX_LINES_BELOW: usize = 6;
/// Where an empty, focused box holds the cursor: after the glyph and a space.
const EMPTY_BOX_CURSOR_COLUMN: u16 = 2;
/// What Codex may draw in place of the space after its glyph.
const CODEX_SPARKLES: [char; 8] = ['⠁', '⠂', '⠄', '⠈', '⠐', '⠠', '⡀', '⢀'];
/// Rows allowed in agy's task tray, between the box and its footer.
const MAX_TRAY_ROWS: usize = 6;

/// One screen cell: its first character (a space when blank) and whether it is
/// drawn as a hint (faint, or palette grey 8) rather than typed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InputBoxCell {
    pub(crate) ch: char,
    pub(crate) hint: bool,
}

/// The terminal's cursor, in the same rows as [`InputBoxFrame::lines`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InputBoxCursor {
    pub(crate) x: u16,
    pub(crate) y: u16,
    pub(crate) visible: bool,
}

/// The rows of a pane's physical screen, top to bottom, one entry per cell
/// (the second half of a wide character is left out), and its cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InputBoxFrame {
    pub(crate) lines: Vec<Vec<InputBoxCell>>,
    #[cfg(herdr_voice)]
    pub(crate) live_tray: AgyLive,
    pub(crate) cursor: Option<InputBoxCursor>,
    /// False while the agent was mid-redraw (synchronized output) or new
    /// output arrived during the read.
    pub(crate) frame_stable: bool,
}

/// Only the current physical tray can supply a live row. Keep the row for
/// the host's speaking state and user caption, never search history for it.
#[cfg(herdr_voice)]
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgyLive {
    Live(String),
    Inactive,
    #[default]
    Unknown,
}

#[cfg(herdr_voice)]
impl InputBoxFrame {
    pub(crate) fn agy_live(&self) -> AgyLive {
        // The caller may have detected a resize or racing output since capture.
        if self.frame_stable {
            self.live_tray.clone()
        } else {
            AgyLive::Unknown
        }
    }

    /// Called under the terminal lock. Only read full graphemes for the
    /// physical live row selected by the same frame's box and tray bounds.
    pub(crate) fn read_agy_live(&self, full_row: impl FnOnce(usize) -> Option<String>) -> AgyLive {
        if !self.frame_stable {
            return AgyLive::Unknown;
        }
        let Some(bounds) = box_bounds(Agent::Antigravity, '>', &self.lines) else {
            return AgyLive::Unknown;
        };
        // During a resize the box may be drawn before its tray or footer.
        // An unclosed or unfamiliar panel is not evidence of an idle call.
        let text = |line: &[InputBoxCell]| line.iter().map(|cell| cell.ch).collect::<String>();
        let Some(footer) = self.lines.get(bounds.footer).map(|line| text(line)) else {
            return AgyLive::Unknown;
        };
        let footer = footer.trim_start();
        if !footer.starts_with("? for shortcuts") && !footer.starts_with("esc to cancel") {
            return AgyLive::Unknown;
        }
        if box_rule_len(&self.lines[bounds.footer - 1]) != box_rule_len(&self.lines[bounds.bottom])
        {
            return AgyLive::Unknown;
        }
        for index in bounds.bottom + 1..bounds.footer {
            if text(&self.lines[index])
                .trim()
                .strip_prefix("● ")
                .is_some_and(is_live_voice_row)
            {
                let Some(row) = full_row(index) else {
                    return AgyLive::Unknown;
                };
                return match row.trim().strip_prefix("● ") {
                    Some(item) if is_live_voice_row(item) => AgyLive::Live(item.to_owned()),
                    _ => AgyLive::Unknown,
                };
            }
        }
        AgyLive::Inactive
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputBoxReading {
    /// The box is on screen whole, holds nothing but its hint, and has the
    /// cursor.
    Empty,
    /// The box holds typed text.
    HasText,
    /// No single, whole, bottom-most box is on screen (a dialog, a box taller
    /// than the screen, a panel under the box, two boxes), or an empty one
    /// does not have the cursor.
    NotFound,
    /// herdr does not know this kind's box.
    Unsupported,
}

pub(crate) fn input_box_glyph(agent: Agent) -> Option<char> {
    match agent {
        Agent::Claude => Some('❯'),
        Agent::Codex => Some('›'),
        Agent::Antigravity => Some('>'),
        _ => None,
    }
}

/// Reads the input box on screen. For Claude Code and Codex only one box may be
/// drawn; for agy, past user prompts in scrollback also open with a `─` rule
/// followed by `> <text>`, so the live box is the bottom-most match. Either
/// way, there may be no more than a footer (or agy's task tray plus footer)
/// below it and no further rules: anything else could be an old box left on
/// screen while the live one is hidden or drawn differently, so it is not read.
/// An empty box must also hold the cursor, the agent's own sign that keys go to
/// it; typed text in the box is a draft wherever the cursor is.
pub(crate) fn read_input_box(
    agent: Agent,
    lines: &[Vec<InputBoxCell>],
    cursor: Option<InputBoxCursor>,
) -> InputBoxReading {
    let Some(glyph) = input_box_glyph(agent) else {
        return InputBoxReading::Unsupported;
    };
    let Some(BoxBounds { top, bottom, .. }) = box_bounds(agent, glyph, lines) else {
        return InputBoxReading::NotFound;
    };
    let typed = lines[top + 1..bottom]
        .iter()
        .enumerate()
        // The glyph line's first two cells are the glyph and its separator.
        .flat_map(|(index, line)| line.iter().skip(if index == 0 { 2 } else { 0 }))
        .any(|cell| !cell.hint && !cell.ch.is_whitespace());
    let focused = cursor.is_some_and(|cursor| {
        cursor.visible && usize::from(cursor.y) == top + 1 && cursor.x == EMPTY_BOX_CURSOR_COLUMN
    });
    if typed {
        InputBoxReading::HasText
    } else if focused {
        InputBoxReading::Empty
    } else {
        InputBoxReading::NotFound
    }
}

struct BoxBounds {
    top: usize,
    bottom: usize,
    #[cfg(herdr_voice)]
    footer: usize,
}

fn box_bounds(agent: Agent, glyph: char, lines: &[Vec<InputBoxCell>]) -> Option<BoxBounds> {
    let mut tops = (0..lines.len().saturating_sub(1))
        .filter(|&row| is_box_rule(&lines[row]) && opens_box(&lines[row + 1], agent, glyph));
    let top = match agent {
        Agent::Antigravity => tops.next_back(),
        _ => match (tops.next(), tops.next()) {
            (Some(top), None) => Some(top),
            _ => None,
        },
    }?;
    let top_len = box_rule_len(&lines[top])?;
    // Draft lines are indented, so the first horizontal divider from the first
    // column after the glyph line ends the box; it must itself be a pure box
    // rule (so a faint labeled divider inside a menu cannot be skipped to match
    // a later rule). A box whose bottom is off screen cannot be read.
    let bottom = (top + 2..lines.len()).find(|&row| is_rule(&lines[row]))?;
    let bottom_len = box_rule_len(&lines[bottom])?;
    // agy draws a live box with equal-width top and bottom rules and indents
    // every wrapped/continuation line inside the box. Rejecting mismatched rule
    // widths or column-0 continuation text prevents a past user turn plus
    // assistant output above a stray rule from masquerading as a typed draft.
    if agent == Agent::Antigravity
        && (top_len != bottom_len
            || lines[top + 2..bottom]
                .iter()
                .any(|line| line.first().is_some_and(|cell| !cell.ch.is_whitespace())))
    {
        return None;
    }
    // A footer has no rule: one below the box edges another box or a dialog,
    // and the box above it may be an old one. agy's task tray is the one
    // panel allowed, closed by its own rule.
    let footer_after = match agent {
        Agent::Antigravity => agy_tray_end(lines, bottom).unwrap_or(bottom),
        _ => bottom,
    };
    let below = &lines[footer_after + 1..];
    if below.iter().any(|line| is_rule(line))
        || below
            .iter()
            .filter(|line| line.iter().any(|cell| !cell.ch.is_whitespace()))
            .count()
            > MAX_LINES_BELOW
    {
        return None;
    }
    Some(BoxBounds {
        top,
        bottom,
        #[cfg(herdr_voice)]
        footer: footer_after + 1,
    })
}

/// Any horizontal divider starting in column 0, including labeled dividers
/// such as `─── Conversation compacted ───` or `─── Commands ───`. Used when
/// finding the first divider after the glyph line and checking that no divider
/// or panel appears below the box.
fn is_rule(line: &[InputBoxCell]) -> bool {
    line.iter().take_while(|cell| cell.ch == '─').count() >= MIN_DIVIDER_CELLS
}

/// Length of a pure horizontal rule of `─` from column 0 with only trailing
/// whitespace. Box borders and agy's task-tray border are always pure rules,
/// whereas transcript section banners like `─── Conversation compacted ───`
/// carry text.
fn box_rule_len(line: &[InputBoxCell]) -> Option<usize> {
    let count = line.iter().take_while(|cell| cell.ch == '─').count();
    (count >= MIN_RULE_CELLS && line[count..].iter().all(|cell| cell.ch.is_whitespace()))
        .then_some(count)
}

fn is_box_rule(line: &[InputBoxCell]) -> bool {
    box_rule_len(line).is_some()
}

/// agy's tray of running background tasks and subagents: rows of
/// `  ● [07:44:58] <command>` or `  ● Agent(<name>) …` directly below the
/// box's closing rule, then a rule of its own. A live voice call (agy 1.6.0
/// `/voice live`) draws its status row, `  ● Live 00:14 · listening · …`, in
/// the same place; typed prompts still reach the box during the call. Returns that rule's row. Any
/// other row before the rule, or more than [`MAX_TRAY_ROWS`] rows, is no
/// tray.
fn agy_tray_end(lines: &[Vec<InputBoxCell>], box_bottom: usize) -> Option<usize> {
    let rows = lines[box_bottom + 1..]
        .iter()
        .take_while(|line| is_tray_row(line))
        .count();
    let end = box_bottom + 1 + rows;
    ((1..=MAX_TRAY_ROWS).contains(&rows) && lines.get(end).is_some_and(|line| is_box_rule(line)))
        .then_some(end)
}

fn is_tray_row(line: &[InputBoxCell]) -> bool {
    let row: String = line
        .iter()
        .skip_while(|cell| cell.ch == ' ')
        .map(|cell| cell.ch)
        .collect();
    let Some(item) = row.strip_prefix("● ") else {
        return false;
    };
    // A task: its start time, `[hh:mm:ss]`, then its command.
    let task = item.as_bytes().get(..11).is_some_and(|time| {
        time.iter().enumerate().all(|(index, &byte)| match index {
            0 => byte == b'[',
            3 | 6 => byte == b':',
            9 => byte == b']',
            10 => byte == b' ',
            _ => byte.is_ascii_digit(),
        })
    });
    task || item.starts_with("Agent(") || is_live_voice_row(item)
}

/// agy's live voice status: `Live <mm:ss> · <state> · … · esc hang up`. The
/// timer may grow to `h:mm:ss`; the rest varies (mute, a caption).
fn is_live_voice_row(item: &str) -> bool {
    let Some((timer, tail)) = item
        .strip_prefix("Live ")
        .and_then(|rest| rest.split_once(" · "))
    else {
        return false;
    };
    let digits = |field: &str| !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit());
    let fields: Vec<&str> = timer.split(':').collect();
    let clock = match fields.as_slice() {
        [minutes, seconds] => {
            minutes.len() == 2 && digits(minutes) && seconds.len() == 2 && digits(seconds)
        }
        [hours, minutes, seconds] => {
            digits(hours)
                && minutes.len() == 2
                && digits(minutes)
                && seconds.len() == 2
                && digits(seconds)
        }
        _ => false,
    };
    clock && !tail.trim().is_empty()
}

fn opens_box(line: &[InputBoxCell], agent: Agent, glyph: char) -> bool {
    line.first().is_some_and(|cell| cell.ch == glyph)
        && line.get(1).is_none_or(|cell| {
            cell.ch.is_whitespace() || (agent == Agent::Codex && CODEX_SPARKLES.contains(&cell.ch))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line from text where `{…}` marks hint cells.
    fn line(text: &str) -> Vec<InputBoxCell> {
        let mut hint = false;
        let mut cells = Vec::new();
        for ch in text.chars() {
            match ch {
                '{' => hint = true,
                '}' => hint = false,
                ch => cells.push(InputBoxCell { ch, hint }),
            }
        }
        cells
    }

    fn screen(text: &str) -> Vec<Vec<InputBoxCell>> {
        text.lines().map(line).collect()
    }

    const RULE: &str = "──────────";

    /// Where a focused, empty box holds the cursor: after the glyph of the
    /// last box on screen.
    fn focused(agent: Agent, lines: &[Vec<InputBoxCell>]) -> Option<InputBoxCursor> {
        let glyph = input_box_glyph(agent)?;
        let row = (1..lines.len())
            .rev()
            .find(|&row| is_box_rule(&lines[row - 1]) && opens_box(&lines[row], agent, glyph))?;
        Some(InputBoxCursor {
            x: EMPTY_BOX_CURSOR_COLUMN,
            y: u16::try_from(row).unwrap(),
            visible: true,
        })
    }

    /// Reads the screen as an agent with its box focused would show it.
    fn read(agent: Agent, lines: &[Vec<InputBoxCell>]) -> InputBoxReading {
        read_input_box(agent, lines, focused(agent, lines))
    }

    fn boxed(body: &[&str]) -> Vec<Vec<InputBoxCell>> {
        let mut text = vec!["output above", RULE];
        text.extend_from_slice(body);
        text.extend_from_slice(&[RULE, "  footer"]);
        screen(&text.join("\n"))
    }

    #[test]
    fn a_bare_glyph_or_a_hint_is_an_empty_box() {
        for body in ["❯\u{a0}", "❯", "❯ {Try \"refactor <filepath>\"}"] {
            assert_eq!(
                read(Agent::Claude, &boxed(&[body])),
                InputBoxReading::Empty,
                "{body}"
            );
        }
        assert_eq!(
            read(Agent::Antigravity, &boxed(&["> {Auto mode: edits}"])),
            InputBoxReading::Empty
        );
        assert_eq!(
            read(Agent::Codex, &boxed(&["› {Ask Codex to do anything}"])),
            InputBoxReading::Empty
        );
    }

    /// Codex may animate the space after `›` with a sparkle (herdr's Codex
    /// manifest knows the same eight); the sparkle is not typed text.
    #[test]
    fn a_codex_sparkle_after_the_glyph_is_not_text() {
        for sparkle in CODEX_SPARKLES {
            assert_eq!(
                read(Agent::Codex, &boxed(&[&format!("›{sparkle}")])),
                InputBoxReading::Empty,
                "{sparkle}"
            );
            assert_eq!(
                read(
                    Agent::Codex,
                    &boxed(&[&format!("›{sparkle}{{Ask Codex to do anything}}")])
                ),
                InputBoxReading::Empty,
                "{sparkle}"
            );
            assert_eq!(
                read(Agent::Codex, &boxed(&[&format!("›{sparkle}unsent draft")])),
                InputBoxReading::HasText,
                "{sparkle}"
            );
        }
        // Another braille cell, or a sparkle after another agent's glyph,
        // opens no box.
        for (agent, body) in [(Agent::Codex, "›⠋"), (Agent::Claude, "❯⠁")] {
            assert_eq!(
                read(agent, &boxed(&[body])),
                InputBoxReading::NotFound,
                "{body}"
            );
        }
    }

    #[test]
    fn an_empty_box_counts_only_with_the_cursor_in_it() {
        let lines = boxed(&["❯ {Try \"refactor <filepath>\"}"]);
        let at = focused(Agent::Claude, &lines).unwrap();
        assert_eq!(
            read_input_box(Agent::Claude, &lines, Some(at)),
            InputBoxReading::Empty
        );
        // A viewer or panel that takes keys hides the cursor or moves it.
        for cursor in [
            None,
            Some(InputBoxCursor {
                visible: false,
                ..at
            }),
            Some(InputBoxCursor { y: at.y + 2, ..at }),
            Some(InputBoxCursor { y: at.y - 2, ..at }),
            Some(InputBoxCursor { x: 0, ..at }),
            Some(InputBoxCursor { x: 9, ..at }),
        ] {
            assert_eq!(
                read_input_box(Agent::Claude, &lines, cursor),
                InputBoxReading::NotFound,
                "{cursor:?}"
            );
        }
        // Typed text is a draft wherever the cursor is.
        let lines = boxed(&["❯ half typed"]);
        assert_eq!(
            read_input_box(Agent::Claude, &lines, None),
            InputBoxReading::HasText
        );
    }

    #[test]
    fn typed_text_on_any_line_of_the_box_is_a_draft() {
        assert_eq!(
            read(Agent::Codex, &boxed(&["› hello"])),
            InputBoxReading::HasText
        );
        assert_eq!(
            read(Agent::Antigravity, &boxed(&[">", "   more words"])),
            InputBoxReading::HasText
        );
        // Typed text followed by a hint is still typed text.
        assert_eq!(
            read(Agent::Claude, &boxed(&["❯ half typed{ suggestion}"])),
            InputBoxReading::HasText
        );
    }

    #[test]
    fn indented_draft_lines_that_look_like_the_box_stay_inside_it() {
        // An indented rule is draft text, not the box's bottom; the real
        // bottom follows, so a draft whose last line is a rule is still read.
        assert_eq!(
            read(Agent::Claude, &boxed(&["❯", &format!("  {RULE}")])),
            InputBoxReading::HasText
        );
        assert_eq!(
            read(Agent::Codex, &boxed(&["› draft", "  › quoted"])),
            InputBoxReading::HasText
        );
    }

    #[test]
    fn two_boxes_on_screen_are_not_read() {
        // An old box left on screen could stand in for a live one that is
        // hidden or drawn in a way this reader does not know.
        let mut lines = boxed(&["❯ {hint}"]);
        lines.extend(boxed(&["❯ {hint}"]));
        assert_eq!(read(Agent::Claude, &lines), InputBoxReading::NotFound);
        let mut lines = boxed(&["❯ {hint}"]);
        lines.extend(screen(&format!("{RULE}\n❯✻ redrawn differently\n{RULE}")));
        assert_eq!(read(Agent::Claude, &lines), InputBoxReading::NotFound);
    }

    #[test]
    fn the_box_must_be_at_the_bottom_under_at_most_a_footer() {
        let with_below = |below: usize, blank: usize| {
            let mut text = vec![
                "output above".to_string(),
                RULE.to_string(),
                "> ".to_string(),
                RULE.to_string(),
            ];
            text.extend((0..below).map(|n| format!("  line {n}")));
            text.extend((0..blank).map(|_| String::new()));
            screen(&text.join("\n"))
        };
        assert_eq!(
            read(Agent::Antigravity, &with_below(MAX_LINES_BELOW, 10)),
            InputBoxReading::Empty
        );
        // agy's help panel opens under an empty box and takes keys.
        assert_eq!(
            read(Agent::Antigravity, &with_below(MAX_LINES_BELOW + 1, 0)),
            InputBoxReading::NotFound
        );
    }

    #[test]
    fn no_whole_box_is_not_found() {
        // A dialog's option line is not preceded by a rule.
        assert_eq!(
            read(
                Agent::Antigravity,
                &screen("Do you trust this folder?\n> Yes, I trust this folder\n  No, exit")
            ),
            InputBoxReading::NotFound
        );
        // The bottom of the box is off screen.
        assert_eq!(
            read(
                Agent::Claude,
                &screen(&format!("{RULE}\n❯ \n  still typing"))
            ),
            InputBoxReading::NotFound
        );
        // Another agent's glyph is not this agent's box.
        assert_eq!(
            read(Agent::Claude, &boxed(&["› hello"])),
            InputBoxReading::NotFound
        );
        // The glyph must stand alone at the start of the line.
        assert_eq!(
            read(Agent::Antigravity, &boxed(&[">>"])),
            InputBoxReading::NotFound
        );
        assert_eq!(read(Agent::Claude, &[]), InputBoxReading::NotFound);
    }

    #[test]
    fn a_rule_must_start_in_the_first_column() {
        let lines = screen(&format!(" {RULE}\n❯ \n{RULE}"));
        assert_eq!(read(Agent::Claude, &lines), InputBoxReading::NotFound);
        let short = screen("───\n❯ \n───");
        assert_eq!(read(Agent::Claude, &short), InputBoxReading::NotFound);
    }

    /// agy's idle screens with background work left running, from
    /// `detect::manifest` tests (agy 1.5.23 and later), with `BOX` for the box's
    /// glyph line.
    const AGY_TRAY_SCREENS: [&str; 4] = [
        // Narrow pane: the tray row is cut short.
        "Waiting for completion.\n\n────────────────────────────────────────────────────\nBOX\n────────────────────────────────────────────────────\n  ● [07:44:58] ssh -o ConnectTimeout=8 -o... running\n────────────────────────────────────────────────────\n? for shortcuts                 Gemini 4 Neon · high",
        // Wide pane: the count is in the footer and there is no tray.
        "────────────────────────────────────────────────────\nBOX\n────────────────────────────────────────────────────\n? for shortcuts        Gemini 4 Neon · high · 1 task(s) · /tasks",
        // w1D on r2, 2026-12-02: a turn left `http.server` running.
        "      • Not verified: Real speakers and real touch hardware.\n\n\n────────────────────────────────────────────────────\nBOX\n────────────────────────────────────────────────────\n  ● [15:44:37] python3 -m http.server 3070 --bind 100.94.170.15 --directory game running\n────────────────────────────────────────────────────\n? for shortcuts                                    auto · Gemini 4 Neon · medium · 1 task(s) · /tasks",
        // 44 columns, a subagent still running.
        "  STARTED\n\n────────────────────────────────────────────\nBOX\n────────────────────────────────────────────\n  ● Agent(self: Background Sleeper)  . · 10s\n────────────────────────────────────────────\n? for shortcuts   auto · Gemini 4 Neon · low",
    ];

    #[test]
    fn agys_task_tray_is_not_a_draft() {
        for fixture in AGY_TRAY_SCREENS {
            for (glyph_line, expected) in [
                (">", InputBoxReading::Empty),
                ("> ", InputBoxReading::Empty),
                (
                    "> {Auto mode: edits & safe commands auto-...}",
                    InputBoxReading::Empty,
                ),
                ("> fix the build", InputBoxReading::HasText),
            ] {
                let lines = screen(&fixture.replace("BOX", glyph_line));
                assert_eq!(
                    read(Agent::Antigravity, &lines),
                    expected,
                    "{glyph_line:?} over {fixture:?}"
                );
            }
        }
    }

    #[cfg(herdr_voice)]
    #[test]
    fn voice_state_requires_the_current_complete_stable_box_and_tray() {
        let observe = |frame: &InputBoxFrame| {
            frame.read_agy_live(|index| {
                Some(frame.lines[index].iter().map(|cell| cell.ch).collect())
            })
        };
        let live = "  ● Live 00:03 · speaking · esc hang up";
        let task = "  ● Agent(Worker) running";
        let mut frame = InputBoxFrame::default();
        assert_eq!(observe(&frame), AgyLive::Unknown);
        frame.lines =
            screen(&[RULE, "> draft", RULE, task, live, RULE, "esc to cancel"].join("\n"));
        assert_eq!(observe(&frame), AgyLive::Unknown);
        frame.frame_stable = true;
        assert_eq!(
            observe(&frame),
            AgyLive::Live("Live 00:03 · speaking · esc hang up".into())
        );
        assert_eq!(frame.read_agy_live(|_| None), AgyLive::Unknown);
        frame.live_tray = observe(&frame);
        frame.frame_stable = false;
        assert_eq!(frame.agy_live(), AgyLive::Unknown);
        frame.frame_stable = true;
        frame.lines = screen(&[live, RULE, "> ", RULE, task, RULE, "? for shortcuts"].join("\n"));
        assert_eq!(observe(&frame), AgyLive::Inactive);
        frame.frame_stable = false;
        assert_eq!(observe(&frame), AgyLive::Unknown);
        frame.frame_stable = true;
        for rows in [
            vec![""],
            vec![live],
            vec![RULE, "> "],
            vec![RULE, "> ", RULE],
            vec![RULE, "> ", RULE, live, "? for shortcuts"],
            vec![RULE, "> ", RULE, "  ● ???", RULE, "? for shortcuts"],
            vec![
                RULE,
                "> ",
                RULE,
                "  ● Live 00:03 ·    ",
                RULE,
                "? for shortcuts",
            ],
            vec![RULE, "> ", RULE, task, "────", "? for shortcuts"],
        ] {
            frame.lines = screen(&rows.join("\n"));
            assert_eq!(observe(&frame), AgyLive::Unknown, "{rows:?}");
        }
    }

    /// agy 1.6.0 during `/voice live` (r2, 2026-12-17): the call's status row
    /// sits between the box and the footer, closed by its own rule.
    #[test]
    fn agys_live_voice_row_is_not_a_draft() {
        let rule = "─".repeat(52);
        for live in [
            "  ● Live 00:01 · listening · f6 mute · esc hang up",
            "  ● Live 00:06 · listening · You: I see your note in the chat and will gladly say · f6 mute · esc hang up",
            "  ● Live 01:02:03 · speaking · f6 mute · esc hang up",
            "  ● Live 00:35 · muted · f6 unmute · esc hang up",
            "  ● Live 00:06 · listening · f6 mute · f7 hang up",
        ] {
            for (glyph_line, expected) in [
                (">", InputBoxReading::Empty),
                ("> draft", InputBoxReading::HasText),
            ] {
                let text = [
                    "  ⎿  🎤 Started voice chat · 7:36PM",
                    "     Talk to the agent; typed prompts still work.",
                    rule.as_str(),
                    glyph_line,
                    rule.as_str(),
                    live,
                    rule.as_str(),
                    "? for shortcuts            auto · Gemini 4 Neon · xhigh",
                ]
                .join("\n");
                assert_eq!(
                    read(Agent::Antigravity, &screen(&text)),
                    expected,
                    "{glyph_line:?} over {live:?}"
                );
            }
        }
        for not_live in [
            "  ● Live · listening",
            "  ● Live 0:01 · listening",
            "  ● Live 00:01",
            "  ● Live 00:1x · listening",
            "  ● Lively 00:01 · listening",
        ] {
            let text = [
                "output",
                rule.as_str(),
                ">",
                rule.as_str(),
                not_live,
                rule.as_str(),
                "? for shortcuts",
            ]
            .join("\n");
            assert_eq!(
                read(Agent::Antigravity, &screen(&text)),
                InputBoxReading::NotFound,
                "{not_live:?}"
            );
        }
    }

    #[test]
    fn only_agys_own_tray_rows_may_sit_between_the_box_and_its_footer() {
        let agy = |below: &[&str]| {
            let mut text = vec!["output above", RULE, ">", RULE];
            text.extend_from_slice(below);
            read(Agent::Antigravity, &screen(&text.join("\n")))
        };
        let task = "  ● [07:44:58] npm run dev running";
        let footer = "? for shortcuts";
        assert_eq!(agy(&[task, task, RULE, footer]), InputBoxReading::Empty);
        // A menu, a dialog or any other row between rules is a panel.
        assert_eq!(
            agy(&["  ● Agent(self: Background Sleeper)  . · 10s", RULE, footer]),
            InputBoxReading::Empty
        );
        for other in [
            "  ↑/↓ Navigate · enter Select · tab Complete",
            "  ○ [07:44:58] npm run dev running",
            "  ●[07:44:58] npm run dev running",
            "  ● Review changes",
            "  ● [7:44:58] npm run dev running",
            "  ● [07:44:58]npm run dev running",
            "  ● agent(self)",
            "",
        ] {
            assert_eq!(
                agy(&[task, other, RULE, footer]),
                InputBoxReading::NotFound,
                "{other:?}"
            );
            assert_eq!(
                agy(&[other, RULE, footer]),
                InputBoxReading::NotFound,
                "{other:?}"
            );
        }
        // Nothing but the footer below the tray's rule.
        assert_eq!(agy(&[task, RULE, footer, RULE]), InputBoxReading::NotFound);
        assert_eq!(
            agy(&[task, RULE, task, RULE, footer]),
            InputBoxReading::NotFound
        );
        assert_eq!(
            agy(&[&[task; 7][..], &[RULE, footer]].concat()),
            InputBoxReading::NotFound
        );
        assert_eq!(
            agy(&[&[task; 6][..], &[RULE, footer]].concat()),
            InputBoxReading::Empty
        );
        // Only agy draws a tray.
        let claude = screen(&["output above", RULE, "❯ ", RULE, task, RULE, footer].join("\n"));
        assert_eq!(read(Agent::Claude, &claude), InputBoxReading::NotFound);
    }

    #[test]
    fn agys_past_user_turns_above_the_live_box_do_not_hide_it() {
        let turn_rule = "────────────────────────────────────────────────────────────";
        let box_rule =
            "────────────────────────────────────────────────────────────────────────────────";
        let single_turn = |box_body: &str| {
            screen(&format!(
                "earlier output\n{turn_rule}\n> Orchestrator: Dispatched reader on PR #1565\n  waiting for verdict.\n\n○ Thought for 12.1s\n● Ran (python3 ...)\n\n  Done.\n\n{box_rule}\n{box_body}\n{box_rule}\n? for shortcuts                       auto · Gemini 4 Neon · xhigh"
            ))
        };
        assert_eq!(
            read(Agent::Antigravity, &single_turn(">")),
            InputBoxReading::Empty
        );
        assert_eq!(
            read(
                Agent::Antigravity,
                &single_turn("> {Auto mode: edits & safe commands}")
            ),
            InputBoxReading::Empty
        );
        assert_eq!(
            read(Agent::Antigravity, &single_turn("> my unsent draft")),
            InputBoxReading::HasText
        );

        let two_turns = |box_body: &str| {
            screen(&format!(
                "{turn_rule}\n> Scheduled 2-hour wake from timer.\n● Edited 1 file (status.json)\n{turn_rule}\n> 不要用Z,记得用Pst。\n○ Thought for 12.1s\n  收到，已记入规则。\n\n{box_rule}\n{box_body}\n{box_rule}\n? for shortcuts                       auto · Gemini 4 Neon · xhigh"
            ))
        };
        assert_eq!(
            read(Agent::Antigravity, &two_turns(">")),
            InputBoxReading::Empty
        );
        assert_eq!(
            read(Agent::Antigravity, &two_turns("> draft follow-up")),
            InputBoxReading::HasText
        );
    }

    #[test]
    fn agys_compaction_divider_and_working_screen_read_cleanly() {
        let turn_rule = "────────────────────────────────────────────────────────────";
        let compacted = "──────────────────── Conversation compacted ────────────────────";
        let box_rule =
            "────────────────────────────────────────────────────────────────────────────────";
        let working = |box_body: &str| {
            screen(&format!(
                "{turn_rule}\n> Orchestrator update:\n  1. Fix parser\n\n{compacted}\n\n○ Thought for 3m 58s\n● Ran 2 commands\n⢿  0/5 steps · Auditing code 8s\n  ⎿  ● Audit findings\n{box_rule}\n{box_body}\n{box_rule}\nesc to cancel                         auto · Gemini 4 Neon · xhigh"
            ))
        };
        assert_eq!(
            read(Agent::Antigravity, &working(">")),
            InputBoxReading::Empty
        );
        assert_eq!(
            read(Agent::Antigravity, &working("> wait before merging")),
            InputBoxReading::HasText
        );

        // A labeled divider cannot open or close a box, and cannot close a tray.
        assert_eq!(
            read(
                Agent::Antigravity,
                &screen(&format!("{compacted}\n> \n{box_rule}\n? for shortcuts"))
            ),
            InputBoxReading::NotFound
        );
        assert_eq!(
            read(
                Agent::Antigravity,
                &screen(&format!("{box_rule}\n> \n{compacted}\n? for shortcuts"))
            ),
            InputBoxReading::NotFound
        );
        assert_eq!(
            read(
                Agent::Antigravity,
                &screen(&format!(
                    "{box_rule}\n> \n{box_rule}\n  ● [19:05:39] 12h 24m timer running\n{compacted}\n? for shortcuts"
                ))
            ),
            InputBoxReading::NotFound
        );
        // A labeled divider below the box still counts as a rule and refuses.
        assert_eq!(
            read(
                Agent::Antigravity,
                &screen(&format!(
                    "{box_rule}\n> \n{box_rule}\n{compacted}\n? for shortcuts"
                ))
            ),
            InputBoxReading::NotFound
        );
    }

    #[test]
    fn agys_past_turns_with_multi_row_subagent_and_task_tray_read_cleanly() {
        let turn_rule = "────────────────────────────────────────────────────────────";
        let box_rule =
            "────────────────────────────────────────────────────────────────────────────────";
        let screen_with = |box_body: &str| {
            screen(&format!(
                "{turn_rule}\n> Check PR status\n  Updated status.json.\n\n{box_rule}\n{box_body}\n{box_rule}\n  ● Agent(self: Web PR #1521 Fixes Implement...) · Gemini 4 Neon  Running command · 28m37s\n  ● [19:05:39] 12h 24m timer running\n{box_rule}\n? for shortcuts  auto · Gemini 4 Neon · xhigh · 1 subagent(s) · 1 task(s) · /tasks"
            ))
        };
        assert_eq!(
            read(Agent::Antigravity, &screen_with(">")),
            InputBoxReading::Empty
        );
        assert_eq!(
            read(Agent::Antigravity, &screen_with("> abort subagent")),
            InputBoxReading::HasText
        );
    }

    #[test]
    fn agy_still_fails_closed_when_live_box_is_replaced_or_unfocused() {
        let turn_rule = "────────────────────────────────────────────────────────────";
        let box_rule =
            "────────────────────────────────────────────────────────────────────────────────";

        // Past user turn above agy's `!` bash-mode box (no live `>` box).
        let bash_mode = screen(&format!(
            "{turn_rule}\n> Previous user prompt\n  Assistant reply\n{box_rule}\n! ls -la\n{box_rule}\n? for shortcuts"
        ));
        assert_eq!(
            read(Agent::Antigravity, &bash_mode),
            InputBoxReading::NotFound
        );

        // Past user turn above a trust/selection dialog (no live box).
        let dialog = screen(&format!(
            "{turn_rule}\n> Previous user prompt\n  Assistant reply\nDo you trust this folder?\n> Yes, I trust this folder\n  No, exit"
        ));
        assert_eq!(read(Agent::Antigravity, &dialog), InputBoxReading::NotFound);

        // Past user turn above a bordered permission prompt.
        let bordered_dialog = screen(&format!(
            "{turn_rule}\n> Previous user prompt\n  Assistant reply\n{box_rule}\nAllow command `rm -rf`?\n1. Yes\n2. No\n{box_rule}"
        ));
        assert_eq!(
            read(Agent::Antigravity, &bordered_dialog),
            InputBoxReading::NotFound
        );

        // Past user turn above a live box with a `/help` or `?` shortcuts panel below it.
        let panel_below = screen(&format!(
            "{turn_rule}\n> Previous user prompt\n{box_rule}\n>\n{box_rule}\n  line 1\n  line 2\n  line 3\n  line 4\n  line 5\n  line 6\n  line 7"
        ));
        assert_eq!(
            read(Agent::Antigravity, &panel_below),
            InputBoxReading::NotFound
        );

        // Past user turn above a live box whose bottom scrolled off screen.
        let truncated = screen(&format!(
            "{turn_rule}\n> Previous user prompt\n{box_rule}\n> \n  wrapping draft"
        ));
        assert_eq!(
            read(Agent::Antigravity, &truncated),
            InputBoxReading::NotFound
        );

        // Past user turn above an empty live box when the cursor is hidden or elsewhere.
        let live = screen(&format!(
            "{turn_rule}\n> Previous user prompt\n{box_rule}\n>\n{box_rule}\n? for shortcuts"
        ));
        let at = focused(Agent::Antigravity, &live).unwrap();
        assert_eq!(
            read_input_box(
                Agent::Antigravity,
                &live,
                Some(InputBoxCursor {
                    visible: false,
                    ..at
                })
            ),
            InputBoxReading::NotFound
        );
        assert_eq!(
            read_input_box(
                Agent::Antigravity,
                &live,
                Some(InputBoxCursor { y: 1, ..at })
            ),
            InputBoxReading::NotFound
        );

        // Codex and Claude still require a single box on screen.
        let mut codex_two = boxed(&["› {hint}"]);
        codex_two.extend(boxed(&["› {hint}"]));
        assert_eq!(read(Agent::Codex, &codex_two), InputBoxReading::NotFound);

        // A short panel opened under a 3-dash labeled divider below an agy box
        // must still be rejected as a divider/panel.
        let short_panel = screen(&format!(
            "{turn_rule}\n> old\nreply\n{turn_rule}\n> \n{turn_rule}\n─── Commands ───\n  /help\n  ↑/↓ Navigate · enter Select · tab Complete"
        ));
        assert_eq!(
            read(Agent::Antigravity, &short_panel),
            InputBoxReading::NotFound
        );

        // A faint labeled divider inside a menu cannot be skipped to match a
        // later pure rule as the closing border of an empty box.
        for (agent, glyph) in [
            (Agent::Claude, "❯ "),
            (Agent::Codex, "› "),
            (Agent::Antigravity, "> "),
        ] {
            let faint_divider_menu = screen(&format!(
                "{RULE}\n{glyph}\n{{──── Menu ────}}\n{RULE}\n  ↑/↓ Navigate · enter Select"
            ));
            assert_eq!(
                read(agent, &faint_divider_menu),
                InputBoxReading::NotFound,
                "{agent:?}"
            );
        }

        // Past agy turns with unindented assistant text above a stray rule must
        // read as NotFound (not HasText), so a resize redraw retry is not
        // suppressed by transcript history.
        let past_turn_above_stray_rule = screen(&format!(
            "{RULE}\n> old\nreply\n{RULE}\n> latest\nreply\n{RULE}\n? for shortcuts"
        ));
        assert_eq!(
            read_input_box(Agent::Antigravity, &past_turn_above_stray_rule, None),
            InputBoxReading::NotFound
        );
        // Same when a 60-column past-turn rule sits above a wider stray rule.
        let mismatched_rules = screen(&format!(
            "{turn_rule}\n> latest\n  indented reply\n{box_rule}\n? for shortcuts"
        ));
        assert_eq!(
            read_input_box(Agent::Antigravity, &mismatched_rules, None),
            InputBoxReading::NotFound
        );
    }

    #[test]
    fn kinds_without_a_known_box_are_unsupported() {
        assert_eq!(
            read(Agent::Omp, &boxed(&["> hello"])),
            InputBoxReading::Unsupported
        );
        for agent in INPUT_BOX_AGENTS {
            assert!(input_box_glyph(agent).is_some(), "{agent:?}");
        }
    }
}
