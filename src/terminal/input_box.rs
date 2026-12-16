//! Reads an agent's input box from a screen snapshot, for `agent.prompt`'s
//! `require_empty_composer`: a prompt submits whatever already sits in the box
//! together with its own text.
//!
//! Claude Code, Codex and Antigravity (agy) draw the box the same way (checked
//! live with Claude Code 2.1.349, Codex 0.177.1 and agy 1.5.32): a rule of `─`
//! from the first column, a line that starts in the first column with the
//! agent's prompt glyph, the draft's further lines indented, and a closing rule
//! from the first column. An empty box shows a hint drawn faint or in palette
//! grey 8; typed text is never drawn that way.

use crate::detect::Agent;

/// Kinds whose input box herdr reads. Any other kind is refused unread.
pub(crate) const INPUT_BOX_AGENTS: [Agent; 3] = [Agent::Claude, Agent::Codex, Agent::Antigravity];

/// A rule shorter than this is not taken for the box's edge.
const MIN_RULE_CELLS: usize = 4;

/// One screen cell: its first character (a space when blank) and whether it is
/// drawn as a hint (faint, or palette grey 8) rather than typed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InputBoxCell {
    pub(crate) ch: char,
    pub(crate) hint: bool,
}

/// The rows of a pane's active area, top to bottom, one entry per cell (the
/// second half of a wide character is left out).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InputBoxFrame {
    pub(crate) lines: Vec<Vec<InputBoxCell>>,
    /// False while the agent was mid-redraw (synchronized output) or new
    /// output arrived during the read.
    pub(crate) frame_stable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputBoxReading {
    /// The box is on screen whole and holds nothing but its hint.
    Empty,
    /// The box holds typed text.
    HasText,
    /// No whole box is on screen (a dialog, a box taller than the screen).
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

/// Reads the last input box on screen, the one nearest the bottom.
pub(crate) fn read_input_box(agent: Agent, lines: &[Vec<InputBoxCell>]) -> InputBoxReading {
    let Some(glyph) = input_box_glyph(agent) else {
        return InputBoxReading::Unsupported;
    };
    let Some(top) = (0..lines.len().saturating_sub(1))
        .rev()
        .find(|&row| is_rule(&lines[row]) && opens_box(&lines[row + 1], glyph))
    else {
        return InputBoxReading::NotFound;
    };
    // Draft lines are indented, so the first rule from the first column after
    // the glyph line closes the box. A box whose bottom is off screen cannot
    // be read.
    let Some(bottom) = (top + 2..lines.len()).find(|&row| is_rule(&lines[row])) else {
        return InputBoxReading::NotFound;
    };
    let typed = lines[top + 1..bottom]
        .iter()
        .enumerate()
        .flat_map(|(index, line)| line.iter().skip(usize::from(index == 0)))
        .any(|cell| !cell.hint && !cell.ch.is_whitespace());
    if typed {
        InputBoxReading::HasText
    } else {
        InputBoxReading::Empty
    }
}

fn is_rule(line: &[InputBoxCell]) -> bool {
    line.iter().take_while(|cell| cell.ch == '─').count() >= MIN_RULE_CELLS
}

fn opens_box(line: &[InputBoxCell], glyph: char) -> bool {
    line.first().is_some_and(|cell| cell.ch == glyph)
        && line.get(1).is_none_or(|cell| cell.ch.is_whitespace())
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
                read_input_box(Agent::Claude, &boxed(&[body])),
                InputBoxReading::Empty,
                "{body}"
            );
        }
        assert_eq!(
            read_input_box(Agent::Antigravity, &boxed(&["> {Auto mode: edits}"])),
            InputBoxReading::Empty
        );
        assert_eq!(
            read_input_box(Agent::Codex, &boxed(&["› {Ask Codex to do anything}"])),
            InputBoxReading::Empty
        );
    }

    #[test]
    fn typed_text_on_any_line_of_the_box_is_a_draft() {
        assert_eq!(
            read_input_box(Agent::Codex, &boxed(&["› hello"])),
            InputBoxReading::HasText
        );
        assert_eq!(
            read_input_box(Agent::Antigravity, &boxed(&[">", "   more words"])),
            InputBoxReading::HasText
        );
        // Typed text followed by a hint is still typed text.
        assert_eq!(
            read_input_box(Agent::Claude, &boxed(&["❯ half typed{ suggestion}"])),
            InputBoxReading::HasText
        );
    }

    #[test]
    fn indented_draft_lines_that_look_like_the_box_stay_inside_it() {
        // An indented rule is draft text, not the box's bottom; the real
        // bottom follows, so a draft whose last line is a rule is still read.
        assert_eq!(
            read_input_box(Agent::Claude, &boxed(&["❯", &format!("  {RULE}")])),
            InputBoxReading::HasText
        );
        assert_eq!(
            read_input_box(Agent::Codex, &boxed(&["› draft", "  › quoted"])),
            InputBoxReading::HasText
        );
    }

    #[test]
    fn the_box_nearest_the_bottom_is_read() {
        let mut lines = boxed(&["❯ old draft"]);
        lines.extend(boxed(&["❯ {hint}"]));
        assert_eq!(
            read_input_box(Agent::Claude, &lines),
            InputBoxReading::Empty
        );
    }

    #[test]
    fn no_whole_box_is_not_found() {
        // A dialog's option line is not preceded by a rule.
        assert_eq!(
            read_input_box(
                Agent::Antigravity,
                &screen("Do you trust this folder?\n> Yes, I trust this folder\n  No, exit")
            ),
            InputBoxReading::NotFound
        );
        // The bottom of the box is off screen.
        assert_eq!(
            read_input_box(
                Agent::Claude,
                &screen(&format!("{RULE}\n❯ \n  still typing"))
            ),
            InputBoxReading::NotFound
        );
        // Another agent's glyph is not this agent's box.
        assert_eq!(
            read_input_box(Agent::Claude, &boxed(&["› hello"])),
            InputBoxReading::NotFound
        );
        // The glyph must stand alone at the start of the line.
        assert_eq!(
            read_input_box(Agent::Antigravity, &boxed(&[">>"])),
            InputBoxReading::NotFound
        );
        assert_eq!(
            read_input_box(Agent::Claude, &[]),
            InputBoxReading::NotFound
        );
    }

    #[test]
    fn a_rule_must_start_in_the_first_column() {
        let lines = screen(&format!(" {RULE}\n❯ \n{RULE}"));
        assert_eq!(
            read_input_box(Agent::Claude, &lines),
            InputBoxReading::NotFound
        );
        let short = screen("───\n❯ \n───");
        assert_eq!(
            read_input_box(Agent::Claude, &short),
            InputBoxReading::NotFound
        );
    }

    #[test]
    fn kinds_without_a_known_box_are_unsupported() {
        assert_eq!(
            read_input_box(Agent::Omp, &boxed(&["> hello"])),
            InputBoxReading::Unsupported
        );
        for agent in INPUT_BOX_AGENTS {
            assert!(input_box_glyph(agent).is_some(), "{agent:?}");
        }
    }
}
