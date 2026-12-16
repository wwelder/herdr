//! Reads an agent's input box from a screen snapshot, for
//! `agent.prompt_into_empty_box`: a prompt submits whatever already sits in the
//! box together with its own text.
//!
//! Claude Code, Codex and Antigravity (agy) draw the box the same way (checked
//! live with Claude Code 2.1.349, Codex 0.177.1 and agy 1.5.32): a rule of `─`
//! from the first column, a line that starts in the first column with the
//! agent's prompt glyph, the draft's further lines indented, and a closing rule
//! from the first column. An empty box shows a hint drawn faint or in palette
//! grey 8; typed text is never drawn that way. While the box has the agent's
//! focus, all three show the cursor in it: in an empty box, right after the
//! glyph and its space. Viewers and panels that take keys hide the cursor or
//! move it, so an empty box counts only with the cursor there. Codex may
//! animate that space with a sparkle, which is not typed text. agy lists the
//! background tasks and subagents still running in a tray between rules
//! directly below the box, one `●` row each; the tray takes no keys.

use crate::detect::Agent;

/// Kinds whose input box herdr reads. Any other kind is refused unread.
pub(crate) const INPUT_BOX_AGENTS: [Agent; 3] = [Agent::Claude, Agent::Codex, Agent::Antigravity];

/// A rule shorter than this is not taken for the box's edge.
const MIN_RULE_CELLS: usize = 4;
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
    pub(crate) cursor: Option<InputBoxCursor>,
    /// False while the agent was mid-redraw (synchronized output) or new
    /// output arrived during the read.
    pub(crate) frame_stable: bool,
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

/// Reads the input box on screen. Only one box may be drawn, with no more
/// than a footer below it: anything else could be an old box left on screen
/// while the live one is hidden or drawn differently, so it is not read. An
/// empty box must also hold the cursor, the agent's own sign that keys go to
/// it; typed text in the box is a draft wherever the cursor is.
pub(crate) fn read_input_box(
    agent: Agent,
    lines: &[Vec<InputBoxCell>],
    cursor: Option<InputBoxCursor>,
) -> InputBoxReading {
    let Some(glyph) = input_box_glyph(agent) else {
        return InputBoxReading::Unsupported;
    };
    let mut tops = (0..lines.len().saturating_sub(1))
        .filter(|&row| is_rule(&lines[row]) && opens_box(&lines[row + 1], agent, glyph));
    let (Some(top), None) = (tops.next(), tops.next()) else {
        return InputBoxReading::NotFound;
    };
    // Draft lines are indented, so the first rule from the first column after
    // the glyph line closes the box. A box whose bottom is off screen cannot
    // be read.
    let Some(bottom) = (top + 2..lines.len()).find(|&row| is_rule(&lines[row])) else {
        return InputBoxReading::NotFound;
    };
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
        return InputBoxReading::NotFound;
    }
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

fn is_rule(line: &[InputBoxCell]) -> bool {
    line.iter().take_while(|cell| cell.ch == '─').count() >= MIN_RULE_CELLS
}

/// agy's tray of running background tasks and subagents: rows of
/// `  ● [07:44:58] <command>` or `  ● Agent(<name>) …` directly below the
/// box's closing rule, then a rule of its own. Returns that rule's row. Any
/// other row before the rule, or more than [`MAX_TRAY_ROWS`] rows, is no
/// tray.
fn agy_tray_end(lines: &[Vec<InputBoxCell>], box_bottom: usize) -> Option<usize> {
    let rows = lines[box_bottom + 1..]
        .iter()
        .take_while(|line| is_tray_row(line))
        .count();
    let end = box_bottom + 1 + rows;
    ((1..=MAX_TRAY_ROWS).contains(&rows) && lines.get(end).is_some_and(|line| is_rule(line)))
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
    task || item.starts_with("Agent(")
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
            .find(|&row| is_rule(&lines[row - 1]) && opens_box(&lines[row], agent, glyph))?;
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
