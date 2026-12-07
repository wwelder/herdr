use std::collections::{HashMap, HashSet};

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Paragraph, Widget},
};

use super::*;

pub(super) struct AgentRow {
    pub(super) pane_id: String,
    pub(super) status: crate::api::schema::AgentStatus,
    pub(super) focused: bool,
    pub(super) rows: Vec<Vec<crate::ui::ResolvedToken>>,
    /// Set on a caller's row when it has subagents.
    pub(super) group: Option<SubagentGroup>,
    /// A subagent, shown indented under its expanded caller.
    pub(super) subagent: bool,
    /// See `is_orchestrator`: the title is drawn green.
    pub(super) orchestrator: bool,
}

/// The fleet orchestrator is the agent named `orchestrator`, wherever its pane sits. Its row
/// leads the priority sort whatever its status and its title is green, so it is never
/// mistaken for another agent.
pub(super) fn is_orchestrator(agent: &crate::protocol::ClientShellAgent) -> bool {
    agent.name.as_deref() == Some("orchestrator")
}

pub(super) struct SubagentGroup {
    pub(super) count: usize,
    pub(super) expanded: bool,
    /// The most urgent subagent's status, which colours the folded badge.
    pub(super) status: crate::api::schema::AgentStatus,
}

/// Columns a subagent row is indented under its caller.
const SUBAGENT_INDENT: u16 = 2;

/// A sidebar row that draws one agent: `AgentRow`, or the multi-machine panel's row around it.
pub(super) trait AgentRowLike {
    fn agent(&self) -> &AgentRow;
    fn agent_mut(&mut self) -> &mut AgentRow;
}

impl AgentRowLike for AgentRow {
    fn agent(&self) -> &AgentRow {
        self
    }

    fn agent_mut(&mut self) -> &mut AgentRow {
        self
    }
}

/// Folds subagents under the agent that spawned them. Agents start their workers in their
/// own workspace, so a workspace's lowest-numbered agent pane (its oldest) is taken as the
/// caller and every other agent there as its subagent. The orchestrator (`is_orchestrator`)
/// is the caller wherever its pane is, so its row is never folded away. A group sits where
/// its first member is in `rows` (with the priority sort, its most urgent one); the caller
/// comes first and its subagents follow only while it is in `expanded`.
// ponytail: "same workspace, oldest pane" stands in for who spawned whom; record the caller
// at pane.split if two independent agents sharing a workspace ever need to stay apart.
pub(super) fn group_subagents(
    rows: Vec<AgentRow>,
    snapshot: &ClientShellSnapshot,
    expanded: &HashSet<String>,
) -> Vec<AgentRow> {
    let workspaces = rows
        .iter()
        .map(|row| {
            snapshot
                .agents
                .iter()
                .find(|agent| agent.pane_id == row.pane_id)
                .map(|agent| agent.workspace_id.clone())
        })
        .collect::<Vec<_>>();
    group_subagents_by(rows, &workspaces, |row| expanded.contains(&row.pane_id))
}

/// `group_subagents` for any row type. `workspaces[i]` is the workspace of row `i`, qualified
/// by machine when the rows span several; `expanded` tells whether a caller's group is open.
pub(super) fn group_subagents_by<T: AgentRowLike, W: PartialEq>(
    rows: Vec<T>,
    workspaces: &[Option<W>],
    expanded: impl Fn(&T) -> bool,
) -> Vec<T> {
    let mut rows = rows.into_iter().map(Some).collect::<Vec<_>>();
    let mut grouped = Vec::with_capacity(rows.len());
    for index in 0..rows.len() {
        if rows[index].is_none() {
            continue;
        }
        let members = (index..rows.len())
            .filter(|&member| {
                member == index
                    || (workspaces[index].is_some()
                        && workspaces[member] == workspaces[index]
                        && rows[member].is_some())
            })
            .collect::<Vec<_>>();
        let caller = members
            .iter()
            .copied()
            .min_by_key(|&member| {
                rows[member].as_ref().map_or((true, usize::MAX), |row| {
                    let agent = row.agent();
                    (!agent.orchestrator, pane_number(&agent.pane_id))
                })
            })
            .unwrap_or(index);
        let Some(mut caller_row) = rows[caller].take() else {
            continue;
        };
        let mut subagents = members
            .into_iter()
            .filter_map(|member| rows[member].take())
            .collect::<Vec<_>>();
        if let Some(status) = subagents
            .iter()
            .map(|row| row.agent().status)
            .max_by_key(|status| status_priority(*status))
        {
            let expanded = expanded(&caller_row);
            caller_row.agent_mut().group = Some(SubagentGroup {
                count: subagents.len(),
                expanded,
                status,
            });
            grouped.push(caller_row);
            if expanded {
                for row in &mut subagents {
                    row.agent_mut().subagent = true;
                }
                grouped.extend(subagents);
            }
        } else {
            grouped.push(caller_row);
        }
    }
    grouped
}

/// A pane's public number in its workspace: the workspace's oldest pane has the lowest.
fn pane_number(pane_id: &str) -> usize {
    pane_id
        .rsplit_once(":p")
        .and_then(|(_, number)| crate::workspace::decode_public_number(number))
        .unwrap_or(usize::MAX)
}

/// The metadata token in which an agent's host reports when the agent last did something, in
/// unix seconds. The `herdr-ago` ticker sets it next to the `$ago` label it is shown as.
const LAST_ACTIVE_TOKEN: &str = "last_active";

/// When each agent pane of `snapshot` last did something, in unix seconds, for the priority
/// sort: within a status the latest comes first. Unlike `state_change_seq` and the order the
/// client met the agents in, it means the same on every machine and outlives a restart.
///
/// An agent whose host reports no time is absent. So is a working agent: its time moves with
/// every report, which would reshuffle the working rows each minute. With `grouped`, a
/// subagent takes its caller's time, so a folded group sits where its caller's row belongs.
pub(super) fn last_active_times(
    snapshot: &ClientShellSnapshot,
    grouped: bool,
) -> HashMap<&str, u64> {
    let mut callers = HashMap::<&str, &crate::protocol::ClientShellAgent>::new();
    if grouped {
        for agent in &snapshot.agents {
            let caller = callers.entry(agent.workspace_id.as_str()).or_insert(agent);
            if pane_number(&agent.pane_id) < pane_number(&caller.pane_id) {
                *caller = agent;
            }
        }
    }
    snapshot
        .agents
        .iter()
        .filter(|agent| agent.agent_status != crate::api::schema::AgentStatus::Working)
        .filter_map(|agent| {
            let source = callers
                .get(agent.workspace_id.as_str())
                .copied()
                .unwrap_or(agent);
            let time = source
                .tokens
                .iter()
                .find(|(name, _)| name == LAST_ACTIVE_TOKEN)?
                .1
                .parse()
                .ok()?;
            Some((agent.pane_id.as_str(), time))
        })
        .collect()
}

pub(super) fn ordered_agent_pane_ids(
    snapshot: &ClientShellSnapshot,
    sort: crate::config::AgentPanelSortConfig,
) -> Vec<String> {
    if snapshot.agent_view_label.is_some() {
        return snapshot
            .agent_order
            .iter()
            .filter(|pane_id| {
                snapshot
                    .agents
                    .iter()
                    .any(|agent| agent.pane_id == pane_id.as_str())
            })
            .cloned()
            .collect();
    }
    let mut agents = snapshot.agents.iter().collect::<Vec<_>>();
    if sort == crate::config::AgentPanelSortConfig::Priority {
        let last_active = last_active_times(snapshot, true);
        agents.sort_by_key(|agent| {
            (
                !is_orchestrator(agent),
                std::cmp::Reverse(status_priority(agent.agent_status)),
                std::cmp::Reverse(last_active.get(agent.pane_id.as_str()).copied()),
                std::cmp::Reverse(agent.state_change_seq),
            )
        });
    }
    agents
        .into_iter()
        .map(|agent| agent.pane_id.clone())
        .collect()
}

pub(super) fn render_agent_panel(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    config: &ClientShellConfig,
    expanded_groups: &HashSet<String>,
    agent_scroll: &mut usize,
    hits: &mut ShellHitMap,
) {
    if !render_agent_panel_header(
        buffer,
        area,
        snapshot.agent_view_label.as_deref(),
        config,
        hits,
    ) {
        return;
    }

    let mut rows = agent_rows(snapshot, config, None);
    if snapshot.agent_view_label.is_none() {
        rows = group_subagents(rows, snapshot, expanded_groups);
    }
    render_agent_list(
        buffer,
        area,
        &rows,
        snapshot
            .agent_view_label
            .as_ref()
            .map(|_| " no matching agents"),
        config,
        agent_scroll,
        hits,
        |row| row.rows.len(),
        |buffer, rect, row, hits| {
            hits.agents.push((rect, row.pane_id.clone()));
            render_grouped_agent_row(buffer, rect, row, config, hits, &row.pane_id);
        },
    );
}

/// An agent row, indented when it is a subagent; a caller's row ends in a `▸ N` / `▾ N`
/// badge that folds or shows its subagents. `group_key` names the group in
/// `expanded_agent_groups`.
pub(super) fn render_grouped_agent_row(
    buffer: &mut Buffer,
    rect: Rect,
    row: &AgentRow,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
    group_key: &str,
) {
    let Some(group) = &row.group else {
        let indent = if row.subagent {
            SUBAGENT_INDENT.min(rect.width)
        } else {
            0
        };
        let inner = Rect::new(rect.x + indent, rect.y, rect.width - indent, rect.height);
        render_agent_row(buffer, inner, row, config, 0);
        render_row_marks(buffer, rect, row, &config.palette);
        return;
    };
    let badge = format!(
        " {} {}",
        if group.expanded { "▾" } else { "▸" },
        group.count
    );
    let width = (display_width(&badge) as u16).min(rect.width);
    render_agent_row(buffer, rect, row, config, width);
    render_row_marks(buffer, rect, row, &config.palette);
    let toggle = Rect::new(rect.right() - width, rect.y, width, 1);
    let color = if group.expanded {
        config.palette.overlay0
    } else {
        status_color(group.status, &config.palette)
    };
    put_text(
        buffer,
        toggle.x,
        toggle.y,
        toggle.width,
        &badge,
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    );
    hits.agent_group_toggles
        .push((toggle, group_key.to_owned()));
}

pub(super) fn render_agent_panel_header(
    buffer: &mut Buffer,
    area: Rect,
    agent_view_label: Option<&str>,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) -> bool {
    if area.height == 0 {
        return false;
    }
    put_text(
        buffer,
        area.x,
        area.y,
        area.width,
        &"─".repeat(area.width as usize),
        Style::default().fg(config.palette.surface_dim),
    );
    if area.height < 2 {
        return false;
    }
    put_text(
        buffer,
        area.x,
        area.y + 1,
        area.width,
        " agents",
        Style::default()
            .fg(config.palette.overlay0)
            .add_modifier(Modifier::BOLD),
    );
    let sort_label = agent_view_label.unwrap_or(match config.agent_panel_sort {
        crate::config::AgentPanelSortConfig::Spaces => "grouped",
        crate::config::AgentPanelSortConfig::Priority => "priority",
    });
    let sort_width = display_width(sort_label).min(area.width as usize) as u16;
    let sort_rect = Rect::new(
        area.right().saturating_sub(sort_width),
        area.y + 1,
        sort_width,
        1,
    );
    hits.agent_sort_toggle = if config.mouse_capture && agent_view_label.is_none() {
        sort_rect
    } else {
        Rect::default()
    };
    put_text(
        buffer,
        sort_rect.x,
        sort_rect.y,
        sort_rect.width,
        sort_label,
        Style::default()
            .fg(if agent_view_label.is_some() {
                config.palette.accent
            } else {
                config.palette.overlay0
            })
            .add_modifier(Modifier::BOLD),
    );
    true
}

pub(super) fn render_agent_list<T>(
    buffer: &mut Buffer,
    area: Rect,
    rows: &[T],
    empty_message: Option<&str>,
    config: &ClientShellConfig,
    agent_scroll: &mut usize,
    hits: &mut ShellHitMap,
    row_lines: impl Fn(&T) -> usize,
    mut render_row: impl FnMut(&mut Buffer, Rect, &T, &mut ShellHitMap),
) {
    let body = Rect::new(
        area.x,
        area.y.saturating_add(3),
        area.width,
        area.height.saturating_sub(3),
    );
    hits.agent_body = body;
    if body.is_empty() || rows.is_empty() {
        *agent_scroll = 0;
        if let Some(message) = empty_message.filter(|_| !body.is_empty()) {
            put_text(
                buffer,
                body.x,
                body.y,
                body.width,
                message,
                Style::default()
                    .fg(config.palette.overlay0)
                    .add_modifier(Modifier::DIM),
            );
        }
        return;
    }

    let row_heights = rows
        .iter()
        .map(|row| row_lines(row).max(1).min(u16::MAX as usize) as u16)
        .collect::<Vec<_>>();
    let gaps = rows
        .iter()
        .enumerate()
        .map(|(index, _)| {
            if index + 1 < rows.len() {
                config.agents.row_gap
            } else {
                0
            }
        })
        .collect::<Vec<_>>();
    let metrics =
        super::scroll::list_scroll_metrics(&row_heights, &gaps, body.height, *agent_scroll);
    hits.agent_max_scroll = metrics.max_offset_from_bottom;
    hits.agent_scroll_metrics = Some(metrics);
    *agent_scroll = metrics
        .max_offset_from_bottom
        .saturating_sub(metrics.offset_from_bottom);
    let show_scrollbar = metrics.max_offset_from_bottom > 0 && body.width > 1;
    let content_width = body.width.saturating_sub(u16::from(show_scrollbar));
    let mut y = body.y;
    for (index, row) in rows.iter().enumerate().skip(*agent_scroll) {
        let height = row_heights[index].min(body.height);
        if y.saturating_add(height) > body.bottom() {
            break;
        }
        let rect = Rect::new(body.x, y, content_width, height);
        render_row(buffer, rect, row, hits);
        y = y
            .saturating_add(height)
            .saturating_add(if index + 1 < rows.len() {
                config.agents.row_gap
            } else {
                0
            });
    }

    if show_scrollbar {
        let track = Rect::new(body.right().saturating_sub(1), body.y, 1, body.height);
        hits.agent_scrollbar = track;
        super::scroll::render_list_scrollbar(buffer, track, metrics, &config.palette);
    }
}

pub(super) fn agent_rows(
    snapshot: &ClientShellSnapshot,
    config: &ClientShellConfig,
    machine: Option<&str>,
) -> Vec<AgentRow> {
    ordered_agent_pane_ids(snapshot, config.agent_panel_sort)
        .into_iter()
        .filter_map(|pane_id| agent_row(snapshot, &pane_id, config, machine))
        .collect()
}

pub(super) fn agent_row(
    snapshot: &ClientShellSnapshot,
    pane_id: &str,
    config: &ClientShellConfig,
    machine: Option<&str>,
) -> Option<AgentRow> {
    let agent = snapshot
        .agents
        .iter()
        .find(|agent| agent.pane_id == pane_id)?;
    let workspace = snapshot
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id == agent.workspace_id)?;
    let tab = snapshot.tabs.iter().find(|tab| tab.tab_id == agent.tab_id);
    let pane = snapshot
        .panes
        .iter()
        .find(|pane| pane.pane_id == agent.pane_id);
    let tab_count = snapshot
        .tabs
        .iter()
        .filter(|candidate| candidate.workspace_id == agent.workspace_id)
        .count();
    let tab_label = tab
        .filter(|tab| tab_count > 1 || tab.custom_label)
        .map(|tab| tab.label.as_str());
    let agent_label = agent
        .display_agent
        .as_deref()
        .or(agent.name.as_deref())
        .or(agent.agent.as_deref())
        .or(agent.title.as_deref());
    let labels = agent
        .state_labels
        .iter()
        .cloned()
        .collect::<HashMap<_, _>>();
    let tokens = agent.tokens.iter().cloned().collect::<HashMap<_, _>>();
    let state_text = labels
        .get(status_text(agent.agent_status))
        .map(String::as_str)
        .unwrap_or_else(|| sidebar_status_text(agent.agent_status));
    let canonical_agent = agent
        .agent
        .as_deref()
        .and_then(crate::detect::parse_agent_label);
    let rows = crate::ui::sidebar_agent_rows(
        &config.agents,
        crate::ui::AgentTokenContext {
            machine,
            workspace: &workspace.label,
            tab: tab_label,
            pane: agent
                .title
                .as_deref()
                .or_else(|| pane.and_then(|pane| pane.label.as_deref())),
            agent_label,
            terminal_title: agent.terminal_title.as_deref(),
            terminal_title_stripped: agent.terminal_title_stripped.as_deref(),
            canonical_agent,
            tokens: &tokens,
        },
        state_text,
    );
    Some(AgentRow {
        pane_id: agent.pane_id.clone(),
        status: agent.agent_status,
        focused: agent.focused,
        rows,
        group: None,
        subagent: false,
        orchestrator: is_orchestrator(agent),
    })
}

/// Draws `row` in `rect`, leaving the last `first_line_reserve` columns of its first line
/// blank (a caller's badge goes there).
pub(super) fn render_agent_row(
    buffer: &mut Buffer,
    rect: Rect,
    row: &AgentRow,
    config: &ClientShellConfig,
    first_line_reserve: u16,
) {
    let palette = &config.palette;
    let row_style = match agent_row_background(row, palette) {
        Some(bg) => Style::default().bg(bg),
        None => Style::default(),
    };
    let name_style = if row.focused {
        Style::default()
            .fg(palette.text)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(palette.subtext0)
            .add_modifier(Modifier::BOLD)
    };
    let status_style = Style::default().fg(status_color(row.status, palette));
    let secondary = Style::default().fg(palette.overlay0);
    let icon = (
        status_icon(row.status, config.status_indicators),
        Style::default().fg(status_color(row.status, palette)),
    );
    let rows = if row.rows.is_empty() {
        vec![vec![crate::ui::ResolvedToken {
            kind: crate::ui::ResolvedTokenKind::StateIcon,
            style: Default::default(),
        }]]
    } else {
        row.rows.clone()
    };
    for (index, tokens) in rows.iter().take(rect.height as usize).enumerate() {
        // The orchestrator's title: the first line's text in green, over any configured colour.
        let title;
        let (tokens, name_style, secondary) = if row.orchestrator && index == 0 {
            title = tokens
                .iter()
                .cloned()
                .map(|mut token| {
                    if !matches!(
                        token.kind,
                        crate::ui::ResolvedTokenKind::StateIcon
                            | crate::ui::ResolvedTokenKind::StateText(_)
                    ) {
                        token.style.fg = None;
                    }
                    token
                })
                .collect::<Vec<_>>();
            (
                &title,
                name_style.fg(palette.green),
                secondary.fg(palette.green),
            )
        } else {
            (tokens, name_style, secondary)
        };
        let indent = if index == 0 { 1 } else { 3 };
        let width = if index == 0 {
            rect.width.saturating_sub(first_line_reserve)
        } else {
            rect.width
        };
        let mut spans = vec![ratatui::text::Span::raw(" ".repeat(indent))];
        spans.extend(crate::ui::resolved_token_spans(
            tokens,
            icon,
            status_style,
            name_style,
            secondary,
            secondary,
            palette,
            width.saturating_sub(indent as u16) as usize,
        ));
        Paragraph::new(Line::from(spans)).style(row_style).render(
            Rect::new(rect.x, rect.y + index as u16, rect.width, 1),
            buffer,
        );
    }
}

/// Fills a subagent's indent with its row background and draws `FOCUS_BAR` down the first
/// column of the focused row, so the bar lines up for callers and subagents alike.
fn render_row_marks(buffer: &mut Buffer, rect: Rect, row: &AgentRow, palette: &Palette) {
    let Some(bg) = agent_row_background(row, palette) else {
        return;
    };
    let lines = (row.rows.len().max(1) as u16).min(rect.height);
    let area = Rect::new(rect.x, rect.y, rect.width, lines);
    if row.subagent {
        let indent = SUBAGENT_INDENT.min(rect.width);
        buffer.set_style(
            Rect::new(rect.x, rect.y, indent, lines),
            Style::default().bg(bg),
        );
    }
    if row.focused {
        for y in area.top()..area.bottom() {
            put_text(
                buffer,
                rect.x,
                y,
                1,
                FOCUS_BAR,
                Style::default().bg(bg).fg(palette.accent),
            );
        }
    }
}

/// Drawn in the first column of every line of the focused agent row.
pub(super) const FOCUS_BAR: &str = "▌";

/// The focused row gets the selection background (plus `FOCUS_BAR`): `active_row_bg` alone
/// is too close to dark terminal backgrounds to spot. The orchestrator's row is always tinted
/// green, more strongly when focused.
pub(super) fn agent_row_background(row: &AgentRow, palette: &Palette) -> Option<Color> {
    let base = if palette.panel_bg == Color::Reset {
        palette.surface_dim
    } else {
        palette.panel_bg
    };
    if let (true, Color::Rgb(r, g, b), Color::Rgb(gr, gg, gb)) =
        (row.orchestrator, base, palette.green)
    {
        let amount = if row.focused { 0.34 } else { 0.18 };
        let (r, g, b) = crate::ui::mix_rgb((r, g, b), (gr, gg, gb), amount);
        return Some(Color::Rgb(r, g, b));
    }
    row.focused
        .then(|| super::sidebar::workspace_selection_background(palette))
}

fn put_text(buffer: &mut Buffer, x: u16, y: u16, width: u16, text: &str, style: Style) {
    for (offset, character) in text.chars().take(width as usize).enumerate() {
        if let Some(cell) = buffer.cell_mut((x + offset as u16, y)) {
            cell.set_char(character).set_style(style);
        }
    }
}

fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn sidebar_status_text(status: crate::api::schema::AgentStatus) -> &'static str {
    use crate::api::schema::AgentStatus;
    match status {
        AgentStatus::Blocked => "blocked",
        AgentStatus::Done => "done",
        AgentStatus::Working => "working",
        AgentStatus::Idle | AgentStatus::Unknown => "idle",
    }
}
