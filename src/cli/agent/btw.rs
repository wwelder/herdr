//! `herdr agent btw <TARGET> <TEXT>`: ask a Claude Code agent a side question with its
//! `/btw` command, read the answer off the screen, and close the side panel again.
//!
//! `/btw` answers from the agent's whole conversation while its turn goes on, without
//! interrupting it, but it has no tools and its answer is only on the screen, in a side panel
//! (beside the conversation on a wide pane, a bordered box over it on a narrow one). This
//! command is how a script gets that answer: it writes `/btw <TEXT>` only into an empty input
//! box (`agent.prompt_into_empty_box`, so a draft typed there is never touched and never
//! sent), reads the pane until the answer has stopped changing, closes the panel with
//! `ctrl+x x`, and prints the answer. It works on an agent that is working (what `/btw` is
//! for) or idle; it refuses any agent that is not Claude Code, a panel that is already open
//! (someone may be using it) and an input box holding text. It uses only `agent.get`,
//! `agent.prompt_into_empty_box`, `agent.read` and `agent.send_keys`.

use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthStr as _;

use crate::api::schema::{
    AgentPromptParams, AgentReadParams, AgentSendKeysParams, AgentTarget, Method, ReadFormat,
    ReadSource, Request,
};

const ID: &str = "cli:agent:btw";
/// The longest side question sent, in characters.
const QUESTION_MAX_CHARS: usize = 2000;
/// The wait for the answer when `--timeout` doesn't say.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(90);
/// How often the pane is read while the answer is written.
const POLL: Duration = Duration::from_millis(700);
/// How many reads in a row must show the same answer before it is taken as finished.
const STABLE_READS: usize = 4;
/// How long herdr counts written input as maybe not shown in the box yet, and a little more.
const RECENT_INPUT: Duration = Duration::from_millis(2200);
/// The keys that close an open side panel whose input has focus.
const CLOSE: [&str; 2] = ["ctrl+x", "x"];
/// The keys that give an open side panel's input focus again.
const FOCUS: [&str; 2] = ["ctrl+x", "tab"];
/// Lines read from the bottom of the screen: more than a pane is tall.
const READ_LINES: u32 = 400;

/// `agent btw` arguments.
pub(crate) struct Btw {
    pub(crate) target: String,
    pub(crate) text: String,
    pub(crate) timeout_ms: Option<u64>,
}

/// The question as `/btw` takes it: one line, its whitespace runs made single spaces, at most
/// [`QUESTION_MAX_CHARS`] characters.
pub(crate) fn one_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(QUESTION_MAX_CHARS).collect()
}

/// Whether `screen` shows a `/btw` side panel, open or only hidden behind the conversation's
/// focus: one of its key hints is on screen.
pub(crate) fn panel_open(screen: &str) -> bool {
    screen.lines().any(|line| {
        line.contains("ctrl+x x to close")
            || line.contains("/btw to hide")
            || line.contains("ctrl+x tab to type here")
            || (line.contains("esc to go back") && line.contains("ctrl+x"))
    })
}

/// Whether the open panel on `screen` has lost its input's focus to the conversation.
fn panel_unfocused(screen: &str) -> bool {
    screen
        .lines()
        .any(|line| line.contains("ctrl+x tab to type here") || line.contains("/btw to hide"))
}

/// The rows a side panel on `screen` may have, without its borders, each with the panel's
/// inner width in cells: a box (`╭ … ╯`, the panel on a narrow pane), then the column right
/// of the divider (`│`) most lines share. Several, since a screen may hold another box.
pub(crate) fn panel_rows(screen: &str) -> Vec<(Vec<String>, usize)> {
    let lines: Vec<&str> = screen.lines().collect();
    [boxed_rows(&lines), side_rows(&lines)]
        .into_iter()
        .flatten()
        .filter_map(|rows| {
            let rows: Vec<String> = rows
                .into_iter()
                .map(|row| {
                    let row = row.trim_end();
                    row.strip_prefix(' ').unwrap_or(row).to_owned()
                })
                .collect();
            let width = rows
                .iter()
                .filter(|row| !row.is_empty() && row.chars().all(|c| c == '─'))
                .map(|row| row.width())
                .max()
                .or_else(|| rows.iter().map(|row| row.width()).max())?;
            Some((rows, width))
        })
        .collect()
}

/// The rows inside the last box on screen.
fn boxed_rows<'a>(lines: &[&'a str]) -> Option<Vec<&'a str>> {
    let top = lines.iter().rposition(|line| {
        let line = line.trim();
        line.starts_with('╭') && line.ends_with('╮')
    })?;
    let bottom = top
        + lines[top..]
            .iter()
            .position(|line| line.trim().starts_with('╰'))?;
    Some(
        lines[top + 1..bottom]
            .iter()
            .map(|line| {
                let line = line.trim_end();
                let inner = line.split_once('│').map_or(line, |(_, rest)| rest);
                inner.strip_suffix('│').unwrap_or(inner)
            })
            .collect(),
    )
}

/// The rows right of the divider most lines of the screen share, the longest run of lines
/// that have it.
fn side_rows<'a>(lines: &[&'a str]) -> Option<Vec<&'a str>> {
    let columns: Vec<Vec<usize>> = lines.iter().map(|line| divider_columns(line)).collect();
    let mut counts = std::collections::HashMap::<usize, usize>::new();
    for line in &columns {
        for column in line {
            *counts.entry(*column).or_default() += 1;
        }
    }
    let (&column, &count) = counts
        .iter()
        .max_by_key(|(column, count)| (**count, std::cmp::Reverse(**column)))?;
    if count < 5 || count * 5 < lines.len() * 2 {
        return None;
    }
    // The longest run of lines with the divider at that column.
    let (mut best, mut start) = ((0, 0), None);
    for (index, line) in columns.iter().enumerate() {
        match (line.contains(&column), start) {
            (true, None) => start = Some(index),
            (false, Some(from)) => {
                if index - from > best.1 - best.0 {
                    best = (from, index);
                }
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        if lines.len() - from > best.1 - best.0 {
            best = (from, lines.len());
        }
    }
    Some(
        lines[best.0..best.1]
            .iter()
            .map(|line| right_of(line, column))
            .collect(),
    )
}

/// The cells at which `line` has a `│`.
fn divider_columns(line: &str) -> Vec<usize> {
    let mut found = Vec::new();
    for (index, c) in line.char_indices() {
        if c == '│' {
            found.push(line[..index].width());
        }
    }
    found
}

/// What `line` holds right of its `│` at cell `column`.
fn right_of(line: &str, column: usize) -> &str {
    for (index, c) in line.char_indices() {
        if c == '│' && line[..index].width() == column {
            return &line[index + c.len_utf8()..];
        }
    }
    ""
}

fn squeezed(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The answer to `question` in the side panel on `screen`: the reply under the newest
/// exchange whose question is it, its wrapped rows joined; none until a reply is there.
pub(crate) fn answer(screen: &str, question: &str) -> Option<String> {
    panel_rows(screen)
        .into_iter()
        .find_map(|(rows, width)| answer_in(&rows, width, question))
}

/// The characters of a question the panel must show to count as it: a whole short question,
/// else at least this many, so two questions that open alike are told apart.
const MATCH_CHARS: usize = 60;

/// Whether `said`, a question the panel shows (its wrapped rows joined), is `question`: the
/// same characters apart from whitespace, all of it or at least [`MATCH_CHARS`] of its start
/// (the panel may cut a long one short with `…`).
fn asks(said: &str, question: &str) -> bool {
    let wanted = squeezed(question);
    let said = squeezed(said);
    let said = said.trim_end_matches('…');
    !said.is_empty()
        && wanted.starts_with(said)
        && said.chars().count() >= wanted.chars().count().min(MATCH_CHARS)
}

fn answer_in(rows: &[String], width: usize, question: &str) -> Option<String> {
    if squeezed(question).is_empty() {
        return None;
    }
    // The newest exchange that asked it: a `❯` row and its wrapped rows.
    let mut asked = None;
    for (index, row) in rows.iter().enumerate() {
        let Some(first) = row.strip_prefix("❯ ") else {
            continue;
        };
        let mut said = first.to_owned();
        for next in &rows[index + 1..] {
            match next.strip_prefix("  ") {
                Some(more) if !next.starts_with("  ●") => said.push_str(more),
                _ => break,
            }
        }
        if asks(&said, question) {
            asked = Some(index);
        }
    }
    let rows = &rows[asked? + 1..];
    let start = rows.iter().position(|row| row.starts_with("● "))?;
    let mut lines: Vec<String> = Vec::new();
    for row in &rows[start..] {
        if row.starts_with('❯')
            || row.starts_with('─')
            || row.contains("esc to go back")
            || row.contains("ctrl+x ")
        {
            break;
        }
        let line = row
            .strip_prefix("● ")
            .or_else(|| row.strip_prefix("  "))
            .unwrap_or(row);
        lines.push(line.to_owned());
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let text = unwrap(&lines, width);
    (!text.trim().is_empty()).then(|| text.trim().to_owned())
}

/// Whether `c` takes two cells, as CJK text does.
fn wide(c: char) -> bool {
    unicode_width::UnicodeWidthChar::width(c) == Some(2)
}

/// Whether `line` starts an item of a list.
fn list_item(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with(['-', '*', '•'])
        || line
            .split_once(['.', ')'])
            .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// Punctuation that never starts a line, so it wraps with the word before it.
const CLOSING: &str = "。，、；：！？）」』】》〉…";

/// The cells the first word of `line` takes, with the closing punctuation that wraps with
/// it: one wide character, or the run up to a space or a wide character.
fn first_word(line: &str) -> usize {
    let line = line.trim_start();
    let mut chars = line.chars().peekable();
    let mut cells = 0;
    match chars.peek() {
        Some(&c) if wide(c) => {
            cells += 2;
            chars.next();
        }
        _ => {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || wide(c) {
                    break;
                }
                cells += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                chars.next();
            }
        }
    }
    while let Some(c) = chars.next_if(|c| CLOSING.contains(*c)) {
        cells += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
    }
    cells
}

/// `lines` as text. When the longest line comes near the panel's `width`, the text was
/// wrapped there: a line that the next one's first word would have made longer than the
/// longest was wrapped and is joined to it (with no space next to a wide character), unless
/// the next starts a list item. Any other line ends a line.
fn unwrap(lines: &[String], width: usize) -> String {
    let lines: Vec<&str> = lines.iter().map(|line| line.trim_end()).collect();
    let longest = lines.iter().map(|line| line.width()).max().unwrap_or(0);
    let wraps = longest + 12 >= width;
    let mut text = String::new();
    let mut joined = false;
    for (index, line) in lines.iter().enumerate() {
        text.push_str(if joined { line.trim_start() } else { line });
        let Some(next) = lines.get(index + 1) else {
            break;
        };
        let last = line.chars().last();
        let first = next.trim_start().chars().next();
        let tight = last.is_some_and(wide) || first.is_some_and(wide);
        let space = usize::from(!tight);
        joined = wraps
            && !line.trim().is_empty()
            && first.is_some()
            && !list_item(next)
            && line.width() + space + first_word(next) > longest;
        if !joined {
            text.push('\n');
        } else if !tight {
            text.push(' ');
        }
    }
    text
}

fn read(target: &str) -> std::io::Result<Result<String, serde_json::Value>> {
    let response = super::super::send_request(&Request {
        id: ID.into(),
        method: Method::AgentRead(AgentReadParams {
            target: target.to_owned(),
            source: ReadSource::Detection,
            lines: Some(READ_LINES),
            format: ReadFormat::Text,
            strip_ansi: true,
        }),
    })?;
    if response.get("error").is_some() {
        return Ok(Err(response));
    }
    Ok(Ok(response["result"]["read"]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()))
}

fn keys(target: &str, keys: &[&str]) -> std::io::Result<serde_json::Value> {
    super::super::send_request(&Request {
        id: ID.into(),
        method: Method::AgentSendKeys(AgentSendKeysParams {
            target: target.to_owned(),
            keys: keys.iter().map(|key| (*key).to_owned()).collect(),
            input_source: None,
        }),
    })
}

/// Closes the side panel on `target`'s screen: whether it is gone.
fn close(target: &str) -> std::io::Result<bool> {
    for _ in 0..2 {
        let screen = match read(target)? {
            Ok(screen) => screen,
            Err(_) => return Ok(false),
        };
        if !panel_open(&screen) {
            return Ok(true);
        }
        if panel_unfocused(&screen) {
            keys(target, &FOCUS)?;
            std::thread::sleep(Duration::from_millis(300));
        }
        keys(target, &CLOSE)?;
        std::thread::sleep(Duration::from_millis(600));
    }
    Ok(read(target)?.is_ok_and(|screen| !panel_open(&screen)))
}

fn error(code: &str, message: impl Into<String>) -> serde_json::Value {
    serde_json::json!({ "id": ID, "error": { "code": code, "message": message.into() } })
}

/// Reads `target`'s screen until the answer to `question` stops changing ([`STABLE_READS`]
/// reads alike: complete) or `timeout` runs out (the last answer read, if any: not complete).
fn wait_for_answer(
    target: &str,
    question: &str,
    started: Instant,
    timeout: Duration,
) -> std::io::Result<(Option<String>, bool)> {
    let mut seen: Vec<String> = Vec::new();
    loop {
        std::thread::sleep(POLL);
        if let Ok(screen) = read(target)? {
            match answer(&screen, question) {
                Some(text) => {
                    seen.push(text);
                    let tail = &seen[seen.len().saturating_sub(STABLE_READS)..];
                    if tail.len() == STABLE_READS && tail.iter().all(|text| *text == tail[0]) {
                        return Ok((Some(tail[0].clone()), true));
                    }
                }
                None => seen.clear(),
            }
        }
        if started.elapsed() >= timeout {
            return Ok((seen.pop(), false));
        }
    }
}

pub(crate) fn run(params: Btw) -> std::io::Result<i32> {
    let print = super::super::print_response;
    let question = one_line(&params.text);
    if question.is_empty() {
        return print(&error("invalid_params", "the side question is empty"));
    }
    let agent = super::super::send_request(&Request {
        id: ID.into(),
        method: Method::AgentGet(AgentTarget {
            target: params.target.clone(),
        }),
    })?;
    if agent.get("error").is_some() {
        return print(&agent);
    }
    let info = &agent["result"]["agent"];
    let kind = info["agent"].as_str().unwrap_or_default();
    if kind != "claude" {
        return print(&error(
            "agent_btw_unsupported",
            format!(
                "/btw is Claude Code's; {} is {}",
                params.target,
                if kind.is_empty() {
                    "not an agent"
                } else {
                    kind
                }
            ),
        ));
    }
    // Address the pane itself from here on: a name can move to another pane meanwhile.
    let target = info["pane_id"]
        .as_str()
        .unwrap_or(&params.target)
        .to_owned();
    match read(&target)? {
        Ok(screen) if panel_open(&screen) => {
            return print(&error(
                "agent_btw_panel_open",
                "a /btw side panel is already open on this agent; nothing was written",
            ));
        }
        Ok(_) => {}
        Err(response) => return print(&response),
    }
    let prompt = || {
        super::super::send_request(&Request {
            id: ID.into(),
            method: Method::AgentPromptIntoEmptyBox(AgentPromptParams {
                target: target.clone(),
                text: format!("/btw {question}"),
                wait: None,
                input_source: None,
                guest_prompt: None,
                resize_settling: None,
            }),
        })
    };
    let mut prompted = prompt()?;
    // Input written in the last 2 s refuses too, such as the keys that closed the panel of a
    // side question just asked: once more after that. A draft in the box still refuses.
    if prompted["error"]["code"] == "input_box_has_text" {
        std::thread::sleep(RECENT_INPUT);
        prompted = prompt()?;
    }
    if prompted.get("error").is_some() {
        return print(&prompted);
    }
    let timeout = params
        .timeout_ms
        .map_or(DEFAULT_TIMEOUT, Duration::from_millis);
    let started = Instant::now();
    let polled = wait_for_answer(&target, &question, started, timeout);
    // The panel takes the agent's keys while it is open: close it whatever the wait ended in.
    let closed = close(&target).unwrap_or(false);
    let (found, complete) = polled?;
    let waited_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match found {
        Some(answer) => print(&serde_json::json!({
            "id": ID,
            "result": {
                "type": "agent_btw",
                "pane_id": target,
                "question": question,
                "answer": answer,
                "complete": complete,
                "closed": closed,
                "waited_ms": waited_ms,
            }
        })),
        None => print(&error(
            "agent_btw_no_answer",
            format!(
                "no /btw answer on screen after {} s (panel closed: {closed})",
                timeout.as_secs()
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wide pane: the panel beside the conversation, read as `agent.read` serves it (no
    /// padding after wide characters, trailing spaces trimmed).
    const SIDE: &str = "                                                                      │                                                   ✕
 ▐▛███▛█   Claude Code v2.1.353                                       │
▝▜██████▀  Haiku 5.5 · Claude subscription                            │ ❯ 用中文两句话说明：你现在在做什么，我给你的暗号
 ▝▝   ▝▝   /var/tmp/demo                                              │   是什么。
                                                                      │ ● 我现在正在主对话里执行 sleep 90 命令，还在等它
❯ Remember the code word ORCA-7. Then run the bash command \"sleep 90\" │   结束，结束后会回复\"done\"。你给我的暗号是
  and when it finishes reply with just: done.                         │   ORCA-7。
  Sleeping for 90 seconds · 16s                                       │
  ⎿  $ sleep 90 (17s)                                                 │
     (ctrl+b to run in background)                                    │
                                                                      │
                                                                      │
                                                                      │─────────────────────────────────────────────────────
                                                                      │ ❯ Ask a side question ⏎
                                                                      │─────────────────────────────────────────────────────
· Beaming… (19s · ↓ 147 tokens)                                       │   esc to go back · ctrl+x c/f/s to copy/fork/send
────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
❯
────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  -- INSERT -- ⏵⏵ bypass permissions on
";

    /// A narrow pane: the panel as a box over the conversation, with three points.
    const BOXED: &str = "❯ Run the bash command \"sleep 60\" and then reply with just the word ok.

  Sleeping for 60 seconds · 15s
  ⎿  $ sleep 60 (15s)

* Caramelizing… (17s · ↓ 82 tokens)
╭──────────────────────────────────────────────────────────────────────────────────────✕─╮
│ ❯ 用中文分三点说明：你现在在做什么、之前我告诉你的暗号是什么、还要多久完成。           │
│                                                                                        │
│ ● 1. 我正在主对话里执行 sleep 60，这是你让我跑的一个等待命令，还没返回结果。           │
│   2. 你之前告诉我的暗号是 PELICAN-42。                                                 │
│   3. 命令设定的等待时间是 60 秒，我无法看到已经过去多久，所以不能给出精确剩余时间。    │
│      大约再等一分钟左右会结束。结束后我会回复 \"ok\"。                                   │
│ ────────────────────────────────────────────────────────────────────────────────────── │
│ ❯ Ask a side question ⏎                                                                │
│   esc to go back · ctrl+x c/f/s to copy/fork/send · ctrl+x x to close                  │
╰────────────────────────────────────────────────────────────────────────────────────────╯

──────────────────────────────────────────────────────────────────────────────────────────
❯
──────────────────────────────────────────────────────────────────────────────────────────
";

    #[test]
    fn the_answer_is_read_from_a_side_panel_its_wrapped_rows_joined() {
        assert!(panel_open(SIDE));
        assert_eq!(
            answer(SIDE, "用中文两句话说明：你现在在做什么，我给你的暗号是什么。").as_deref(),
            Some("我现在正在主对话里执行 sleep 90 命令，还在等它结束，结束后会回复\"done\"。你给我的暗号是ORCA-7。")
        );
    }

    #[test]
    fn the_answer_is_read_from_a_box_keeping_its_points_apart() {
        assert!(panel_open(BOXED));
        assert_eq!(
            answer(
                BOXED,
                "用中文分三点说明：你现在在做什么、之前我告诉你的暗号是什么、还要多久完成。"
            )
            .as_deref(),
            Some(concat!(
                "1. 我正在主对话里执行 sleep 60，这是你让我跑的一个等待命令，还没返回结果。\n",
                "2. 你之前告诉我的暗号是 PELICAN-42。\n",
                "3. 命令设定的等待时间是 60 秒，我无法看到已经过去多久，所以不能给出精确剩余时间。",
                "大约再等一分钟左右会结束。结束后我会回复 \"ok\"。"
            ))
        );
    }

    #[test]
    fn no_answer_before_the_reply_or_for_another_question() {
        let asked_only = SIDE
            .lines()
            .filter(|line| {
                !line.contains('●') && !line.contains("ORCA-7。") && !line.contains("结束，结束后")
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            answer(&asked_only, "用中文两句话说明：你现在在做什么"),
            None
        );
        assert_eq!(answer(SIDE, "What is the weather?"), None);
        let plain = "❯ hello\n\n● hi there\n\n❯ \n";
        assert!(!panel_open(plain));
        assert_eq!(answer(plain, "hello"), None);
    }

    #[test]
    fn the_newest_exchange_that_asked_it_is_the_one_read() {
        let screen = BOXED.replace(
            "│ ❯ Ask a side question ⏎",
            "│ ❯ 用中文分三点说明：你现在在做什么、之前我告诉你的暗号是什么、还要多久完成。\n│ ● 第二次的回答。\n│ ❯ Ask a side question ⏎",
        );
        assert_eq!(
            answer(
                &screen,
                "用中文分三点说明：你现在在做什么、之前我告诉你的暗号是什么、还要多久完成。"
            )
            .as_deref(),
            Some("第二次的回答。")
        );
    }

    #[test]
    fn questions_that_open_alike_are_told_apart_and_a_cut_question_still_counts() {
        let rule = "─".repeat(40);
        let earlier = "[Feed card \"Merge PR 12?\" (q-12)] message 1797640000-aa: How long is CI?";
        let later = "[Feed card \"Merge PR 12?\" (q-12)] message 1797640999-bb: Who reviews it?";
        // Reopened, the panel still shows the earlier exchange, and ours has no reply yet.
        let screen = format!(
            "╭{rule}──╮\n│ ❯ {earlier} │\n│ ● About ten minutes. │\n│ ❯ {later} │\n│ {rule} │\n│ ❯ Ask a side question ⏎ │\n│   esc to go back · ctrl+x x to close │\n╰{rule}──╯\n"
        );
        assert_eq!(answer(&screen, later), None);
        assert_eq!(
            answer(&screen, earlier).as_deref(),
            Some("About ten minutes.")
        );
        // A long question the panel shows cut short with … still matches it.
        let long = format!("{later} {}", "and more words ".repeat(20));
        let cut: String = long.chars().take(90).collect();
        let screen = format!(
            "╭{rule}──╮\n│ ❯ {cut}… │\n│ ● Ana does. │\n│ {rule} │\n│   esc to go back · ctrl+x x to close │\n╰{rule}──╯\n"
        );
        assert_eq!(answer(&screen, &long).as_deref(), Some("Ana does."));
        assert_eq!(
            answer(
                &screen,
                "[Feed card \"Merge PR 12?\" (q-12)] message 1797640000-aa: How"
            ),
            None
        );
    }

    #[test]
    fn english_wraps_join_with_a_space_and_short_lines_stay_lines() {
        let rule = "─".repeat(40);
        let screen = format!(
            "╭{rule}──╮\n│ ❯ What is the code word?  │\n│ ● The code word you gave me is PELICAN-42 and │\n│   it was set at the start.                     │\n│   Short line.                                  │\n│   Next.                                        │\n│ {rule} │\n│ ❯ Ask a side question ⏎ │\n│   esc to go back · ctrl+x x to close │\n╰{rule}──╯\n"
        );
        assert_eq!(
            answer(&screen, "What is the code word?").as_deref(),
            Some("The code word you gave me is PELICAN-42 and it was set at the start.\nShort line.\nNext.")
        );
    }

    #[test]
    fn a_hidden_panel_still_counts_as_open() {
        let hidden = "· Moseying… (1m 11s)                                   │   ctrl+x tab to type here · /btw to hide\n❯ \n";
        assert!(panel_open(hidden));
        assert!(panel_unfocused(hidden));
        assert!(!panel_unfocused(BOXED));
    }

    #[test]
    fn the_question_is_one_line() {
        assert_eq!(one_line("  How long?\n\tAnd why  "), "How long? And why");
        assert_eq!(
            one_line(&"a".repeat(3000)).chars().count(),
            QUESTION_MAX_CHARS
        );
        assert_eq!(one_line(" \n "), "");
    }
}
