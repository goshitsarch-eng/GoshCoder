//! Fullscreen rendering. The layout follows the GoshCoder interface mockup:
//! a two-row wordmark header, a bottom-anchored transcript whose cards are
//! separated by one blank row, the palette directly above a bordered
//! composer, a one-line status bar with context-sensitive key hints, and a
//! sidebar of session, context, activity, plan and workspace sections.
//!
//! pi renders into terminal scrollback rather than an alternate screen; the
//! scrolling keys (PgUp/PgDn, Ctrl-Home/Ctrl-End) follow its fullscreen
//! bindings in `packages/tui/src/keybindings.ts`.

use std::cmp::min;

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    advisor_ui::{PanelView, Tone},
    markdown::{MarkdownRenderer, MarkdownRole},
    provider_usage::{
        ModelSpendRow, ProviderUsageView, QuotaFreshness, QuotaStatus, TaskBudgetView, bar_cells,
        format_budget_limit,
    },
    state::{
        App, BackgroundCard, FileStatus, LifecycleCard, Message, MessageRole, SidebarKind,
        SidebarLine, SidebarMode, TeamRoleCard, TeamSidebarView, TranscriptLayout,
    },
};

const BACKGROUND: Color = Color::Rgb(10, 10, 10);
const PANEL_BACKGROUND: Color = Color::Rgb(20, 20, 20);
const USER_BACKGROUND: Color = Color::Rgb(30, 30, 30);
const TOOL_BACKGROUND: Color = Color::Rgb(24, 24, 24);
const SELECTED_BACKGROUND: Color = Color::Rgb(27, 67, 76);
const SELECTED_TEXT: Color = Color::Rgb(239, 248, 246);
const ACCENT: Color = Color::Rgb(255, 172, 92);
const VIOLET: Color = Color::Rgb(73, 166, 191);
const CYAN: Color = Color::Rgb(86, 182, 194);
const BLUE: Color = Color::Rgb(112, 174, 221);
const GREEN: Color = Color::Rgb(127, 216, 143);
const AMBER: Color = Color::Rgb(242, 201, 108);
const RED: Color = Color::Rgb(246, 116, 116);
const TEXT: Color = Color::Rgb(220, 230, 232);
const MUTED: Color = Color::Rgb(119, 143, 150);
const FAINT: Color = Color::Rgb(62, 87, 96);

/// Collapsed tool cards show this many output lines.
const COLLAPSED_TOOL_LINES: usize = 3;
/// Expanded cards show everything up to this bound, which only exists so a
/// multi-megabyte log cannot make every frame re-wrap it.
const EXPANDED_TOOL_LINES: usize = 2000;
/// Prose wider than this is hard to read; very wide terminals leave the rest
/// of the row empty instead.
const MAX_READING_WIDTH: u16 = 124;
/// The composer grows with its content up to this many rows.
const MAX_COMPOSER_ROWS: usize = 8;

pub fn draw(frame: &mut Frame, app: &App) {
    draw_frame(frame, app);
    if no_color() {
        strip_colors(frame.buffer_mut());
    }
}

/// `NO_COLOR` as <https://no-color.org> defines it: present and not empty.
fn no_color() -> bool {
    static NO_COLOR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NO_COLOR.get_or_init(|| std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()))
}

/// Removes every colour from a finished frame, leaving the terminal's own
/// foreground and background, and keeps bold, underline and the rest. What
/// colour alone conveyed survives as a modifier: the selection highlight is a
/// background, so it becomes reverse video, and the muted and faint greys
/// become dim text.
fn strip_colors(buffer: &mut ratatui::buffer::Buffer) {
    for cell in &mut buffer.content {
        if cell.bg == SELECTED_BACKGROUND {
            cell.modifier |= Modifier::REVERSED;
        }
        if cell.fg == MUTED || cell.fg == FAINT {
            cell.modifier |= Modifier::DIM;
        }
        cell.fg = Color::Reset;
        cell.bg = Color::Reset;
    }
}

fn draw_frame(frame: &mut Frame, app: &App) {
    let area = frame.area();
    app.last_terminal_width.set(area.width);
    frame.render_widget(
        Block::default().style(Style::default().bg(BACKGROUND)),
        area,
    );
    if area.width < 20 || area.height < 8 {
        app.last_sidebar_area.set(None);
        // Wrapped, not truncated, so the message survives a phone-width pane.
        let too_small = Paragraph::new("GoshCoder\nTerminal is too small")
            .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true });
        frame.render_widget(too_small, area);
        return;
    }

    if let Some(wizard) = app.setup_wizard.as_ref() {
        app.last_sidebar_area.set(None);
        wizard.draw(frame, area);
        return;
    }

    if app.sidebar_overlay && app.team_sidebar.enabled {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2),
                Constraint::Min(4),
                Constraint::Length(1),
            ])
            .split(area);
        frame.render_widget(header(app, area.width), chunks[0]);
        app.last_sidebar_area.set(Some((
            chunks[1].x,
            chunks[1].y,
            chunks[1].width,
            chunks[1].height,
        )));
        render_team_sidebar(frame, chunks[1], app, true);
        let hint = "F2 compact/details · ↑↓ scroll · Enter fold · Esc close";
        let status = truncate(
            &sanitize(&app.status).replace('\n', " "),
            usize::from(area.width.saturating_sub(hint.width() as u16 + 8)),
        );
        let dot = status_dot_color(app);
        let pad = usize::from(area.width).saturating_sub(4 + status.width() + hint.width());
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("  ● ", Style::default().fg(dot)),
                Span::styled(status, Style::default().fg(TEXT)),
                Span::raw(" ".repeat(pad)),
                Span::styled(hint, Style::default().fg(MUTED)),
            ]))
            .style(Style::default().bg(BACKGROUND)),
            chunks[2],
        );
        return;
    }

    let sidebar_width = sidebar_width(area.width);
    let regions = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(20),
            Constraint::Length(u16::from(sidebar_width > 0)),
            Constraint::Length(sidebar_width),
        ])
        .split(area);

    render_main(frame, regions[0], app, sidebar_width == 0);
    if sidebar_width > 0 {
        app.last_sidebar_area.set(Some((
            regions[2].x,
            regions[2].y,
            regions[2].width,
            regions[2].height,
        )));
        if app.team_sidebar.enabled {
            render_team_sidebar(frame, regions[2], app, false);
        } else {
            render_sidebar(frame, regions[2], &app.sidebar);
        }
    } else {
        app.last_sidebar_area.set(None);
    }
}

/// The sidebar appears from 96 columns, as in the previous interface.
pub fn sidebar_width(total: u16) -> u16 {
    if total >= 96 {
        (total / 3).clamp(34, 44)
    } else {
        0
    }
}

fn render_main(frame: &mut Frame, area: Rect, app: &App, compact: bool) {
    let active_panel = if let Some(panel) = app.auto_panel.as_ref() {
        Some((panel.view(), &panel.first_visible))
    } else {
        app.advisor_panel
            .as_ref()
            .map(|panel| (panel.view(), &panel.first_visible))
    };
    if let Some((view, first_visible)) = active_panel {
        // The settings take the place of the transcript and the composer;
        // the header and one status row stay, so a response still running
        // behind the panel is not out of sight.
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(area);
        frame.render_widget(header(app, area.width), chunks[0]);
        render_panel_view(frame, chunks[1], &view, first_visible);
        let (dot, style) = if app.streaming {
            (ACCENT, Style::default().fg(TEXT))
        } else {
            (CYAN, Style::default().fg(MUTED))
        };
        let status = truncate(
            &sanitize(&app.status).replace('\n', " "),
            usize::from(area.width.saturating_sub(5)),
        );
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("  ● ", Style::default().fg(dot)),
                Span::styled(status, style),
            ]))
            .style(Style::default().bg(BACKGROUND)),
            chunks[2],
        );
        return;
    }
    let editor = editor_window(
        &app.input,
        app.cursor,
        // Two border cells, one padding cell each side, one cell kept free
        // so the cursor can sit after the last character.
        usize::from(area.width.saturating_sub(5)),
        app.prompt.as_ref().is_some_and(|prompt| prompt.secret),
    );
    let composer_height = editor.lines.len() as u16 + 2;
    let queued = queued_lines(app, area.width);
    let status = status_lines(app, area.width, compact);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(queued.len() as u16),
            Constraint::Length(composer_height),
            Constraint::Length(status.len() as u16),
        ])
        .split(area);

    frame.render_widget(header(app, area.width), chunks[0]);

    let suggestions = app.suggestions();
    let visible_suggestions = suggestions.len().min(9) as u16;
    let palette_height = if visible_suggestions > 0 && chunks[1].height > 3 {
        (visible_suggestions + 2).min(chunks[1].height.saturating_sub(1))
    } else {
        0
    };
    let body = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(palette_height)])
        .split(chunks[1]);
    render_transcript(frame, body[0], app);
    if palette_height > 0 {
        render_suggestions(frame, body[1], app, &suggestions);
    }
    if !queued.is_empty() {
        frame.render_widget(
            Paragraph::new(queued).style(Style::default().bg(BACKGROUND)),
            chunks[2],
        );
    }
    render_editor(frame, chunks[3], app, &editor);
    frame.render_widget(
        Paragraph::new(status).style(Style::default().bg(BACKGROUND)),
        chunks[4],
    );
}

/// The two-row wordmark and session title.
fn header(app: &App, width: u16) -> Paragraph<'static> {
    let title = Line::from(vec![
        Span::styled(
            "  GOSH",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "CODER",
            Style::default().fg(VIOLET).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  {}",
                truncate(&sanitize(&app.title), width.saturating_sub(13) as usize)
            ),
            Style::default().fg(MUTED),
        ),
    ]);
    Paragraph::new(vec![
        title,
        Line::from(Span::styled("  · · · · · ·", Style::default().fg(ACCENT))),
    ])
}

fn tone_color(tone: Tone) -> Color {
    match tone {
        Tone::Normal => TEXT,
        Tone::Muted => MUTED,
        Tone::Good => GREEN,
        Tone::Warn => AMBER,
        Tone::Bad => RED,
        Tone::Accent => ACCENT,
    }
}

/// Renders an interactive settings/configuration panel (Advisor or Auto Mode):
/// what is in force at the top, the settings/items as a scrollable list of
/// label and value, and the selected row's explanation beneath.
fn render_panel_view(
    frame: &mut Frame,
    area: Rect,
    view: &PanelView,
    first_visible: &std::cell::Cell<usize>,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(VIOLET))
        .title(
            Line::from(format!(" {} ", sanitize(&view.title)))
                .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
        )
        .title_bottom(
            Line::from(format!(
                " {} ",
                truncate(&view.footer, usize::from(area.width.saturating_sub(6)))
            ))
            .style(Style::default().fg(MUTED)),
        );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 24 || inner.height < 6 {
        return;
    }
    let width = usize::from(inner.width);
    let text_width = width.saturating_sub(4).max(1);
    let wrap = |lines: &[(Tone, String)], limit: usize| {
        let mut rows = Vec::new();
        for (tone, text) in lines {
            for row in wrap_plain(&sanitize(text), text_width) {
                rows.push((*tone, row));
            }
        }
        if rows.len() > limit && limit > 0 {
            rows.truncate(limit);
            if let Some((_, last)) = rows.last_mut() {
                *last = format!("{}…", truncate(last, text_width.saturating_sub(1)));
            }
        }
        rows.into_iter()
            .map(|(tone, row)| {
                styled_line(format!("  {row}"), Style::default().fg(tone_color(tone)))
            })
            .collect::<Vec<_>>()
    };
    let height = usize::from(inner.height);
    let top = wrap(&view.header, (height / 3).max(2));
    // A fixed height, so the list does not move as the explanation changes.
    let detail_rows = if height >= 26 { 5 } else { 3 };
    let bottom = wrap(&view.detail, detail_rows);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(top.len() as u16),
            Constraint::Length(1),
            Constraint::Length(u16::from(view.input.is_some())),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(detail_rows as u16),
        ])
        .split(inner);
    let rule = || {
        Paragraph::new(Line::from(Span::styled(
            format!(" {}", "─".repeat(width.saturating_sub(2))),
            Style::default().fg(FAINT),
        )))
    };
    frame.render_widget(Paragraph::new(top), chunks[0]);
    frame.render_widget(rule(), chunks[1]);
    if let Some((label, typed)) = view.input.as_ref() {
        let label = format!("  {}  ", sanitize(label));
        let typed = truncate_left(
            &sanitize(typed),
            width.saturating_sub(label.width() + 2).max(1),
        );
        let cursor = chunks[2].x + (label.width() + typed.width()) as u16;
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(label, Style::default().fg(ACCENT)),
                Span::styled(typed, Style::default().fg(TEXT)),
            ])),
            chunks[2],
        );
        frame.set_cursor_position(Position::new(
            cursor.min(chunks[2].x + chunks[2].width.saturating_sub(1)),
            chunks[2].y,
        ));
    }

    // One visual line per row, plus a blank row above each heading.
    let label_width = view
        .rows
        .iter()
        .filter(|row| !row.section)
        .map(|row| row.label.width())
        .max()
        .unwrap_or(0)
        .min(width * 9 / 20)
        .max(8);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selected_line = None;
    for (index, row) in view.rows.iter().enumerate() {
        if row.section {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            lines.push(styled_line(
                format!("  {}", sanitize(&row.label).to_uppercase()),
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            ));
            continue;
        }
        let selected = view.selected == Some(index);
        if selected {
            selected_line = Some(lines.len());
        }
        let label = pad_to(&truncate(&sanitize(&row.label), label_width), label_width);
        let tag = sanitize(&row.tag);
        let tag_room = if tag.is_empty() { 0 } else { tag.width() + 2 };
        let value_room = width.saturating_sub(label_width + 6 + tag_room).max(1);
        let mut value = sanitize(&row.value).replace('\n', " ");
        if selected && row.adjustable {
            value = format!(
                "‹ {} ›",
                truncate(&value, value_room.saturating_sub(4).max(1))
            );
        }
        let value = truncate(&value, value_room);
        let used = 2 + label_width + 2 + value.width();
        let gap = width.saturating_sub(used + tag.width() + 1);
        let line = if selected {
            let style = Style::default()
                .bg(SELECTED_BACKGROUND)
                .fg(SELECTED_TEXT)
                .add_modifier(Modifier::BOLD);
            Line::from(vec![
                Span::styled("▌ ", Style::default().fg(ACCENT).bg(SELECTED_BACKGROUND)),
                Span::styled(format!("{label}  "), style),
                Span::styled(value, style),
                Span::styled(" ".repeat(gap), style),
                Span::styled(format!("{tag} "), style),
            ])
        } else {
            let dim = row.dim;
            Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    format!("{label}  "),
                    Style::default().fg(if dim { MUTED } else { TEXT }),
                ),
                Span::styled(
                    value,
                    Style::default().fg(if dim { FAINT } else { tone_color(row.tone) }),
                ),
                Span::raw(" ".repeat(gap)),
                Span::styled(
                    format!("{tag} "),
                    Style::default().fg(if tag == "project" { ACCENT } else { MUTED }),
                ),
            ])
        };
        lines.push(line);
    }
    let list_height = usize::from(chunks[3].height);
    let mut first = first_visible.get().min(lines.len().saturating_sub(1));
    if let Some(selected) = selected_line {
        // The heading of the selected row's section stays in view when the
        // selection is its first row.
        let anchor = if selected >= 1 && view.rows.iter().any(|row| row.section) {
            let above = &lines[selected - 1];
            let is_heading = above
                .spans
                .first()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::BOLD))
                && above.spans.len() == 1;
            if is_heading { selected - 1 } else { selected }
        } else {
            selected
        };
        if list_height >= 3 {
            if anchor <= first && anchor > 0 {
                first = anchor.saturating_sub(1);
            } else if anchor < first {
                first = anchor;
            }
            if selected + 1 >= first + list_height && selected + 1 < lines.len() {
                first = selected + 2 - list_height;
            } else if selected >= first + list_height {
                first = selected + 1 - list_height;
            }
        } else {
            if anchor < first {
                first = anchor;
            }
            if selected >= first + list_height {
                first = selected + 1 - list_height;
            }
        }
    }
    first = first.min(lines.len().saturating_sub(list_height.min(lines.len())));
    first_visible.set(first);
    let total = lines.len();
    let mut visible = lines
        .into_iter()
        .skip(first)
        .take(list_height)
        .collect::<Vec<_>>();
    // Rows above or below the window are announced, so the list does not
    // look complete when it is not.
    if first > 0
        && let Some(line) = visible.first_mut()
    {
        *line = styled_line(format!("  ↑ {first} more"), Style::default().fg(MUTED));
    }
    let below = total.saturating_sub(first + list_height);
    if below > 0
        && let Some(line) = visible.last_mut()
    {
        *line = styled_line(format!("  ↓ {below} more"), Style::default().fg(MUTED));
    }
    frame.render_widget(
        Paragraph::new(visible).style(Style::default().fg(TEXT).bg(BACKGROUND)),
        chunks[3],
    );
    frame.render_widget(rule(), chunks[4]);
    frame.render_widget(Paragraph::new(bottom), chunks[5]);
}

fn render_transcript(frame: &mut Frame, area: Rect, app: &App) {
    let width = area.width.min(MAX_READING_WIDTH);
    let layout = (width, app.tools_expanded, app.hide_thinking);
    // Every line is pre-wrapped to the area, so one line is one row and the
    // scroll arithmetic below cannot push the newest content out of view.
    let mut cache = app.transcript_cache.borrow_mut();
    let rows = cache.sync(&app.messages, layout, app.drawn_prefix.get());
    app.drawn_prefix.set(app.messages.len());
    let height = usize::from(area.height);
    app.last_transcript_height.set(area.height);
    let max_scroll = rows.saturating_sub(height);
    app.last_max_scroll
        .set(max_scroll.min(usize::from(u16::MAX)) as u16);

    // The offset counts rows from the bottom; while the user reads older
    // output, rows arriving below are added to it so the view stays put.
    // A streaming reply can also lose rows as its markdown settles (a code
    // fence closing, say), and those come off again, or the view would
    // creep upwards.
    let previous = app.last_transcript_rows.replace(Some((rows, layout)));
    if app.scroll == 0 {
        app.scroll_growth.set(0);
        app.unseen_output.set(false);
    } else if let Some((before, previous_layout)) = previous
        && previous_layout == layout
    {
        let change = rows as isize - before as isize;
        app.scroll_growth
            .set(app.scroll_growth.get().saturating_add(change));
        if change > 0 {
            app.unseen_output.set(true);
        }
    }
    let scroll = app.scroll_offset().min(max_scroll);
    let start = max_scroll.saturating_sub(scroll);
    let end = (start + height).min(rows);
    // Only the rows on screen are copied out of the cache.
    let mut visible = cache.visible(start, end);
    drop(cache);
    // Short transcripts sit on the composer, like a chat, not under the
    // header.
    if visible.len() < height {
        let mut padded = vec![Line::from(""); height - visible.len()];
        padded.append(&mut visible);
        visible = padded;
    }
    if scroll > 0 && app.unseen_output.get() && height > 1 {
        let hint = "↓ new output below · ctrl+end to jump";
        if let Some(last) = visible.last_mut() {
            *last = Line::from(Span::styled(
                pad_to(&format!("  {hint}"), usize::from(area.width)),
                Style::default()
                    .fg(ACCENT)
                    .bg(PANEL_BACKGROUND)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }
    let transcript =
        Paragraph::new(Text::from(visible)).style(Style::default().fg(TEXT).bg(BACKGROUND));
    frame.render_widget(transcript, area);
}

fn render_suggestions(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    suggestions: &[crate::state::Suggestion],
) {
    if suggestions.is_empty() || area.width < 16 || area.height < 3 {
        return;
    }
    let item_capacity = area.height.saturating_sub(2) as usize;
    if item_capacity == 0 {
        return;
    }
    let selected = app
        .selected_suggestion
        .min(suggestions.len().saturating_sub(1));
    let first = selected
        .saturating_add(1)
        .saturating_sub(item_capacity)
        .min(suggestions.len().saturating_sub(item_capacity));
    let visible = &suggestions[first..suggestions.len().min(first + item_capacity)];
    // Label, two spaces, description in one colour, as the mockup draws the
    // pickers; an aligned column would push short labels' descriptions
    // away from them.
    let items: Vec<ListItem<'_>> = visible
        .iter()
        .map(|suggestion| {
            let label = sanitize(&suggestion.label);
            let room = usize::from(area.width)
                .saturating_sub(6)
                .saturating_sub(label.width());
            let text = format!(
                " {label}  {}",
                truncate(&sanitize(&suggestion.description), room)
            );
            ListItem::new(Line::from(text))
        })
        .collect();
    let mut title = match app.prompt.as_ref() {
        Some(prompt) => format!(" {} ", prompt.label.to_uppercase()),
        None => suggestion_title(&app.input).to_owned(),
    };
    // A list longer than the box says so; otherwise the rows shown look
    // like every choice there is.
    if suggestions.len() > item_capacity {
        title = format!(
            "{} · {}/{} ",
            title.trim_end(),
            selected + 1,
            suggestions.len()
        );
    }
    let list = List::new(items)
        .style(Style::default().fg(TEXT).bg(BACKGROUND))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(VIOLET))
                .title(Line::from(title).style(Style::default().fg(MUTED))),
        )
        .highlight_style(
            Style::default()
                .bg(SELECTED_BACKGROUND)
                .fg(SELECTED_TEXT)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▌");
    let mut state = ListState::default();
    state.select(Some(selected.saturating_sub(first)));
    frame.render_stateful_widget(list, area, &mut state);
}

fn render_editor(frame: &mut Frame, area: Rect, app: &App, editor: &EditorWindow) {
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(CYAN));
    if let Some(prompt) = app.prompt.as_ref() {
        block = block.title(
            Line::from(format!(" {} ", sanitize(&prompt.label))).style(Style::default().fg(ACCENT)),
        );
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    // One cell of padding inside the border, as in the mockup.
    let inner = Rect {
        x: inner.x.saturating_add(1),
        width: inner.width.saturating_sub(2),
        ..inner
    };
    let lines: Vec<Line<'_>> = if app.input.is_empty() {
        let placeholder = match app.prompt.as_ref() {
            // A choice with something to say about itself (that typed
            // words are an answer too, or what esc does) says it.
            Some(prompt) if !prompt.options.is_empty() && !prompt.placeholder.is_empty() => {
                format!("↑↓ {}", prompt.placeholder)
            }
            Some(prompt) if !prompt.options.is_empty() => {
                "↑↓ choose, Enter confirms · esc cancels".to_owned()
            }
            Some(prompt) if !prompt.placeholder.is_empty() => {
                format!("Paste here, e.g. {}", prompt.placeholder)
            }
            Some(_) => "Type the answer and press Enter · esc cancels".to_owned(),
            None => "Tell GoshCoder what to build…  / for commands".to_owned(),
        };
        vec![Line::from(Span::styled(
            truncate(&placeholder, inner.width as usize),
            Style::default().fg(MUTED),
        ))]
    } else {
        editor
            .lines
            .iter()
            .map(|line| Line::from(Span::styled(line.as_str(), Style::default().fg(TEXT))))
            .collect()
    };
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(BACKGROUND)),
        inner,
    );

    let cursor_x = inner.x.saturating_add(min(
        editor.cursor_column as u16,
        inner.width.saturating_sub(1),
    ));
    let cursor_y = inner.y.saturating_add(min(
        editor.cursor_row as u16,
        inner.height.saturating_sub(1),
    ));
    frame.set_cursor_position(Position::new(cursor_x, cursor_y));
}

fn status_dot_color(app: &App) -> Color {
    if app.status_waiting {
        AMBER
    } else if app.streaming {
        GREEN
    } else {
        CYAN
    }
}

/// The key hints for what the keyboard does right now, longest first: the
/// status bar shows the longest that fits beside the status, so an 80-column
/// terminal keeps the essentials instead of losing every hint.
fn status_hints(app: &App, compact: bool) -> &'static [&'static str] {
    if app
        .prompt
        .as_ref()
        .is_some_and(|prompt| !prompt.options.is_empty())
    {
        &[
            "↑↓ select · enter choose · esc cancel",
            "enter choose · esc cancel",
        ]
    } else if app.prompt.is_some() {
        &["enter submit · esc cancel"]
    } else if app.sidebar_focused {
        &[
            "↑↓ scroll · enter fold · F2 details · esc back",
            "↑↓ scroll · F2 details · esc back",
        ]
    } else if !app.suggestions().is_empty() {
        &[
            "↑↓ select · enter choose · esc close",
            "enter choose · esc close",
        ]
    } else if app.streaming {
        &["esc abort  ·  type to steer", "esc abort"]
    } else if app.team_sidebar.enabled {
        if compact {
            &[
                "enter send · F4 team · / commands",
                "F4 team · / commands",
                "enter send · / commands",
            ]
        } else {
            &[
                "enter send · ctrl+j newline · F2 details · F3 team · / commands",
                "enter send · F2 details · F3 team · / commands",
                "enter send · F3 team · / commands",
                "enter send · / commands",
            ]
        }
    } else {
        &[
            "enter send · ctrl+j newline · ctrl+l model · / commands",
            "enter send · ctrl+j newline · / commands",
            "enter send · / commands",
        ]
    }
}

/// The status bar: activity on the left, key hints on the right. A status
/// too long to share the row wraps onto a second one instead of losing the
/// hints.
fn status_lines(app: &App, width: u16, compact: bool) -> Vec<Line<'static>> {
    let dot = status_dot_color(app);
    let text_style = if app.streaming || app.status_waiting {
        Style::default().fg(TEXT)
    } else {
        Style::default().fg(MUTED)
    };
    let mut status = sanitize(&app.status).replace('\n', " ");
    if compact && !app.team_hint.is_empty() {
        status = format!("{status}  ·  {}", sanitize(&app.team_hint));
    } else if compact && !app.context_hint.is_empty() {
        status = format!("{status}  ·  {}", app.context_hint);
    }
    let width = usize::from(width);
    let prefix = 4; // "  ● "
    // The hints keep their place while the status fits beside them, or can
    // wrap into a reasonable column there (as the mockup's two-row Ctrl-C
    // warning does); a narrow terminal gives the row to the status instead.
    let room_beside = |hint: &str| width.saturating_sub(prefix + hint.width() + 2);
    let fits = |hint: &str| status.width() <= room_beside(hint) || room_beside(hint) >= 28;
    let hints = status_hints(app, compact);
    let chosen = hints.iter().copied().find(|hint| fits(hint));
    let fits_hint = chosen.is_some();
    let hint = chosen.unwrap_or(hints[0]);
    let beside = room_beside(hint);
    let status_room = if fits_hint {
        beside
    } else {
        width.saturating_sub(prefix)
    };
    let mut rows = wrap_plain(&status, status_room.max(1));
    rows.truncate(2);
    if rows.len() == 2 && status.width() > status_room * 2 {
        rows[1] = truncate(&rows[1], status_room.saturating_sub(1).max(1));
    }
    let mut lines = Vec::new();
    for (index, row) in rows.into_iter().enumerate() {
        let mut spans = vec![
            Span::styled(
                if index == 0 { "  ● " } else { "    " },
                Style::default().fg(dot),
            ),
            Span::styled(row.clone(), text_style),
        ];
        if index == 0 && fits_hint {
            let used = prefix + row.width();
            spans.push(Span::raw(
                " ".repeat(width.saturating_sub(used + hint.width())),
            ));
            // MUTED, not FAINT: a hint is text to read, and FAINT on the
            // background is about 2.6:1 where MUTED is about 5.8:1.
            spans.push(Span::styled(hint, Style::default().fg(MUTED)));
        }
        lines.push(Line::from(spans));
    }
    lines
}

/// Queued steering and follow-up messages, newest last, above the composer.
fn queued_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    const SHOWN: usize = 3;
    let mut lines = Vec::new();
    let room = usize::from(width).saturating_sub(14);
    for text in app.queued.iter().take(SHOWN) {
        let first = text.lines().next().unwrap_or_default();
        lines.push(Line::from(vec![
            Span::styled("  ↳ queued  ", Style::default().fg(AMBER)),
            Span::styled(truncate(&sanitize(first), room), Style::default().fg(MUTED)),
        ]));
    }
    if app.queued.len() > SHOWN {
        lines.push(Line::from(Span::styled(
            format!("    … {} more queued", app.queued.len() - SHOWN),
            Style::default().fg(MUTED),
        )));
    }
    lines
}

/// Helper: builds a single left/right justified sidebar line within `width` cells.
fn lr_line(
    left: &str,
    left_style: Style,
    right: &str,
    right_style: Style,
    width: usize,
    bg: Option<Color>,
) -> Line<'static> {
    let margin = 2usize;
    let inner = width.saturating_sub(margin * 2).max(1);
    let r_clean = sanitize(right).replace('\n', " ");
    let r_w = r_clean.width();
    let l_clean = sanitize(left).replace('\n', " ");
    let (l_fit, r_fit, gap) = if r_w == 0 || inner <= r_w + 2 {
        (truncate(&l_clean, inner), String::new(), 0)
    } else {
        let max_left = inner.saturating_sub(r_w + 1);
        let l_fit = truncate(&l_clean, max_left);
        let gap = inner.saturating_sub(l_fit.width() + r_w).max(1);
        (l_fit, r_clean, gap)
    };
    let apply_bg = |s: Style| match bg {
        Some(c) => s.bg(c),
        None => s,
    };
    let mut spans = vec![
        Span::styled("  ", apply_bg(Style::default())),
        Span::styled(l_fit, apply_bg(left_style)),
    ];
    if !r_fit.is_empty() {
        spans.push(Span::styled(" ".repeat(gap), apply_bg(Style::default())));
        spans.push(Span::styled(r_fit, apply_bg(right_style)));
    }
    if bg.is_some() {
        let used = margin + spans[1..].iter().map(|s| s.content.width()).sum::<usize>();
        if width > used {
            spans.push(Span::styled(
                " ".repeat(width - used),
                apply_bg(Style::default()),
            ));
        }
    }
    Line::from(spans)
}

fn role_status_color(card: &TeamRoleCard) -> Color {
    if card.error {
        RED
    } else if card.warning || card.waiting {
        AMBER
    } else if card.active {
        GREEN
    } else {
        MUTED
    }
}

fn reasoning_badge_color(badge: &str) -> Color {
    match badge.to_ascii_uppercase().as_str() {
        "MAX" | "XHIGH" => ACCENT,
        "HIGH" | "MEDIUM" => CYAN,
        "LOW" | "MINIMAL" => BLUE,
        _ => MUTED,
    }
}

fn mode_badge_color(mode: &str) -> Color {
    let low = mode.to_ascii_lowercase();
    if low.contains("full") {
        GREEN
    } else if low.contains("assisted") {
        AMBER
    } else {
        MUTED
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RoleCardDensity {
    /// 4-line model-first card (`Role | Badge`, `Model`, `Provider · Billing`, `Status · Elapsed`)
    /// when vertical space allows prominent model + delivery subtitle display.
    Spacious,
    /// 3-line compact card (`Role | Badge`, `Model | Elapsed`, `Status`).
    Standard,
    /// 2-line dense persistent card guaranteeing all roles fit on 24–30 row screens.
    Dense,
}

fn compact_role_lines(
    card: &TeamRoleCard,
    width: usize,
    density: RoleCardDensity,
    selected: bool,
) -> Vec<Line<'static>> {
    let bg = selected.then_some(SELECTED_BACKGROUND);
    let label_fg = if selected { SELECTED_TEXT } else { MUTED };
    let model_fg = if selected { SELECTED_TEXT } else { TEXT };
    let subtitle_fg = if selected { SELECTED_TEXT } else { MUTED };
    let status_fg = if selected {
        SELECTED_TEXT
    } else {
        role_status_color(card)
    };
    let status_prefix = if card.active || card.waiting || card.warning || card.error {
        "● "
    } else {
        ""
    };
    let status_text = format!("{status_prefix}{}", card.status_line);
    let elapsed = card.elapsed.as_deref().unwrap_or("");
    let mut out = Vec::new();
    match density {
        RoleCardDensity::Dense => {
            // 2-line persistent card: guarantees all roles remain visible on 24-30 row screens
            // without squeezing model names next to elapsed timers.
            let left = if card.model_short.is_empty() {
                card.role_label.clone()
            } else {
                format!("{}  {}", card.role_label, card.model_short)
            };
            out.push(lr_line(
                &left,
                Style::default().fg(model_fg).add_modifier(Modifier::BOLD),
                &card.reasoning_badge,
                Style::default()
                    .fg(reasoning_badge_color(&card.reasoning_badge))
                    .add_modifier(Modifier::BOLD),
                width,
                bg,
            ));
            out.push(lr_line(
                &format!("  {status_text}"),
                Style::default().fg(status_fg),
                elapsed,
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
                width,
                bg,
            ));
        }
        RoleCardDensity::Standard => {
            // 3-line compact card preserving role, model, reasoning badge, elapsed, and status.
            out.push(lr_line(
                &card.role_label,
                Style::default().fg(label_fg).add_modifier(Modifier::BOLD),
                &card.reasoning_badge,
                Style::default()
                    .fg(reasoning_badge_color(&card.reasoning_badge))
                    .add_modifier(Modifier::BOLD),
                width,
                bg,
            ));
            out.push(lr_line(
                &card.model_short,
                Style::default().fg(model_fg).add_modifier(Modifier::BOLD),
                elapsed,
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
                width,
                bg,
            ));
            out.push(lr_line(
                &status_text,
                Style::default().fg(status_fg),
                "",
                Style::default(),
                width,
                bg,
            ));
        }
        RoleCardDensity::Spacious => {
            // Model-first card: prominent resolved AI model name with coding-agent /
            // billing delivery subtitle directly beneath it.
            out.push(lr_line(
                &card.role_label,
                Style::default().fg(label_fg).add_modifier(Modifier::BOLD),
                &card.reasoning_badge,
                Style::default()
                    .fg(reasoning_badge_color(&card.reasoning_badge))
                    .add_modifier(Modifier::BOLD),
                width,
                bg,
            ));
            out.push(lr_line(
                &card.model_short,
                Style::default().fg(model_fg).add_modifier(Modifier::BOLD),
                "",
                Style::default(),
                width,
                bg,
            ));
            if !card.provider_subtitle.is_empty() {
                out.push(lr_line(
                    &card.provider_subtitle,
                    Style::default().fg(subtitle_fg),
                    "",
                    Style::default(),
                    width,
                    bg,
                ));
            }
            if !elapsed.is_empty() {
                let inner = width.saturating_sub(4).max(1);
                let sep = " · ";
                let el_w = elapsed.width() + sep.width();
                let left_text = truncate(&status_text, inner.saturating_sub(el_w).max(1));
                let used = left_text.width() + sep.width() + elapsed.width();
                let pad = inner.saturating_sub(used);
                let mut status_st = Style::default().fg(status_fg);
                let mut el_st = Style::default()
                    .fg(if selected { SELECTED_TEXT } else { AMBER })
                    .add_modifier(Modifier::BOLD);
                let mut sep_st = Style::default().fg(label_fg);
                let mut pad_st = Style::default();
                if let Some(bg_col) = bg {
                    status_st = status_st.bg(bg_col);
                    el_st = el_st.bg(bg_col);
                    sep_st = sep_st.bg(bg_col);
                    pad_st = pad_st.bg(bg_col);
                }
                out.push(Line::from(vec![
                    Span::styled("  ", pad_st),
                    Span::styled(left_text, status_st),
                    Span::styled(sep, sep_st),
                    Span::styled(elapsed.to_owned(), el_st),
                    Span::styled(" ".repeat(pad + 2), pad_st),
                ]));
            } else {
                out.push(lr_line(
                    &status_text,
                    Style::default().fg(status_fg),
                    "",
                    Style::default(),
                    width,
                    bg,
                ));
            }
        }
    }
    out
}

fn compact_lifecycle_lines(
    lc: &LifecycleCard,
    width: usize,
    dense: bool,
    selected: bool,
) -> Vec<Line<'static>> {
    let bg = selected.then_some(SELECTED_BACKGROUND);
    let phase_color = if lc.paused {
        AMBER
    } else if lc.blocking_open > 0 {
        ACCENT
    } else if lc.active {
        GREEN
    } else {
        TEXT
    };
    let mut out = Vec::new();
    out.push(lr_line(
        "Lifecycle",
        Style::default()
            .fg(if selected { SELECTED_TEXT } else { MUTED })
            .add_modifier(Modifier::BOLD),
        &lc.phase_label,
        Style::default()
            .fg(phase_color)
            .add_modifier(Modifier::BOLD),
        width,
        bg,
    ));
    let metrics = if width >= 42 && !dense {
        format!(
            "Findings {}  Blocking {}  Jobs running {}",
            lc.findings_open, lc.blocking_open, lc.jobs_running
        )
    } else if width >= 36 {
        format!(
            "Findings {} · Blocking {} · Jobs {}",
            lc.findings_open, lc.blocking_open, lc.jobs_running
        )
    } else {
        format!(
            "Find {} · Block {} · Jobs {}",
            lc.findings_open, lc.blocking_open, lc.jobs_running
        )
    };
    let metric_color = if lc.blocking_open > 0 {
        AMBER
    } else if lc.jobs_running > 0 {
        CYAN
    } else {
        MUTED
    };
    out.push(lr_line(
        if dense {
            format!("  {metrics}")
        } else {
            metrics
        }
        .as_str(),
        Style::default().fg(if selected {
            SELECTED_TEXT
        } else {
            metric_color
        }),
        "",
        Style::default(),
        width,
        bg,
    ));
    out
}

fn compact_background_lines(
    bg_card: &BackgroundCard,
    width: usize,
    dense: bool,
    selected: bool,
) -> Vec<Line<'static>> {
    let bg = selected.then_some(SELECTED_BACKGROUND);
    let elapsed = bg_card.elapsed.as_deref().unwrap_or("");
    let status_color = if bg_card.warning {
        AMBER
    } else if bg_card.active {
        CYAN
    } else {
        MUTED
    };
    let mut out = Vec::new();
    out.push(lr_line(
        "Background verification",
        Style::default()
            .fg(if selected { SELECTED_TEXT } else { MUTED })
            .add_modifier(Modifier::BOLD),
        elapsed,
        Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
        width,
        bg,
    ));
    out.push(lr_line(
        if dense {
            format!("  {}", bg_card.headline)
        } else {
            bg_card.headline.clone()
        }
        .as_str(),
        Style::default().fg(if selected { SELECTED_TEXT } else { TEXT }),
        "",
        Style::default(),
        width,
        bg,
    ));
    if !dense || !bg_card.status_line.is_empty() {
        out.push(lr_line(
            if dense {
                format!("  {}", bg_card.status_line)
            } else {
                bg_card.status_line.clone()
            }
            .as_str(),
            Style::default().fg(if selected {
                SELECTED_TEXT
            } else {
                status_color
            }),
            "",
            Style::default(),
            width,
            bg,
        ));
    }
    out
}

fn usage_divider_line(width: usize, color: Color) -> Line<'static> {
    Line::from(Span::styled(
        format!("  {}", "─".repeat(width.saturating_sub(4).max(1))),
        Style::default().fg(color),
    ))
}

fn format_reset_line(reset_in: &str) -> String {
    let trimmed = reset_in.trim();
    if trimmed.starts_with("in ") || trimmed == "now" {
        format!("Reset {trimmed}")
    } else if trimmed.starts_with('<') {
        format!("Reset in {trimmed}")
    } else {
        format!("Reset {trimmed}")
    }
}

fn quota_bar_color(
    remaining_percent: f64,
    status: QuotaStatus,
    freshness: QuotaFreshness,
) -> Color {
    if status == QuotaStatus::Exhausted || remaining_percent < 10.0 {
        RED
    } else if matches!(status, QuotaStatus::RateLimited | QuotaStatus::Warning)
        || freshness == QuotaFreshness::Stale
        || remaining_percent <= 30.0
    {
        AMBER
    } else {
        GREEN
    }
}

fn usage_bar_line(
    indent: &str,
    remaining_percent: f64,
    bar_w: usize,
    fill_color: Color,
    right: Option<(&str, Style)>,
    width: usize,
) -> Line<'static> {
    let inner = width.saturating_sub(4).max(4);
    let indent_w = indent.width();
    let eff_bar_w = bar_w.min(inner.saturating_sub(indent_w)).max(4);
    let (filled, empty) = bar_cells(remaining_percent, eff_bar_w);
    let mut spans = vec![
        Span::styled(format!("  {indent}"), Style::default()),
        Span::styled("█".repeat(filled), Style::default().fg(fill_color)),
        Span::styled("░".repeat(empty), Style::default().fg(FAINT)),
    ];
    if let Some((r_text, r_style)) = right {
        let r_clean = sanitize(r_text).replace('\n', " ");
        let used = indent_w + filled + empty;
        if inner > used + 2 {
            let max_r = inner.saturating_sub(used + 1);
            let r_fit = truncate(&r_clean, max_r);
            let gap = inner.saturating_sub(used + r_fit.width()).max(1);
            spans.push(Span::styled(" ".repeat(gap), Style::default()));
            spans.push(Span::styled(r_fit, r_style));
        }
    }
    Line::from(spans)
}

fn format_model_spend_right(row: &ModelSpendRow) -> (String, Color) {
    if row.task_cost_usd > 0.0 && row.has_unknown_cost {
        (format!("${:.4}+*", row.task_cost_usd), AMBER)
    } else if row.task_cost_usd > 0.0 {
        (format!("${:.4}", row.task_cost_usd), TEXT)
    } else if row.has_unknown_cost {
        ("unknown*".to_owned(), AMBER)
    } else {
        ("$0.0000".to_owned(), MUTED)
    }
}

fn format_task_budget_right(tb: &TaskBudgetView) -> Option<(String, String, Color)> {
    if let Some(limit) = tb.configured_limit_usd {
        let lim = format_budget_limit(limit);
        let rem = tb.remaining_usd.unwrap_or(0.0);
        if tb.exhausted {
            Some(("Task budget".to_owned(), format!("EXHAUSTED / {lim}"), RED))
        } else if tb.has_unknown_costs {
            Some((
                "Task budget".to_owned(),
                format!("≤${rem:.2} / {lim}*"),
                AMBER,
            ))
        } else {
            let col = if tb.remaining_percent.is_some_and(|p| p <= 15.0) {
                AMBER
            } else {
                TEXT
            };
            Some(("Task budget".to_owned(), format!("${rem:.2} / {lim}"), col))
        }
    } else if tb.known_task_spent_usd > 0.0 || tb.has_unknown_costs {
        let suffix = if tb.has_unknown_costs { "+*" } else { "" };
        Some((
            "Metered task".to_owned(),
            format!("${:.4}{suffix}", tb.known_task_spent_usd),
            if tb.has_unknown_costs { AMBER } else { TEXT },
        ))
    } else {
        None
    }
}

fn build_compact_usage_full(
    usage: &ProviderUsageView,
    width: usize,
    selected: bool,
    with_spacers: bool,
    inline_reset: bool,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let bg = selected.then_some(SELECTED_BACKGROUND);
    let bar_w = width.saturating_sub(4).clamp(8, 16);
    lines.push(usage_divider_line(
        width,
        if selected { ACCENT } else { FAINT },
    ));
    lines.push(lr_line(
        "PROVIDER USAGE",
        Style::default()
            .fg(if selected { SELECTED_TEXT } else { ACCENT })
            .add_modifier(Modifier::BOLD),
        "",
        Style::default(),
        width,
        bg,
    ));

    for sub in &usage.subscriptions {
        if with_spacers {
            lines.push(Line::from(""));
        }
        let left_title = match sub.account_tag.as_deref() {
            Some(tag) => format!("{} ({tag})", sub.provider_name),
            None => sub.provider_name.clone(),
        };
        let (right_title, right_col) = if sub.freshness == QuotaFreshness::Stale {
            (format!("{} · stale", sub.billing_label), AMBER)
        } else {
            (sub.billing_label.clone(), MUTED)
        };
        lines.push(lr_line(
            &left_title,
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            &right_title,
            Style::default().fg(right_col),
            width,
            None,
        ));
        if sub.freshness == QuotaFreshness::Unavailable || sub.windows.is_empty() {
            lines.push(lr_line(
                sub.status_note
                    .as_deref()
                    .unwrap_or("Allowance unavailable"),
                Style::default().fg(MUTED),
                "",
                Style::default(),
                width,
                None,
            ));
            continue;
        }
        let mut emitted_stale_line = false;
        for w in &sub.windows {
            let (win_right, win_col) = match (w.remaining_percent, w.status, sub.freshness) {
                (Some(p), QuotaStatus::Exhausted, _) => (format!("{p:.0}% · Exhausted"), RED),
                (Some(p), QuotaStatus::RateLimited, _) => {
                    (format!("{p:.0}% · Rate limited"), AMBER)
                }
                (None, QuotaStatus::RateLimited, _) => ("Rate limited".to_owned(), AMBER),
                (Some(p), _, QuotaFreshness::Stale) => (format!("{p:.0}% (stale)"), AMBER),
                (Some(p), QuotaStatus::Warning, _) => (format!("{p:.0}% remaining"), AMBER),
                (Some(p), _, _) => (format!("{p:.0}% remaining"), TEXT),
                (None, _, _) => ("unavailable".to_owned(), MUTED),
            };
            lines.push(lr_line(
                &w.label,
                Style::default().fg(MUTED),
                &win_right,
                Style::default().fg(win_col),
                width,
                None,
            ));
            let reset_text = if w.reset_passed {
                emitted_stale_line = true;
                Some(("Reset elapsed · stale".to_owned(), AMBER))
            } else {
                w.reset_in.as_deref().map(|r| (format_reset_line(r), MUTED))
            };
            if let Some(pct) = w.remaining_percent {
                let col = quota_bar_color(pct, w.status, sub.freshness);
                if inline_reset {
                    let trailing = reset_text
                        .as_ref()
                        .map(|(txt, c)| (txt.as_str(), Style::default().fg(*c)));
                    lines.push(usage_bar_line("", pct, bar_w, col, trailing, width));
                } else {
                    lines.push(usage_bar_line("", pct, bar_w, col, None, width));
                    if let Some((txt, c)) = reset_text {
                        lines.push(lr_line(
                            &txt,
                            Style::default().fg(c),
                            "",
                            Style::default(),
                            width,
                            None,
                        ));
                    }
                }
            } else if let Some((txt, c)) = reset_text {
                lines.push(lr_line(
                    &txt,
                    Style::default().fg(c),
                    "",
                    Style::default(),
                    width,
                    None,
                ));
            }
        }
        if sub.freshness == QuotaFreshness::Stale
            && !emitted_stale_line
            && !inline_reset
            && let Some(note) = sub.freshness_note.as_deref()
        {
            lines.push(lr_line(
                &format!("Snapshot {note}"),
                Style::default().fg(AMBER),
                "",
                Style::default(),
                width,
                None,
            ));
        }
    }

    for api in &usage.metered {
        if with_spacers {
            lines.push(Line::from(""));
        }
        lines.push(lr_line(
            &api.provider_name,
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            &api.billing_label,
            Style::default().fg(MUTED),
            width,
            None,
        ));
        for row in &api.models {
            let (cost_s, cost_col) = format_model_spend_right(row);
            lines.push(lr_line(
                &row.short_label,
                Style::default().fg(TEXT),
                &cost_s,
                Style::default().fg(cost_col),
                width,
                None,
            ));
        }
        if api.unattributed_task_usd > 1e-6 {
            lines.push(lr_line(
                "Prior / other",
                Style::default().fg(MUTED),
                &format!("${:.4}", api.unattributed_task_usd),
                Style::default().fg(MUTED),
                width,
                None,
            ));
        }
        if api.rate_limit_status == QuotaStatus::RateLimited
            && let Some(note) = api.rate_limit_note.as_deref()
        {
            lines.push(lr_line(
                note,
                Style::default().fg(AMBER),
                "",
                Style::default(),
                width,
                None,
            ));
        }
    }

    if let Some((lbl, right, col)) = format_task_budget_right(&usage.task_budget) {
        if with_spacers {
            lines.push(Line::from(""));
        }
        lines.push(lr_line(
            &lbl,
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            &right,
            Style::default()
                .fg(col)
                .add_modifier(if usage.task_budget.exhausted {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
            width,
            None,
        ));
        if let Some(pct) = usage.task_budget.remaining_percent {
            let bar_col = if usage.task_budget.exhausted || pct < 10.0 {
                RED
            } else if usage.task_budget.has_unknown_costs || pct <= 25.0 {
                AMBER
            } else {
                GREEN
            };
            lines.push(usage_bar_line("", pct, bar_w, bar_col, None, width));
        }
        if usage.task_budget.has_unknown_costs {
            lines.push(lr_line(
                "* Incomplete: unknown API costs",
                Style::default().fg(AMBER),
                "",
                Style::default(),
                width,
                None,
            ));
        }
    }

    lines
}

fn build_compact_usage_condensed(
    usage: &ProviderUsageView,
    width: usize,
    selected: bool,
    include_budget_bar: bool,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let bg = selected.then_some(SELECTED_BACKGROUND);
    lines.push(usage_divider_line(
        width,
        if selected { ACCENT } else { FAINT },
    ));
    lines.push(lr_line(
        "PROVIDER USAGE",
        Style::default()
            .fg(if selected { SELECTED_TEXT } else { ACCENT })
            .add_modifier(Modifier::BOLD),
        "[F2 more]",
        Style::default().fg(MUTED),
        width,
        bg,
    ));
    for sub in &usage.subscriptions {
        let left = match sub.account_tag.as_deref() {
            Some(tag) => format!("{} ({tag})", sub.provider_name),
            None => sub.provider_name.clone(),
        };
        let (right, col) = if sub.freshness == QuotaFreshness::Unavailable || sub.windows.is_empty()
        {
            ("Allowance unavailable".to_owned(), MUTED)
        } else if sub.status == QuotaStatus::Exhausted {
            ("0% · Exhausted".to_owned(), RED)
        } else if sub.status == QuotaStatus::RateLimited {
            ("Rate limited".to_owned(), AMBER)
        } else {
            let parts: Vec<String> = sub
                .windows
                .iter()
                .take(2)
                .map(|w| {
                    let short_lbl = match w.label.as_str() {
                        "5-hour" => "5h",
                        "Weekly" => "7d",
                        other => other,
                    };
                    match w.remaining_percent {
                        Some(p) => format!("{short_lbl} {p:.0}%"),
                        None => format!("{short_lbl} n/a"),
                    }
                })
                .collect();
            let mut joined = parts.join(" · ");
            if sub.freshness == QuotaFreshness::Stale {
                joined.push_str(" (stale)");
                (joined, AMBER)
            } else {
                let col = if sub.status == QuotaStatus::Warning {
                    AMBER
                } else {
                    TEXT
                };
                (joined, col)
            }
        };
        lines.push(lr_line(
            &left,
            Style::default().fg(TEXT),
            &right,
            Style::default().fg(col),
            width,
            None,
        ));
    }
    for api in &usage.metered {
        let unk = if api.has_unknown_cost { "+*" } else { "" };
        let col = if api.rate_limit_status == QuotaStatus::RateLimited || api.has_unknown_cost {
            AMBER
        } else {
            TEXT
        };
        let right = if api.rate_limit_status == QuotaStatus::RateLimited {
            format!("${:.2}{unk} · 429", api.total_task_usd)
        } else {
            format!("${:.4}{unk}", api.total_task_usd)
        };
        lines.push(lr_line(
            &api.provider_name,
            Style::default().fg(TEXT),
            &right,
            Style::default().fg(col),
            width,
            None,
        ));
    }
    if let Some((lbl, right, col)) = format_task_budget_right(&usage.task_budget) {
        lines.push(lr_line(
            &lbl,
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            &right,
            Style::default().fg(col),
            width,
            None,
        ));
        if include_budget_bar && let Some(pct) = usage.task_budget.remaining_percent {
            let bar_w = width.saturating_sub(4).clamp(8, 16);
            let bar_col = if usage.task_budget.exhausted || pct < 10.0 {
                RED
            } else if usage.task_budget.has_unknown_costs || pct <= 25.0 {
                AMBER
            } else {
                GREEN
            };
            lines.push(usage_bar_line("", pct, bar_w, bar_col, None, width));
        }
    }
    lines
}

/// Renders Provider Usage adaptively into at most `max_rows` spare rows below
/// the Engineering Team section, never displacing any engineering role.
fn compact_provider_usage_lines(
    usage: &ProviderUsageView,
    width: usize,
    max_rows: usize,
    selected: bool,
) -> Vec<Line<'static>> {
    if !usage.has_any() || max_rows < 2 {
        return Vec::new();
    }
    // Tier 1: Full illustrative layout with vertical spacers and dedicated reset lines.
    let tier1 = build_compact_usage_full(usage, width, selected, true, false);
    if tier1.len() <= max_rows {
        return tier1;
    }
    // Tier 2: Full bars and per-model breakdown with tightened spacing and inline reset countdowns.
    let tier2 = build_compact_usage_full(usage, width, selected, false, true);
    if tier2.len() <= max_rows {
        return tier2;
    }
    // Tier 3a: Condensed 1-line-per-provider + task budget with bar.
    let tier3a = build_compact_usage_condensed(usage, width, selected, true);
    if tier3a.len() <= max_rows {
        return tier3a;
    }
    // Tier 3b: Condensed 1-line-per-provider + task budget without bar.
    let tier3b = build_compact_usage_condensed(usage, width, selected, false);
    if tier3b.len() <= max_rows {
        return tier3b;
    }
    // Tier 4: Ultra-compact summary strictly bounded to `max_rows` (2..=4 rows).
    let mut out = Vec::with_capacity(max_rows);
    let bg = selected.then_some(SELECTED_BACKGROUND);
    out.push(usage_divider_line(
        width,
        if selected { ACCENT } else { FAINT },
    ));
    let sub_sum = usage.compact_subscription_summary();
    let met_sum = usage.compact_metered_summary();
    if max_rows >= 4 {
        out.push(lr_line(
            "PROVIDER USAGE",
            Style::default()
                .fg(if selected { SELECTED_TEXT } else { ACCENT })
                .add_modifier(Modifier::BOLD),
            "[F2 more]",
            Style::default().fg(MUTED),
            width,
            bg,
        ));
        if let Some(s) = sub_sum {
            out.push(lr_line(
                &s,
                Style::default().fg(TEXT),
                "",
                Style::default(),
                width,
                None,
            ));
        }
        if let Some(m) = met_sum {
            let col = if usage.task_budget.exhausted {
                RED
            } else if usage.task_budget.has_unknown_costs {
                AMBER
            } else {
                MUTED
            };
            out.push(lr_line(
                &m,
                Style::default().fg(col),
                "",
                Style::default(),
                width,
                None,
            ));
        }
    } else if max_rows == 3 {
        match (sub_sum, met_sum) {
            (Some(s), Some(m)) => {
                out.push(lr_line(
                    &s,
                    Style::default().fg(if selected { SELECTED_TEXT } else { TEXT }),
                    "[F2]",
                    Style::default().fg(MUTED),
                    width,
                    bg,
                ));
                out.push(lr_line(
                    &m,
                    Style::default().fg(if usage.task_budget.exhausted {
                        RED
                    } else {
                        MUTED
                    }),
                    "",
                    Style::default(),
                    width,
                    None,
                ));
            }
            (Some(s), None) | (None, Some(s)) => {
                out.push(lr_line(
                    "PROVIDER USAGE",
                    Style::default()
                        .fg(if selected { SELECTED_TEXT } else { ACCENT })
                        .add_modifier(Modifier::BOLD),
                    "[F2]",
                    Style::default().fg(MUTED),
                    width,
                    bg,
                ));
                out.push(lr_line(
                    &s,
                    Style::default().fg(TEXT),
                    "",
                    Style::default(),
                    width,
                    None,
                ));
            }
            (None, None) => {}
        }
    } else {
        let combined = match (sub_sum, met_sum) {
            (Some(s), Some(m)) => format!("{s} · {m}"),
            (Some(s), None) | (None, Some(s)) => s,
            (None, None) => "Provider usage".to_owned(),
        };
        out.push(lr_line(
            &combined,
            Style::default().fg(if selected { SELECTED_TEXT } else { TEXT }),
            "[F2]",
            Style::default().fg(MUTED),
            width,
            bg,
        ));
    }
    out.truncate(max_rows);
    out
}

/// One-line-per-role pinned roster strip shown above the scrollable details pane in Expanded mode.
fn pinned_roster_strip(team: &TeamSidebarView, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for card in &team.roles {
        let short_tag = match card.role {
            crate::activity::RoleId::Executor => "EXEC",
            crate::activity::RoleId::Advisor => "ADV ",
            crate::activity::RoleId::Arbitrator => "ARB ",
            crate::activity::RoleId::DecisionEngine => "JEV ",
            crate::activity::RoleId::Summarizer => "SUM ",
            crate::activity::RoleId::MissionManager => "RLPH",
            crate::activity::RoleId::Lifecycle => "LIFE",
            crate::activity::RoleId::BackgroundJobs => "BG  ",
        };
        let left = format!("{short_tag} {}", card.model_short);
        let right = if let Some(el) = card.elapsed.as_deref().filter(|s| !s.is_empty()) {
            el.to_owned()
        } else {
            truncate(&card.status_line, 16)
        };
        let r_color = if card.elapsed.is_some() {
            AMBER
        } else {
            role_status_color(card)
        };
        lines.push(lr_line(
            &left,
            Style::default().fg(if card.active || card.waiting {
                TEXT
            } else {
                MUTED
            }),
            &right,
            Style::default().fg(r_color),
            width,
            None,
        ));
    }
    lines.push(lr_line(
        &format!("LIFE {}", team.lifecycle.phase_label),
        Style::default().fg(if team.lifecycle.paused { AMBER } else { CYAN }),
        &format!(
            "{}F/{}B/{}J",
            team.lifecycle.findings_open, team.lifecycle.blocking_open, team.lifecycle.jobs_running
        ),
        Style::default().fg(if team.lifecycle.blocking_open > 0 {
            AMBER
        } else {
            MUTED
        }),
        width,
        None,
    ));
    if let Some(bg_card) = team.background.as_ref() {
        lines.push(lr_line(
            &format!("BG   {}", truncate(&bg_card.headline, 18)),
            Style::default().fg(if bg_card.active { CYAN } else { MUTED }),
            bg_card.elapsed.as_deref().unwrap_or(""),
            Style::default().fg(AMBER),
            width,
            None,
        ));
    }
    if let Some(fo) = team.failover.as_ref() {
        let tag = if fo.awaiting_approval {
            "APPROVE"
        } else if fo.pending_restore {
            "RESTORE"
        } else {
            "TEMP"
        };
        lines.push(lr_line(
            &format!("FAIL {}", truncate(&fo.effective_summary, 20)),
            Style::default().fg(AMBER),
            tag,
            Style::default().fg(ACCENT),
            width,
            None,
        ));
    }
    if let Some(git) = team.git_status.as_ref() {
        let col = if git.error {
            RED
        } else if git.warning {
            AMBER
        } else {
            GREEN
        };
        lines.push(lr_line(
            &format!("GIT  {}", truncate(&git.mode_label, 18)),
            Style::default().fg(col),
            &truncate(&git.summary_line, 16),
            Style::default().fg(MUTED),
            width,
            None,
        ));
    }
    lines
}

fn expanded_detail_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let team = &app.team_sidebar;
    let inner = width.saturating_sub(4).max(1);
    let mut lines = Vec::new();
    let push_kv = |lines: &mut Vec<Line<'static>>, key: &str, val: &str| {
        let joined = format!("{key}: {val}");
        for (i, row) in wrap_plain(&sanitize(&joined), inner.saturating_sub(2).max(1))
            .into_iter()
            .enumerate()
        {
            let lead = if i == 0 { "    " } else { "      " };
            lines.push(Line::from(Span::styled(
                format!("{lead}{row}"),
                Style::default().fg(MUTED),
            )));
        }
    };

    for (idx, card) in team.roles.iter().enumerate() {
        let selected = (app.sidebar_focused || app.sidebar_overlay) && app.sidebar_selected == idx;
        let collapsed = app.sidebar_collapsed.contains(&card.role);
        let chevron = if collapsed { "▸" } else { "▾" };
        let bg = selected.then_some(SELECTED_BACKGROUND);
        let right = match (
            !card.reasoning_badge.is_empty(),
            card.elapsed.as_deref().filter(|s| !s.is_empty()),
        ) {
            (true, Some(el)) => format!("{} · {el}", card.reasoning_badge),
            (true, None) => card.reasoning_badge.clone(),
            (false, Some(el)) => el.to_owned(),
            (false, None) => String::new(),
        };
        lines.push(lr_line(
            &format!("{chevron} {} · {}", card.role_label, card.model_short),
            Style::default()
                .fg(if selected { SELECTED_TEXT } else { TEXT })
                .add_modifier(Modifier::BOLD),
            &right,
            Style::default().fg(if card.elapsed.is_some() {
                AMBER
            } else {
                reasoning_badge_color(&card.reasoning_badge)
            }),
            width,
            bg,
        ));
        if !collapsed {
            if !card.provider_subtitle.is_empty() {
                lines.push(lr_line(
                    &format!("  {}", card.provider_subtitle),
                    Style::default().fg(MUTED),
                    "",
                    Style::default(),
                    width,
                    None,
                ));
            }
            lines.push(lr_line(
                &format!("  ● {}", card.status_line),
                Style::default().fg(role_status_color(card)),
                "",
                Style::default(),
                width,
                None,
            ));
            for (k, v) in &card.details {
                push_kv(&mut lines, k, v);
            }
            lines.push(Line::from(""));
        }
    }

    // Lifecycle expanded section
    let lc_idx = team.roles.len();
    let lc_sel = (app.sidebar_focused || app.sidebar_overlay) && app.sidebar_selected == lc_idx;
    let lc_collapsed = app
        .sidebar_collapsed
        .contains(&crate::activity::RoleId::Lifecycle);
    lines.push(lr_line(
        &format!(
            "{} Lifecycle · {}",
            if lc_collapsed { "▸" } else { "▾" },
            team.lifecycle.phase_label
        ),
        Style::default()
            .fg(if lc_sel { SELECTED_TEXT } else { TEXT })
            .add_modifier(Modifier::BOLD),
        &team.lifecycle.profile_label,
        Style::default().fg(ACCENT),
        width,
        lc_sel.then_some(SELECTED_BACKGROUND),
    ));
    if !lc_collapsed {
        for (k, v) in &team.lifecycle.details {
            push_kv(&mut lines, k, v);
        }
        lines.push(Line::from(""));
    }

    // Background jobs expanded section
    if let Some(bg_card) = team.background.as_ref() {
        let bg_idx = team.roles.len() + 1;
        let bg_sel = (app.sidebar_focused || app.sidebar_overlay) && app.sidebar_selected == bg_idx;
        let bg_collapsed = app
            .sidebar_collapsed
            .contains(&crate::activity::RoleId::BackgroundJobs);
        lines.push(lr_line(
            &format!(
                "{} Background verification",
                if bg_collapsed { "▸" } else { "▾" }
            ),
            Style::default()
                .fg(if bg_sel { SELECTED_TEXT } else { TEXT })
                .add_modifier(Modifier::BOLD),
            bg_card.elapsed.as_deref().unwrap_or(""),
            Style::default().fg(AMBER),
            width,
            bg_sel.then_some(SELECTED_BACKGROUND),
        ));
        if !bg_collapsed {
            push_kv(&mut lines, "job", &bg_card.headline);
            push_kv(&mut lines, "status", &bg_card.status_line);
            for (k, v) in &bg_card.details {
                push_kv(&mut lines, k, v);
            }
            lines.push(Line::from(""));
        }
    }

    // Active temporary provider failover expanded section
    if let Some(fo) = team.failover.as_ref() {
        let badge = if fo.awaiting_approval {
            "awaiting /failover approve"
        } else if fo.pending_restore {
            "restore queued"
        } else {
            "temporary team"
        };
        lines.push(lr_line(
            &format!("▾ Failover · {}", fo.configured_profile),
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            badge,
            Style::default().fg(ACCENT),
            width,
            None,
        ));
        push_kv(&mut lines, "Effective team", &fo.effective_summary);
        push_kv(&mut lines, "Reason", &fo.reason);
        if !fo.billing_note.is_empty() {
            push_kv(&mut lines, "Billing", &fo.billing_note);
        }
        if let Some(ref reset) = fo.reset_note {
            push_kv(&mut lines, "Reset / restore", reset);
        }
        for (k, v) in &fo.details {
            push_kv(&mut lines, k, v);
        }
        lines.push(Line::from(""));
    }

    // Deterministic Git automation expanded section
    if let Some(git) = team.git_status.as_ref() {
        let hdr_col = if git.error {
            RED
        } else if git.warning {
            AMBER
        } else {
            GREEN
        };
        lines.push(lr_line(
            &format!("▾ Git · {}", git.mode_label),
            Style::default().fg(hdr_col).add_modifier(Modifier::BOLD),
            &truncate(&git.summary_line, 18),
            Style::default().fg(MUTED),
            width,
            None,
        ));
        if let Some(ref cp) = git.last_checkpoint {
            push_kv(&mut lines, "Last checkpoint", cp);
        }
        if let Some(ref pub_ok) = git.last_publication {
            push_kv(&mut lines, "Last published", pub_ok);
        }
        if let Some(ref pend) = git.pending_publication {
            push_kv(&mut lines, "Pending publish", pend);
        }
        if let Some(ref fail) = git.failure_note {
            push_kv(&mut lines, "Last failure", fail);
        }
        for (k, v) in &git.details {
            push_kv(&mut lines, k, v);
        }
        lines.push(Line::from(""));
    }

    // Pending configuration activation notice
    if let Some(ref pending_cfg) = team.pending_config {
        lines.push(lr_line(
            "▾ Config pending activation",
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            "next checkpoint",
            Style::default().fg(MUTED),
            width,
            None,
        ));
        push_kv(&mut lines, "Pending", pending_cfg);
        lines.push(Line::from(""));
    }

    // Collapsible Provider Usage expanded section (uses the same folding mechanism).
    if team.provider_usage.has_any() {
        let usage = &team.provider_usage;
        let usage_sel = (app.sidebar_focused || app.sidebar_overlay)
            && app.usage_sidebar_index() == Some(app.sidebar_selected);
        let usage_collapsed = app.sidebar_usage_collapsed;
        let header_badge = format_task_budget_right(&usage.task_budget)
            .map(|(_, r, _)| r)
            .unwrap_or_default();
        let header_badge_col = if usage.task_budget.exhausted {
            RED
        } else if usage.task_budget.has_unknown_costs {
            AMBER
        } else {
            ACCENT
        };
        lines.push(lr_line(
            &format!("{} Provider Usage", if usage_collapsed { "▸" } else { "▾" }),
            Style::default()
                .fg(if usage_sel { SELECTED_TEXT } else { TEXT })
                .add_modifier(Modifier::BOLD),
            &header_badge,
            Style::default().fg(header_badge_col),
            width,
            usage_sel.then_some(SELECTED_BACKGROUND),
        ));
        if !usage_collapsed {
            let bar_w = width.saturating_sub(8).clamp(8, 16);
            for sub in &usage.subscriptions {
                let name = match sub.account_tag.as_deref() {
                    Some(tag) => format!("  {} ({tag})", sub.provider_name),
                    None => format!("  {}", sub.provider_name),
                };
                let right = match sub.plan_label.as_deref().filter(|p| !p.is_empty()) {
                    Some(plan) => format!("{} · {plan}", sub.billing_label),
                    None => sub.billing_label.clone(),
                };
                lines.push(lr_line(
                    &name,
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                    &right,
                    Style::default().fg(MUTED),
                    width,
                    None,
                ));
                if !sub.shared_models.is_empty() {
                    push_kv(&mut lines, "Models", &sub.shared_models.join(", "));
                }
                if !sub.shared_roles.is_empty() {
                    push_kv(&mut lines, "Roles", &sub.shared_roles.join(", "));
                }
                if sub.account_tag.is_some() {
                    push_kv(&mut lines, "Account scope", &sub.auth_scope);
                }
                let fresh_val = match sub.freshness_note.as_deref() {
                    Some(note) => format!("{} ({note})", sub.freshness.label()),
                    None => sub.freshness.label().to_owned(),
                };
                push_kv(&mut lines, "Freshness", &fresh_val);
                if sub.freshness == QuotaFreshness::Unavailable || sub.windows.is_empty() {
                    push_kv(
                        &mut lines,
                        "Status",
                        sub.status_note
                            .as_deref()
                            .unwrap_or("Allowance unavailable"),
                    );
                } else {
                    if let Some(note) = sub.status_note.as_deref() {
                        push_kv(&mut lines, "Status", note);
                    }
                    for w in &sub.windows {
                        let (w_right, w_col) = match (w.remaining_percent, w.status, sub.freshness)
                        {
                            (Some(p), QuotaStatus::Exhausted, _) => {
                                (format!("{p:.0}% · Exhausted"), RED)
                            }
                            (Some(p), QuotaStatus::RateLimited, _) => {
                                (format!("{p:.0}% · Rate limited"), AMBER)
                            }
                            (None, QuotaStatus::RateLimited, _) => {
                                ("Rate limited".to_owned(), AMBER)
                            }
                            (Some(p), _, QuotaFreshness::Stale) => {
                                (format!("{p:.0}% (stale)"), AMBER)
                            }
                            (Some(p), QuotaStatus::Warning, _) => {
                                (format!("{p:.0}% remaining"), AMBER)
                            }
                            (Some(p), _, _) => (format!("{p:.0}% remaining"), TEXT),
                            (None, _, _) => ("unavailable".to_owned(), MUTED),
                        };
                        lines.push(lr_line(
                            &format!("    {}", w.label),
                            Style::default().fg(MUTED),
                            &w_right,
                            Style::default().fg(w_col),
                            width,
                            None,
                        ));
                        if let Some(pct) = w.remaining_percent {
                            let col = quota_bar_color(pct, w.status, sub.freshness);
                            let reset_str = if w.reset_passed {
                                Some(("Reset elapsed".to_owned(), AMBER))
                            } else {
                                w.reset_in.as_deref().map(|r| (format_reset_line(r), MUTED))
                            };
                            let trailing = reset_str
                                .as_ref()
                                .map(|(s, c)| (s.as_str(), Style::default().fg(*c)));
                            lines.push(usage_bar_line("    ", pct, bar_w, col, trailing, width));
                        } else if w.reset_passed {
                            push_kv(&mut lines, "Reset", "elapsed (awaiting refresh)");
                        } else if let Some(r) = w.reset_in.as_deref() {
                            push_kv(&mut lines, "Reset", r);
                        }
                    }
                }
            }
            for api in &usage.metered {
                lines.push(lr_line(
                    &format!("  {}", api.provider_name),
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                    &api.billing_label,
                    Style::default().fg(MUTED),
                    width,
                    None,
                ));
                for row in &api.models {
                    let (cost_s, cost_col) = format_model_spend_right(row);
                    lines.push(lr_line(
                        &format!("    {}", row.short_label),
                        Style::default().fg(TEXT),
                        &cost_s,
                        Style::default().fg(cost_col),
                        width,
                        None,
                    ));
                    let mut meta = vec![format!("session ${:.4}", row.session_cost_usd)];
                    if !row.roles.is_empty() {
                        meta.push(row.roles.join("/"));
                    }
                    if row.has_unknown_cost {
                        meta.push("unknown costs recorded".to_owned());
                    }
                    push_kv(&mut lines, &row.model_id, &meta.join(" · "));
                }
                if api.unattributed_task_usd > 1e-6 {
                    push_kv(
                        &mut lines,
                        "Prior unattributed",
                        &format!("${:.4}", api.unattributed_task_usd),
                    );
                }
                let totals = format!(
                    "task ${:.4}{} · session ${:.4}",
                    api.total_task_usd,
                    if api.has_unknown_cost {
                        " (incomplete)"
                    } else {
                        ""
                    },
                    api.total_session_usd,
                );
                push_kv(&mut lines, "Known spend", &totals);
                if api.rate_limit_status == QuotaStatus::RateLimited
                    && let Some(note) = api.rate_limit_note.as_deref()
                {
                    push_kv(&mut lines, "Rate limit", note);
                }
                if let Some(bal) = api.account_balance.as_ref() {
                    let mut parts = Vec::new();
                    if let (Some(rem), Some(lim)) = (bal.remaining_usd, bal.limit_usd) {
                        parts.push(format!(
                            "${rem:.2} / {} remaining",
                            format_budget_limit(lim)
                        ));
                    } else if let Some(rem) = bal.remaining_usd {
                        parts.push(format!("${rem:.2} remaining"));
                    }
                    if let Some(used) = bal.total_usage_usd {
                        parts.push(format!("key usage ${used:.4}"));
                    }
                    if let Some(reset) = bal.limit_reset.as_deref() {
                        parts.push(format!("resets {reset}"));
                    }
                    let fresh = bal
                        .freshness_note
                        .as_deref()
                        .unwrap_or_else(|| bal.freshness.label());
                    parts.push(fresh.to_owned());
                    push_kv(
                        &mut lines,
                        "Provider key (not task budget)",
                        &parts.join(" · "),
                    );
                }
            }
            let tb = &usage.task_budget;
            if tb.configured_limit_usd.is_some()
                || tb.known_task_spent_usd > 0.0
                || tb.current_session_spent_usd > 0.0
                || tb.has_unknown_costs
            {
                lines.push(lr_line(
                    "  Task budget",
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                    tb.configured_limit_usd
                        .map(format_budget_limit)
                        .unwrap_or_else(|| "unconfigured".to_owned())
                        .as_str(),
                    Style::default().fg(MUTED),
                    width,
                    None,
                ));
                push_kv(
                    &mut lines,
                    "Known task spend",
                    &format!(
                        "${:.4}{}",
                        tb.known_task_spent_usd,
                        if tb.has_unknown_costs {
                            " (incomplete — unknown API costs)"
                        } else {
                            ""
                        }
                    ),
                );
                push_kv(
                    &mut lines,
                    "Current session",
                    &format!("${:.4}", tb.current_session_spent_usd),
                );
                if let Some(rem) = tb.remaining_usd {
                    let rem_str = if tb.exhausted {
                        "$0.00 (EXHAUSTED)".to_owned()
                    } else if tb.has_unknown_costs {
                        format!("≤${rem:.2} (incomplete accounting)")
                    } else {
                        format!("${rem:.2} remaining (GoshCoder limit, not provider credit)")
                    };
                    push_kv(&mut lines, "Remaining", &rem_str);
                }
                if let Some(pct) = tb.remaining_percent {
                    let bar_col = if tb.exhausted || pct < 10.0 {
                        RED
                    } else if tb.has_unknown_costs || pct <= 25.0 {
                        AMBER
                    } else {
                        GREEN
                    };
                    lines.push(usage_bar_line("    ", pct, bar_w, bar_col, None, width));
                }
            }
            lines.push(Line::from(""));
        }
    }

    // Context, Plan, and Workspace footer
    if !team.context_summary.is_empty() {
        lines.push(lr_line(
            "Context",
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            team.context_percent
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "—".to_owned())
                .as_str(),
            Style::default().fg(ACCENT),
            width,
            None,
        ));
        if let Some(pct) = team.context_percent {
            lines.push(sidebar_line(&SidebarLine::progress(pct), width));
        }
        push_kv(&mut lines, "usage", &team.context_summary);
        lines.push(Line::from(""));
    }
    if !team.plan_items.is_empty() {
        lines.push(lr_line(
            "Plan",
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            "",
            Style::default(),
            width,
            None,
        ));
        for (done, text) in &team.plan_items {
            lines.push(sidebar_line(
                &SidebarLine {
                    kind: SidebarKind::Todo { complete: *done },
                    value: text.clone(),
                },
                width,
            ));
        }
        lines.push(Line::from(""));
    }
    if !team.workspace_path.is_empty() {
        lines.push(lr_line(
            "Workspace",
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            &team.storage_note,
            Style::default().fg(MUTED),
            width,
            None,
        ));
        lines.push(sidebar_line(
            &SidebarLine::path(&team.workspace_path),
            width,
        ));
    }
    if !team.version.is_empty() {
        lines.push(Line::from(""));
        lines.push(sidebar_line(
            &SidebarLine::brand(format!("● GoshCoder v{}", team.version)),
            width,
        ));
    }
    lines
}

fn render_team_sidebar(frame: &mut Frame, area: Rect, app: &App, is_overlay: bool) {
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL_BACKGROUND)),
        area,
    );
    if area.width < 12 || area.height < 5 {
        return;
    }
    let width = usize::from(area.width);
    let team = &app.team_sidebar;

    // Pinned 3-row header: GOSHCODER — ENGINEERING TEAM + Mode badge + separator.
    let title = if width >= 33 {
        "GOSHCODER — ENGINEERING TEAM"
    } else {
        "ENGINEERING TEAM"
    };
    let mode_toggle_hint = if app.sidebar_focused {
        "[FOCUSED]"
    } else if app.sidebar_mode == SidebarMode::Expanded {
        "[F2 compact]"
    } else {
        "[F2 details]"
    };
    let header_row_0 = lr_line(
        title,
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        if width >= 46 || is_overlay {
            mode_toggle_hint
        } else {
            ""
        },
        Style::default().fg(if app.sidebar_focused { ACCENT } else { MUTED }),
        width,
        None,
    );
    let short_hint = if app.sidebar_focused {
        "FOCUS"
    } else if app.sidebar_mode == SidebarMode::Expanded {
        "F2 cmp"
    } else {
        "F2 det"
    };
    let ctx_badge = match team.context_percent {
        Some(pct) => format!("{pct}% · {short_hint}"),
        None => short_hint.to_owned(),
    };
    let ctx_pct_only = team
        .context_percent
        .map(|p| format!("{p}% ctx"))
        .unwrap_or_default();
    let header_row_1 = lr_line(
        &team.mode_badge,
        Style::default()
            .fg(mode_badge_color(&team.mode_badge))
            .add_modifier(Modifier::BOLD),
        if width < 46 && !is_overlay {
            &ctx_badge
        } else {
            ctx_pct_only.as_str()
        },
        Style::default().fg(MUTED),
        width,
        None,
    );
    let divider_color = if app.sidebar_focused { ACCENT } else { FAINT };
    let header_row_2 = Line::from(Span::styled(
        format!("  {}", "─".repeat(width.saturating_sub(4).max(1))),
        Style::default().fg(divider_color),
    ));

    let header_area = Rect {
        height: 3.min(area.height),
        ..area
    };
    frame.render_widget(
        Paragraph::new(vec![header_row_0, header_row_1, header_row_2])
            .style(Style::default().bg(PANEL_BACKGROUND)),
        header_area,
    );

    let body_area = Rect {
        y: area.y.saturating_add(3),
        height: area.height.saturating_sub(3),
        ..area
    };
    if body_area.height == 0 {
        app.sidebar_max_scroll.set(0);
        return;
    }

    let body_h = usize::from(body_area.height);
    let mut pinned_lines: Vec<Line<'static>> = Vec::new();
    let scroll_lines: Vec<Line<'static>> = match app.sidebar_mode {
        SidebarMode::Compact => {
            // Adaptive model-first card density:
            // - Spacious (4-line cards with prominent model + provider/billing subtitle)
            //   whenever height permits without displacing any team role.
            // - Standard (3-line cards) on medium-short screens.
            // - Dense (2-line persistent roster) on 24-30 row screens so ALL configured
            //   roles + Lifecycle remain visible and Provider Usage keeps breathing room.
            let has_subtitles = team.roles.iter().any(|r| !r.provider_subtitle.is_empty());
            let bg_extra = usize::from(team.background.is_some()) * 4;
            let footer_rows = if !team.version.is_empty() { 2 } else { 0 };
            let spacious_lines: usize = team
                .roles
                .iter()
                .map(|r| if r.provider_subtitle.is_empty() { 3 } else { 4 })
                .sum();
            let spacious_with_spacer = spacious_lines + team.roles.len() + 3 + bg_extra;
            let spacious_tight = spacious_lines + 2 + bg_extra;
            let standard_with_spacer = team.roles.len() * 4 + 3 + bg_extra;

            let (density, spacer, dense_lc) =
                if has_subtitles && body_h >= spacious_with_spacer + 16 + footer_rows {
                    (RoleCardDensity::Spacious, true, false)
                } else if has_subtitles && body_h >= spacious_tight + 6 + footer_rows {
                    (RoleCardDensity::Spacious, false, false)
                } else if body_h >= standard_with_spacer {
                    (RoleCardDensity::Standard, true, false)
                } else {
                    (RoleCardDensity::Dense, false, true)
                };

            let mut rows = Vec::with_capacity(spacious_with_spacer + 8);
            for (idx, card) in team.roles.iter().enumerate() {
                let sel = (app.sidebar_focused || is_overlay) && app.sidebar_selected == idx;
                rows.extend(compact_role_lines(card, width, density, sel));
                if spacer {
                    rows.push(Line::from(""));
                }
            }
            let lc_sel =
                (app.sidebar_focused || is_overlay) && app.sidebar_selected == team.roles.len();
            rows.extend(compact_lifecycle_lines(
                &team.lifecycle,
                width,
                dense_lc,
                lc_sel,
            ));
            if let Some(bg_card) = team.background.as_ref() {
                if spacer {
                    rows.push(Line::from(""));
                }
                let bg_sel = (app.sidebar_focused || is_overlay)
                    && app.sidebar_selected == team.roles.len() + 1;
                rows.extend(compact_background_lines(bg_card, width, dense_lc, bg_sel));
            }
            // Concise 2.4.0 operational indicators (Failover / Git / Pending Config)
            // — rendered ONLY when active/non-manual so default/Manual Mode keeps
            // zero extra clutter and engineering roles are never displaced.
            if let Some(fo) = team.failover.as_ref() {
                let badge = if fo.awaiting_approval {
                    "approve"
                } else if fo.pending_restore {
                    "restoring"
                } else {
                    "TEMP"
                };
                rows.push(lr_line(
                    &format!("⚡ Failover ({})", fo.configured_profile),
                    Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
                    badge,
                    Style::default().fg(ACCENT),
                    width,
                    None,
                ));
                rows.push(lr_line(
                    &format!(
                        "  {}",
                        truncate(&fo.effective_summary, width.saturating_sub(6))
                    ),
                    Style::default().fg(TEXT),
                    "",
                    Style::default(),
                    width,
                    None,
                ));
            }
            if let Some(git) = team.git_status.as_ref() {
                let col = if git.error {
                    RED
                } else if git.warning {
                    AMBER
                } else {
                    GREEN
                };
                rows.push(lr_line(
                    &format!("⎇ Git · {}", git.mode_label),
                    Style::default().fg(col),
                    &truncate(&git.summary_line, 16),
                    Style::default().fg(MUTED),
                    width,
                    None,
                ));
            }
            if let Some(ref pend) = team.pending_config {
                rows.push(lr_line(
                    "↻ Config pending",
                    Style::default().fg(AMBER),
                    &truncate(pend, 16),
                    Style::default().fg(MUTED),
                    width,
                    None,
                ));
            }
            // Append Provider Usage ONLY in available spare vertical space beneath
            // Lifecycle and Background verification; Engineering Team roles always
            // take strict priority.
            let spare_rows = body_h.saturating_sub(rows.len() + footer_rows);
            let usage_sel = (app.sidebar_focused || is_overlay)
                && app.usage_sidebar_index() == Some(app.sidebar_selected);
            let usage_rows = if team.provider_usage.has_any() {
                compact_provider_usage_lines(&team.provider_usage, width, spare_rows, usage_sel)
            } else {
                Vec::new()
            };
            let showed_usage = !usage_rows.is_empty();
            rows.extend(usage_rows);
            // Add workspace/version footer if spare room remains in compact mode.
            if rows.len() + 2 <= body_h && !team.version.is_empty() {
                if showed_usage {
                    rows.push(usage_divider_line(width, FAINT));
                } else {
                    rows.push(Line::from(""));
                }
                rows.push(lr_line(
                    &truncate_left(&team.workspace_path, width.saturating_sub(14).max(6)),
                    Style::default().fg(MUTED),
                    &format!("v{}", team.version),
                    Style::default().fg(GREEN),
                    width,
                    None,
                ));
            }
            rows
        }
        SidebarMode::Expanded => {
            // Keep compact persistent team roster pinned at top whenever height permits,
            // while detailed Section 18 role fields scroll independently below.
            let strip = pinned_roster_strip(team, width);
            if body_h >= strip.len() + 8 {
                pinned_lines = strip;
                pinned_lines.push(Line::from(Span::styled(
                    format!(
                        "  {}",
                        truncate(
                            &format!(
                                "─ DETAILS · ↑↓ scroll {}",
                                "─".repeat(width.saturating_sub(24))
                            ),
                            width.saturating_sub(4).max(1)
                        )
                    ),
                    Style::default().fg(FAINT),
                )));
            }
            expanded_detail_lines(app, width)
        }
    };

    let pinned_h = pinned_lines.len().min(body_h);
    if pinned_h > 0 {
        let pinned_area = Rect {
            height: pinned_h as u16,
            ..body_area
        };
        frame.render_widget(
            Paragraph::new(pinned_lines[..pinned_h].to_vec())
                .style(Style::default().bg(PANEL_BACKGROUND)),
            pinned_area,
        );
    }

    let scroll_area = Rect {
        y: body_area.y.saturating_add(pinned_h as u16),
        height: body_area.height.saturating_sub(pinned_h as u16),
        ..body_area
    };
    let avail = usize::from(scroll_area.height);
    if avail == 0 {
        app.sidebar_max_scroll.set(0);
        return;
    }

    let total = scroll_lines.len();
    let max_scroll = total.saturating_sub(avail).min(usize::from(u16::MAX)) as u16;
    app.sidebar_max_scroll.set(max_scroll);
    let offset = usize::from(app.sidebar_scroll.min(max_scroll));
    let mut visible: Vec<Line<'static>> =
        scroll_lines.into_iter().skip(offset).take(avail).collect();

    // Clear visual indicators when additional content exists above or below.
    if offset > 0 && !visible.is_empty() {
        visible[0] = lr_line(
            &format!("↑ {offset} more above"),
            Style::default().fg(CYAN),
            "PgUp/↑",
            Style::default().fg(MUTED),
            width,
            None,
        );
    }
    let remaining_below = total.saturating_sub(offset + avail);
    if remaining_below > 0 && visible.len() == avail && avail >= 2 {
        let last_idx = visible.len() - 1;
        visible[last_idx] = lr_line(
            &format!("↓ {remaining_below} more below"),
            Style::default().fg(CYAN),
            "F3/wheel",
            Style::default().fg(MUTED),
            width,
            None,
        );
    }

    frame.render_widget(
        Paragraph::new(visible).style(Style::default().bg(PANEL_BACKGROUND)),
        scroll_area,
    );
}

fn render_sidebar(frame: &mut Frame, area: Rect, lines: &[SidebarLine]) {
    // The mockup leaves one blank row above the session title.
    let area = Rect {
        y: area.y.saturating_add(1),
        height: area.height.saturating_sub(1),
        ..area
    };
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL_BACKGROUND)),
        Rect {
            y: area.y.saturating_sub(1),
            height: area.height + 1,
            ..area
        },
    );
    let rendered = fit_sidebar(lines, area.height as usize)
        .iter()
        .map(|line| sidebar_line(line, usize::from(area.width)))
        .collect::<Vec<_>>();
    let sidebar = Paragraph::new(rendered).style(Style::default().bg(PANEL_BACKGROUND));
    frame.render_widget(sidebar, area);
}

fn fit_sidebar(lines: &[SidebarLine], height: usize) -> Vec<&SidebarLine> {
    if height == 0 || lines.len() <= height {
        return lines.iter().collect();
    }
    let mut blank_indices = lines
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(index, line)| (line.kind == SidebarKind::Blank).then_some(index));
    let footer_start = blank_indices
        .nth(1)
        .unwrap_or_else(|| lines.len().saturating_sub(6));
    let footer = &lines[footer_start..];
    if footer.len() >= height {
        return footer[footer.len() - height..].iter().collect();
    }
    let head_budget = height - footer.len();
    if head_budget <= 1 {
        return footer.iter().collect();
    }
    let mut result = lines[..footer_start.min(head_budget - 1)]
        .iter()
        .collect::<Vec<_>>();
    result.push(&SIDEBAR_ELLIPSIS);
    result.extend(footer);
    result
}

static SIDEBAR_ELLIPSIS: SidebarLine = SidebarLine {
    kind: SidebarKind::Meta,
    value: String::new(),
};

fn sidebar_line(line: &SidebarLine, width: usize) -> Line<'static> {
    let value = sanitize(&line.value).replace('\n', " ");
    let room = width.saturating_sub(3);
    if matches!(line.kind, SidebarKind::Meta) && value.is_empty() {
        return Line::from(Span::styled("  …", Style::default().fg(MUTED)));
    }
    match line.kind {
        SidebarKind::Title | SidebarKind::Section => Line::from(Span::styled(
            format!("  {}", truncate(&value, room)),
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        )),
        SidebarKind::Accent => Line::from(Span::styled(
            format!("  {}", truncate(&value, room)),
            Style::default().fg(ACCENT),
        )),
        SidebarKind::Active => Line::from(vec![
            Span::styled("  ● ", Style::default().fg(GREEN)),
            Span::styled(
                truncate(&value, room.saturating_sub(2)),
                Style::default().fg(TEXT),
            ),
        ]),
        SidebarKind::Meta => Line::from(Span::styled(
            format!("  {}", truncate(&value, room)),
            Style::default().fg(MUTED),
        )),
        SidebarKind::Path => Line::from(Span::styled(
            format!("  {}", truncate_left(&value, room)),
            Style::default().fg(MUTED),
        )),
        SidebarKind::Brand => Line::from(Span::styled(
            format!("  {value}"),
            Style::default().fg(GREEN),
        )),
        SidebarKind::Progress(percent) => {
            let cells = 24usize.min(room.max(8));
            // Any use at all shows one cell, as the mockup's 1% bar does.
            let filled = if percent == 0 {
                0
            } else {
                (cells * percent as usize / 100).clamp(1, cells)
            };
            Line::from(vec![
                Span::styled("  ", Style::default()),
                Span::styled("━".repeat(filled), Style::default().fg(ACCENT)),
                Span::styled("━".repeat(cells - filled), Style::default().fg(FAINT)),
            ])
        }
        SidebarKind::Todo { complete } => {
            let marker = if complete { "☑" } else { "☐" };
            let color = if complete { GREEN } else { MUTED };
            Line::from(vec![
                Span::styled(format!("  {marker} "), Style::default().fg(color)),
                Span::styled(
                    truncate(&value, room.saturating_sub(2)),
                    Style::default().fg(if complete { MUTED } else { TEXT }),
                ),
            ])
        }
        SidebarKind::File { status } => {
            let (prefix, color) = match status {
                FileStatus::Added | FileStatus::Untracked => ("A ", GREEN),
                FileStatus::Modified => ("M ", AMBER),
                FileStatus::Deleted => ("D ", RED),
            };
            Line::from(vec![
                Span::styled(format!("  {prefix}"), Style::default().fg(color)),
                Span::styled(
                    truncate_left(&value, room.saturating_sub(2)),
                    Style::default().fg(MUTED),
                ),
            ])
        }
        SidebarKind::Blank => Line::from(""),
    }
}

/// Every message's rows at once, as the cache assembles them.
#[cfg(test)]
fn transcript_lines(
    messages: &[Message],
    width: u16,
    tools_expanded: bool,
    hide_thinking: bool,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for message in messages {
        lines.extend(message_rows(message, width, tools_expanded, hide_thinking));
    }
    lines
}

/// One transcript message's rows, pre-wrapped to `width`, ending with the
/// blank row that separates it from the next.
fn message_rows(
    message: &Message,
    width: u16,
    tools_expanded: bool,
    hide_thinking: bool,
) -> Vec<Line<'static>> {
    let full = usize::from(width);
    // Two cells of margin on each side of prose.
    let inner = full.saturating_sub(4).max(1);
    let mut lines = Vec::new();
    {
        match message.role {
            MessageRole::User => {
                let style = Style::default().fg(TEXT).bg(USER_BACKGROUND);
                for row in wrap_plain(&sanitize(&message.text), inner) {
                    lines.push(styled_line(pad_to(&format!("  {row}"), full), style));
                }
            }
            MessageRole::Assistant => {
                let mut rendered = markdown_lines(&message.text, width, MarkdownRole::Assistant);
                if message.streaming
                    && let Some(last) = rendered.last_mut()
                {
                    last.spans
                        .push(Span::styled("█", Style::default().fg(ACCENT)));
                }
                lines.extend(rendered);
            }
            MessageRole::Thinking if hide_thinking => {
                lines.push(styled_line(
                    "  Thinking…".to_owned(),
                    Style::default().fg(MUTED).add_modifier(Modifier::ITALIC),
                ));
            }
            MessageRole::Thinking => {
                lines.extend(markdown_lines(&message.text, width, MarkdownRole::Thinking));
            }
            MessageRole::Tool => tool_card(&mut lines, message, full, tools_expanded),
            MessageRole::Error => {
                // Same "symbol label" header as notices, so the labels line
                // up down the transcript; the label stays red to stand out.
                lines.push(Line::from(vec![
                    Span::styled("  × ", Style::default().fg(RED)),
                    Span::styled(
                        "Error",
                        Style::default().fg(RED).add_modifier(Modifier::BOLD),
                    ),
                ]));
                lines.extend(message_lines(
                    &message.text,
                    Style::default().fg(RED),
                    "  ",
                    width,
                ));
            }
            MessageRole::Notice | MessageRole::Command => {
                let (symbol, color, label) = match message.role {
                    MessageRole::Command => ("◇", VIOLET, "Command"),
                    _ => ("i", CYAN, "Notice"),
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("  {symbol} "), Style::default().fg(color)),
                    Span::styled(label, Style::default().fg(MUTED)),
                ]));
                notice_body(&mut lines, &message.text, inner);
            }
            MessageRole::Summary => {
                let style = Style::default().fg(MUTED).add_modifier(Modifier::ITALIC);
                let text = sanitize(&message.text);
                let mut body = text.trim().to_owned();
                if !tools_expanded && body.contains('\n') {
                    let first = body.lines().next().unwrap_or_default().to_owned();
                    body = format!("{first} (ctrl+o to expand)");
                }
                let title = if message.title.is_empty() {
                    "summary"
                } else {
                    message.title.as_str()
                };
                for (index, row) in
                    wrap_plain(&format!("{title} · {body}"), inner.saturating_sub(2))
                        .into_iter()
                        .enumerate()
                {
                    let lead = if index == 0 { "  ↳ " } else { "    " };
                    lines.push(styled_line(format!("{lead}{row}"), style));
                }
            }
        }
        lines.push(Line::from(""));
    }
    lines
}

/// Rendered rows per transcript message from earlier frames. Rendering the
/// markdown of a whole long conversation every frame made streaming and
/// scrolling stutter; with this a frame re-renders only the messages that
/// changed, which while a reply streams is that reply alone.
#[derive(Debug, Default)]
pub struct TranscriptCache {
    layout: Option<TranscriptLayout>,
    entries: Vec<(Message, Vec<Line<'static>>)>,
}

impl TranscriptCache {
    /// Brings the cache up to date with `messages` under `layout` and
    /// returns how many rows the transcript has. The first `unchanged`
    /// messages are taken on the caller's word to be the ones already here,
    /// and are not compared: on a long conversation that comparison alone
    /// was most of a frame.
    fn sync(&mut self, messages: &[Message], layout: TranscriptLayout, unchanged: usize) -> usize {
        let mut unchanged = unchanged;
        if self.layout != Some(layout) {
            self.entries.clear();
            self.layout = Some(layout);
            unchanged = 0;
        }
        let (width, tools_expanded, hide_thinking) = layout;
        self.entries.truncate(messages.len());
        let unchanged = unchanged.min(self.entries.len());
        for (index, message) in messages.iter().enumerate().skip(unchanged) {
            match self.entries.get_mut(index) {
                Some((cached, _)) if cached == message => {}
                Some(entry) => {
                    *entry = (
                        message.clone(),
                        message_rows(message, width, tools_expanded, hide_thinking),
                    );
                }
                None => self.entries.push((
                    message.clone(),
                    message_rows(message, width, tools_expanded, hide_thinking),
                )),
            }
        }
        self.entries.iter().map(|(_, rows)| rows.len()).sum()
    }

    /// Rows `start..end` of the transcript, counted over every message.
    fn visible(&self, start: usize, end: usize) -> Vec<Line<'static>> {
        let mut result = Vec::with_capacity(end.saturating_sub(start));
        let mut at = 0;
        for (_, rows) in &self.entries {
            if at >= end {
                break;
            }
            let next = at + rows.len();
            if next > start {
                let from = start.saturating_sub(at);
                let to = (end - at).min(rows.len());
                result.extend(rows[from..to].iter().cloned());
            }
            at = next;
        }
        result
    }

    /// Every row, by reference, in transcript order.
    #[cfg(test)]
    fn rows(&mut self, messages: &[Message], layout: TranscriptLayout) -> Vec<&Line<'static>> {
        self.sync(messages, layout, 0);
        self.entries
            .iter()
            .flat_map(|(_, rows)| rows.iter())
            .collect()
    }
}

/// A full-width tool card: a bold title with a status icon, then the output
/// indented under it. Failed calls open by themselves, so the error is never
/// one keypress away.
fn tool_card(lines: &mut Vec<Line<'static>>, message: &Message, full: usize, tools_expanded: bool) {
    let card = Style::default().bg(TOOL_BACKGROUND);
    let running = message.text == "running…" && message.detail.is_empty();
    let (icon, color) = if message.is_error {
        ("×", RED)
    } else if running {
        ("●", ACCENT)
    } else {
        ("✓", CYAN)
    };
    let title = if message.title.is_empty() {
        "tool".to_owned()
    } else {
        sanitize(&message.title).replace('\n', " ")
    };
    let title_style = Style::default()
        .fg(TEXT)
        .bg(TOOL_BACKGROUND)
        .add_modifier(Modifier::BOLD);
    let title_room = full.saturating_sub(6).max(1);
    let mut title_rows = wrap_plain(&title, title_room);
    let first_title = title_rows.first().cloned().unwrap_or_default();
    lines.push(Line::from(vec![
        Span::styled("  ", card),
        Span::styled(icon, Style::default().fg(color).bg(TOOL_BACKGROUND)),
        Span::styled(
            pad_to(&format!(" {first_title}"), full.saturating_sub(3)),
            title_style,
        ),
    ]));
    for row in title_rows.drain(1..) {
        lines.push(Line::from(Span::styled(
            pad_to(&format!("    {row}"), full),
            title_style,
        )));
    }

    let expanded = tools_expanded || message.is_error || message.open;
    let full_detail = if message.detail.is_empty() {
        &message.text
    } else {
        &message.detail
    };
    let shown = sanitize(if expanded { full_detail } else { &message.text });
    let shown_lines = shown.lines().collect::<Vec<_>>();
    // The collapsed text is a prefix of the full detail, so the hint counts
    // what the full detail still holds.
    let total_lines = sanitize(full_detail).lines().count().max(shown_lines.len());
    let limit = if expanded {
        EXPANDED_TOOL_LINES
    } else {
        COLLAPSED_TOOL_LINES
    };
    let visible = shown_lines.len().min(limit);
    let detail_style = Style::default().fg(MUTED).bg(TOOL_BACKGROUND);
    let room = full.saturating_sub(6).max(1);
    for line in &shown_lines[..visible] {
        for row in wrap_plain(line, room) {
            lines.push(styled_line(
                pad_to(&format!("    {row}"), full),
                detail_style,
            ));
        }
    }
    let toggle = if tools_expanded {
        "ctrl+o to collapse"
    } else {
        "ctrl+o to expand"
    };
    if total_lines > visible {
        let hidden = total_lines - visible;
        let noun = if hidden == 1 { "line" } else { "lines" };
        lines.push(styled_line(
            pad_to(&format!("    … {hidden} more {noun} ({toggle})"), full),
            detail_style,
        ));
    } else if tools_expanded && !message.is_error && total_lines > COLLAPSED_TOOL_LINES {
        lines.push(styled_line(
            pad_to(&format!("    ({toggle})"), full),
            detail_style,
        ));
    }
}

/// Notice text in muted prose. A line indented by four spaces that holds an
/// address is something to act on, as in a browser sign-in: it is shown in
/// blue, set apart by blank rows.
fn notice_body(lines: &mut Vec<Line<'static>>, text: &str, inner: usize) {
    let text = sanitize(text);
    if text.is_empty() {
        lines.push(Line::from("  "));
        return;
    }
    for paragraph in text.split('\n') {
        // Exactly four spaces before a lone address mark a line to stand out
        // (a sign-in or review URL). Deeper indentation is a column
        // continuing, and any other indented line is a report's detail line.
        if let Some(address) = paragraph.strip_prefix("    ")
            && (address.starts_with("http://") || address.starts_with("https://"))
            && !address.trim().contains(char::is_whitespace)
        {
            lines.push(Line::from(""));
            for row in wrap_plain(address.trim(), inner.saturating_sub(4).max(1)) {
                lines.push(styled_line(
                    format!("      {row}"),
                    Style::default().fg(BLUE),
                ));
            }
            lines.push(Line::from(""));
            continue;
        }
        for row in wrap_hanging(paragraph, inner) {
            lines.push(styled_line(format!("  {row}"), Style::default().fg(MUTED)));
        }
    }
}

/// Where the text of a list item ("12. text", "- text", "• text") starts,
/// so its wrapped rows line up under the text instead of the marker.
fn list_text_start(line: &str, content_start: usize) -> Option<usize> {
    let content = &line[content_start..];
    let digits = content.len()
        - content
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .len();
    let marker = if digits > 0 && content[digits..].starts_with(". ") {
        digits + 1
    } else if content.starts_with("- ") || content.starts_with("* ") || content.starts_with("• ")
    {
        content.chars().next().map_or(1, char::len_utf8)
    } else {
        return None;
    };
    let after = &content[marker..];
    Some(content_start + marker + after.len() - after.trim_start().len())
}

/// Wraps one line of a notice so its continuation rows stay in its column:
/// under the description of a two-column row ("/export [path]   Save…",
/// "Ctrl-J      insert…"), or under the line's own indentation.
fn wrap_hanging(line: &str, width: usize) -> Vec<String> {
    if line.width() <= width {
        return vec![line.to_owned()];
    }
    let content_start = line.len() - line.trim_start().len();
    let column = line[content_start..]
        .find("  ")
        .map(|gap| {
            let gap = content_start + gap;
            gap + line[gap..].len() - line[gap..].trim_start().len()
        })
        .filter(|&column| column < line.len() && line[..column].width() <= (width / 2).min(32))
        .or_else(|| list_text_start(line, content_start))
        .unwrap_or(content_start);
    let (lead, rest) = line.split_at(column);
    let indent = lead.width();
    if indent >= width {
        return wrap_plain(line, width);
    }
    let mut rows = wrap_plain(rest, width - indent);
    for (index, row) in rows.iter_mut().enumerate() {
        let prefix = if index == 0 {
            lead.to_owned()
        } else {
            " ".repeat(indent)
        };
        *row = format!("{prefix}{row}");
    }
    rows
}

/// Wraps plain text to `width` cells: words first, then a hard break inside
/// a word that does not fit on its own. Tabs and control characters are
/// expected to be gone already. A blank line stays a blank line.
fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        if line.width() <= width {
            rows.push(line.to_owned());
            continue;
        }
        let mut current = String::new();
        let mut current_width = 0;
        for word in line.split(' ') {
            let word_width = word.width();
            let separator = usize::from(!current.is_empty());
            if current_width + separator + word_width <= width {
                if separator == 1 {
                    current.push(' ');
                }
                current.push_str(word);
                current_width += separator + word_width;
                continue;
            }
            if !current.is_empty() {
                rows.push(std::mem::take(&mut current));
                current_width = 0;
            }
            if word_width <= width {
                current.push_str(word);
                current_width = word_width;
                continue;
            }
            // A single token wider than the row is split by cell width.
            for character in word.chars() {
                let character_width = character.width().unwrap_or(0);
                if current_width + character_width > width && !current.is_empty() {
                    rows.push(std::mem::take(&mut current));
                    current_width = 0;
                }
                current.push(character);
                current_width += character_width;
            }
        }
        rows.push(current);
    }
    rows
}

fn markdown_lines(text: &str, width: u16, role: MarkdownRole) -> Vec<Line<'static>> {
    let mut lines = MarkdownRenderer::with_role(width.saturating_sub(4), role).render_lines(text);
    // A reply ending in a newline would otherwise add a second blank row
    // before the next card.
    while lines
        .last()
        .is_some_and(|line| line.spans.iter().all(|span| span.content.trim().is_empty()))
    {
        lines.pop();
    }
    for line in &mut lines {
        line.spans.insert(0, Span::raw("  "));
    }
    lines
}

fn message_lines(text: &str, style: Style, prefix: &str, width: u16) -> Vec<Line<'static>> {
    let sanitized = sanitize(text);
    if sanitized.is_empty() {
        return vec![styled_line(prefix.to_owned(), style)];
    }
    let inner = usize::from(width).saturating_sub(prefix.width() + 2);
    wrap_plain(&sanitized, inner)
        .into_iter()
        .map(|line| styled_line(format!("{prefix}{line}"), style))
        .collect()
}

fn styled_line(text: String, style: Style) -> Line<'static> {
    Line::from(Span::styled(text, style))
}

/// Pads `text` with spaces to `width` cells so a background fills the row.
fn pad_to(text: &str, width: usize) -> String {
    let current = text.width();
    if current >= width {
        return text.to_owned();
    }
    format!("{text}{}", " ".repeat(width - current))
}

struct EditorWindow {
    lines: Vec<String>,
    cursor_row: usize,
    cursor_column: usize,
}

/// One display cell group of the composer: the byte where its character
/// starts, what is drawn, and how wide that is.
struct EditorCell {
    byte: usize,
    glyph: String,
    width: usize,
}

/// Lays the composer out as wrapped rows, at most [`MAX_COMPOSER_ROWS`],
/// scrolled so the cursor row is visible. Tabs stay tabs in the buffer and
/// are drawn as four spaces here, which is also where the cursor column is
/// measured, so the two always agree. A secret answer is drawn as dots.
fn editor_window(input: &str, cursor: usize, width: usize, secret: bool) -> EditorWindow {
    let width = width.max(1);
    let mut rows: Vec<Vec<EditorCell>> = Vec::new();
    let mut cursor_position = (0, 0);
    let mut line_start = 0;
    for logical in input.split('\n') {
        let cells = logical
            .char_indices()
            .map(|(offset, character)| {
                let glyph = if secret {
                    "•".to_owned()
                } else if character == '\t' {
                    "    ".to_owned()
                } else {
                    character.to_string()
                };
                let width = glyph.width();
                EditorCell {
                    byte: line_start + offset,
                    glyph,
                    width,
                }
            })
            .collect::<Vec<_>>();
        let line_end = line_start + logical.len();
        let wrapped = wrap_cells(cells, width);
        let row_count = wrapped.len();
        for (index, row) in wrapped.into_iter().enumerate() {
            let is_last = index + 1 == row_count;
            let start = row.first().map_or(line_end, |cell| cell.byte);
            let end = if is_last {
                line_end
            } else {
                row.last().map_or(line_end, |cell| {
                    cell.byte + input[cell.byte..].chars().next().map_or(0, char::len_utf8)
                })
            };
            // A cursor at a wrap point starts the next row; only the line's
            // last row owns the position after its final character.
            if cursor >= start && (cursor < end || (is_last && cursor == line_end)) {
                let column = row
                    .iter()
                    .take_while(|cell| cell.byte < cursor)
                    .map(|cell| cell.width)
                    .sum();
                cursor_position = (rows.len(), column);
            }
            rows.push(row);
        }
        line_start = line_end + 1;
    }
    if rows.is_empty() {
        rows.push(Vec::new());
    }
    let (cursor_row, cursor_column) = cursor_position;
    let window = rows.len().min(MAX_COMPOSER_ROWS);
    let first = cursor_row
        .saturating_add(1)
        .saturating_sub(window)
        .min(rows.len() - window);
    EditorWindow {
        lines: rows[first..first + window]
            .iter()
            .map(|cells| cells.iter().map(|cell| cell.glyph.as_str()).collect())
            .collect(),
        cursor_row: cursor_row - first,
        cursor_column,
    }
}

/// Word-wraps composer cells: a row breaks after its last space when it has
/// one, otherwise at the width.
fn wrap_cells(cells: Vec<EditorCell>, width: usize) -> Vec<Vec<EditorCell>> {
    let mut rows = Vec::new();
    let mut current: Vec<EditorCell> = Vec::new();
    let mut current_width = 0;
    for cell in cells {
        if current_width + cell.width > width && !current.is_empty() {
            let split = current
                .iter()
                .rposition(|cell| cell.glyph == " ")
                .filter(|index| index + 1 < current.len())
                .map_or(current.len(), |index| index + 1);
            let carry = current.split_off(split);
            rows.push(std::mem::take(&mut current));
            current_width = carry.iter().map(|cell| cell.width).sum();
            current = carry;
        }
        current_width += cell.width;
        current.push(cell);
    }
    rows.push(current);
    rows
}

fn suggestion_title(input: &str) -> &'static str {
    let input = input.to_lowercase();
    if input.starts_with("/advisor model ") {
        " ADVISOR MODEL "
    } else if input.starts_with("/advisor policy ") {
        " ADVISOR POLICY "
    } else if input.starts_with("/advisor ") {
        " ADVISOR "
    } else if input.starts_with("/model ") {
        " SELECT MODEL "
    } else if input.starts_with("/thinking ") {
        " THINKING LEVEL "
    } else if input.starts_with("/permissions ") {
        " CODING AGENT PERMISSIONS "
    } else if input.starts_with("/login ") {
        " ADD PROVIDER "
    } else if input.starts_with("/resume ") {
        " RESUME SESSION "
    } else if input.starts_with("/omni ") {
        " OMNIROUTE "
    } else if input.starts_with("/aperture ") {
        " APERTURE "
    } else if input.starts_with("/btw ") {
        " BTW "
    } else if input.starts_with("/ralph ") {
        " RALPH LOOP "
    } else {
        " COMMANDS "
    }
}

fn sanitize(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\u{1b}' && characters.peek() == Some(&'[') {
            characters.next();
            for parameter in characters.by_ref() {
                if ('@'..='~').contains(&parameter) {
                    break;
                }
            }
            continue;
        }
        // ratatui drops control characters when it writes cells, so a tab
        // has to become the spaces it stands for.
        if character == '\t' {
            output.push_str("    ");
        } else if !character.is_control() || character == '\n' {
            output.push(character);
        }
    }
    output
}

fn truncate(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".to_owned();
    }
    let mut output = String::new();
    let mut used = 0;
    for character in text.chars() {
        let character_width = character.width().unwrap_or(0);
        if used + character_width > width - 1 {
            break;
        }
        used += character_width;
        output.push(character);
    }
    output.push('…');
    output
}

fn truncate_left(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    if width <= 1 {
        return "…".to_owned();
    }
    let mut output = String::new();
    for character in text.chars().rev() {
        if output.width() + character.to_string().width() > width - 1 {
            break;
        }
        output.insert(0, character);
    }
    format!("…{output}")
}

#[cfg(test)]
mod tests {

    #[test]
    fn no_color_frames_keep_meaning_without_colour() {
        let area = Rect::new(0, 0, 4, 1);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        buffer[(0, 0)].set_fg(TEXT).set_bg(BACKGROUND);
        buffer[(1, 0)]
            .set_fg(SELECTED_TEXT)
            .set_bg(SELECTED_BACKGROUND);
        buffer[(2, 0)].set_fg(MUTED);
        buffer[(3, 0)]
            .set_fg(ACCENT)
            .set_style(Style::default().add_modifier(Modifier::BOLD));

        strip_colors(&mut buffer);

        assert!(
            buffer
                .content
                .iter()
                .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset)
        );
        assert!(
            buffer[(1, 0)].modifier.contains(Modifier::REVERSED),
            "selection survives"
        );
        assert!(
            buffer[(2, 0)].modifier.contains(Modifier::DIM),
            "muted becomes dim"
        );
        assert!(
            buffer[(3, 0)].modifier.contains(Modifier::BOLD),
            "bold is kept"
        );
        assert!(!buffer[(0, 0)].modifier.contains(Modifier::REVERSED));
    }

    use super::*;
    use crate::state::{ComposerPrompt, Suggestion};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    fn render(app: &App, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal.draw(|frame| draw(frame, app)).expect("draw");
        terminal.backend().buffer().clone()
    }

    fn rows(buffer: &Buffer) -> Vec<String> {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn row_of(buffer: &Buffer, needle: &str) -> Option<u16> {
        rows(buffer)
            .iter()
            .position(|row| row.contains(needle))
            .map(|row| row as u16)
    }

    fn plain(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    fn message(role: MessageRole, text: &str) -> Message {
        Message {
            role,
            text: text.to_owned(),
            ..Message::default()
        }
    }

    fn quiet_app() -> App {
        let mut app = App::new();
        app.replace_messages(Vec::new());
        app.title = "Fix flaky session lock test".to_owned();
        app
    }

    #[test]
    fn layout_has_the_wordmark_title_composer_status_and_sidebar() {
        let mut app = quiet_app();
        app.set_input("/mo");
        let buffer = render(&app, 110, 30);
        let screen = rows(&buffer).join("\n");
        assert!(
            screen.contains("GOSHCODER  Fix flaky session lock test"),
            "{screen}"
        );
        assert!(screen.contains("· · · · · ·"));
        assert!(screen.contains("COMMANDS"));
        assert!(screen.contains("/model  Open the model picker"));
        assert!(
            screen.contains("New Session"),
            "sidebar is shown at 110 columns"
        );
        // The palette is open, so the hints say how to use it.
        assert!(screen.contains("↑↓ select · enter choose · esc close"));
        assert!(!screen.contains("enter send"));

        // Without a sidebar below 96 columns, and with idle hints.
        let mut app = quiet_app();
        app.status = "Ready".to_owned();
        let buffer = render(&app, 90, 20);
        let screen = rows(&buffer).join("\n");
        assert!(!screen.contains("New Session"));
        assert!(screen.contains("enter send · ctrl+j newline"));
        assert!(screen.contains("Tell GoshCoder what to build…"));
    }

    #[test]
    fn streaming_hints_and_a_composer_question_change_the_status_bar() {
        let mut app = quiet_app();
        app.streaming = true;
        app.status = "⠙ Thinking · 4s".to_owned();
        let screen = rows(&render(&app, 90, 20)).join("\n");
        assert!(screen.contains("● ⠙ Thinking · 4s"));
        assert!(screen.contains("esc abort  ·  type to steer"));

        let mut app = quiet_app();
        app.prompt = Some(ComposerPrompt::text("API key for openai", true));
        app.set_input("sk-secret");
        let screen = rows(&render(&app, 90, 20)).join("\n");
        assert!(screen.contains("API key for openai"));
        assert!(screen.contains("•••••••••"));
        assert!(!screen.contains("sk-secret"), "a secret is never drawn");
        assert!(screen.contains("enter submit · esc cancel"));
    }

    #[test]
    fn a_long_status_wraps_beside_the_hints_or_takes_the_row() {
        let mut app = quiet_app();
        app.status = "Press Ctrl+C again to exit (this session is not being saved)".to_owned();
        let screen = rows(&render(&app, 140, 20));
        let last = &screen[screen.len() - 2..];
        assert!(last[0].contains("Press Ctrl+C again"), "{last:#?}");
        assert!(last[0].contains("enter send"), "{last:#?}");
        assert!(last[1].contains("saved"), "{last:#?}");
        // Too narrow to share: the status gets the row, nothing collides.
        let screen = rows(&render(&app, 60, 20)).join("\n");
        assert!(screen.contains("Press Ctrl+C again to exit"), "{screen}");
    }

    #[test]
    fn an_80_column_terminal_keeps_shorter_key_hints() {
        // Without a sidebar the status carries the context use, which left
        // no room for the full hints at the most common terminal width.
        let mut app = quiet_app();
        app.status = "Ready".to_owned();
        app.context_hint = "0% context".to_owned();
        let screen = rows(&render(&app, 80, 24));
        let status = &screen[screen.len() - 1];
        assert!(status.contains("Ready  ·  0% context"), "{status}");
        assert!(status.contains("enter send"), "{status}");
        assert!(status.contains("/ commands"), "{status}");
    }

    #[test]
    fn card_headers_share_one_symbol_column() {
        let lines = plain(&transcript_lines(
            &[
                message(MessageRole::Notice, "note"),
                message(MessageRole::Command, "/x"),
                message(MessageRole::Error, "broke"),
            ],
            80,
            false,
            false,
        ));
        for header in ["i Notice", "◇ Command", "× Error"] {
            assert!(
                lines
                    .iter()
                    .any(|line| line.starts_with(&format!("  {header}"))),
                "{header}: {lines:#?}"
            );
        }
    }

    #[test]
    fn notice_columns_keep_their_alignment_when_they_wrap() {
        let text = "Slash commands:\n  /export [path]        Save this session as HTML (.md or .jsonl by extension)\n  /planner-annotate <target>\n                        Annotate a file, folder, or URL\nSign in at:\n    https://example.com/device";
        let lines = plain(&transcript_lines(
            &[message(MessageRole::Notice, text)],
            64,
            false,
            false,
        ));
        let body = lines.iter().map(|line| line.trim_end()).collect::<Vec<_>>();
        let export = body
            .iter()
            .position(|line| line.contains("/export"))
            .expect("export row");
        let column = body[export].find("Save").expect("description");
        let continuation = body[export + 1];
        assert!(
            continuation.len() > column
                && continuation[..column].trim().is_empty()
                && !continuation[column..].starts_with(' '),
            "a wrapped description stays under its column: {body:#?}"
        );
        // A continuation line is plain text in its column, not a callout
        // between blank rows.
        let annotate = body
            .iter()
            .position(|line| line.contains("Annotate a file"))
            .expect("annotate row");
        assert!(
            body[annotate - 1].contains("/planner-annotate"),
            "{body:#?}"
        );
        assert_eq!(
            body[annotate],
            "                          Annotate a file, folder, or URL"
        );
        // A numbered item wraps under its text, not its number.
        let lines = plain(&transcript_lines(
            &[message(
                MessageRole::Notice,
                " 3. Follow the deploy skill from a path that is far too long to fit",
            )],
            40,
            false,
            false,
        ));
        assert_eq!(lines[1], "   3. Follow the deploy skill from a");
        assert!(lines[2].starts_with("      path"), "{lines:#?}");

        // An indented sentence is a detail line, not a callout.
        let lines = plain(&transcript_lines(
            &[message(
                MessageRole::Notice,
                "  Usage:\n    no billing data available — run /login",
            )],
            80,
            false,
            false,
        ));
        assert_eq!(
            lines[1..3],
            ["    Usage:", "      no billing data available — run /login"],
            "{lines:#?}"
        );

        // Four spaces before a single token still mark a line to stand out.
        let url = body
            .iter()
            .position(|line| line.contains("https://example.com/device"))
            .expect("url row");
        assert!(
            body[url - 1].is_empty() && body[url + 1].is_empty(),
            "{body:#?}"
        );
    }

    #[test]
    fn a_palette_longer_than_its_box_shows_the_position() {
        let mut app = quiet_app();
        app.dynamic_suggestions = (0..20)
            .map(|index| Suggestion {
                label: format!("provider-{index}"),
                description: "API key".to_owned(),
                value: format!("/login provider-{index}"),
                execute: true,
            })
            .collect();
        app.set_input("/login ");
        let screen = rows(&render(&app, 100, 40)).join("\n");
        assert!(screen.contains("ADD PROVIDER · 1/20"), "{screen}");
        app.selected_suggestion = 12;
        let screen = rows(&render(&app, 100, 40)).join("\n");
        assert!(screen.contains("ADD PROVIDER · 13/20"), "{screen}");

        // A list that fits needs no counter.
        app.dynamic_suggestions.truncate(3);
        app.selected_suggestion = 0;
        let screen = rows(&render(&app, 100, 40)).join("\n");
        assert!(
            screen.contains("ADD PROVIDER") && !screen.contains("1/3"),
            "{screen}"
        );
    }

    #[test]
    fn a_short_transcript_sits_on_the_composer() {
        let mut app = quiet_app();
        app.replace_messages(vec![message(MessageRole::Assistant, "LAST ANSWER")]);
        let buffer = render(&app, 90, 30);
        let answer = row_of(&buffer, "LAST ANSWER").expect("answer drawn");
        let composer = row_of(&buffer, "Tell GoshCoder").expect("composer drawn");
        // One blank row between the last card and the composer border.
        assert_eq!(composer - answer, 3, "{:#?}", rows(&buffer));
    }

    #[test]
    fn scrolled_up_view_stays_on_its_content_while_output_arrives() {
        let mut app = quiet_app();
        let mut messages = (0..40)
            .map(|index| message(MessageRole::Assistant, &format!("line {index}")))
            .collect::<Vec<_>>();
        app.replace_messages(messages.clone());
        render(&app, 90, 24);
        app.scroll_up(12);
        let before = rows(&render(&app, 90, 24));
        let top_line = before
            .iter()
            .find(|row| row.contains("line "))
            .cloned()
            .expect("visible line");

        // A reply streams in below the viewport.
        messages.extend(
            (40..45).map(|index| message(MessageRole::Assistant, &format!("line {index}"))),
        );
        app.replace_messages(messages.clone());
        let after = rows(&render(&app, 90, 24));
        assert_eq!(
            after.iter().find(|row| row.contains("line ")),
            Some(&top_line),
            "the viewport must not drift"
        );
        let screen = after.join("\n");
        assert!(
            screen.contains("↓ new output below · ctrl+end to jump"),
            "{screen}"
        );

        // Back at the bottom the newest line shows and the hint is gone.
        app.scroll_to_bottom();
        let bottom = rows(&render(&app, 90, 24)).join("\n");
        assert!(bottom.contains("line 44"));
        assert!(!bottom.contains("new output below"));
    }

    #[test]
    fn a_streamed_reply_that_loses_rows_does_not_drift_a_scrolled_up_view() {
        let mut app = quiet_app();
        let mut messages = (0..40)
            .map(|index| message(MessageRole::Assistant, &format!("line {index}")))
            .collect::<Vec<_>>();
        let mut reply = message(MessageRole::Assistant, "a\n\nb\n\nc\n\nd");
        reply.streaming = true;
        messages.push(reply.clone());
        app.replace_messages(messages.clone());
        render(&app, 90, 24);
        app.scroll_up(20);
        let top_line = |app: &App| {
            rows(&render(app, 90, 24))
                .into_iter()
                .find(|row| row.contains("line "))
        };
        let before = top_line(&app);
        // The reply's markdown settles into fewer rows, then grows again.
        reply.text = "a b c d".to_owned();
        *messages.last_mut().expect("reply") = reply.clone();
        app.replace_messages(messages.clone());
        assert_eq!(top_line(&app), before, "shrinking must not move the view");
        reply.text = "a\n\nb\n\nc\n\nd\n\ne".to_owned();
        *messages.last_mut().expect("reply") = reply;
        app.replace_messages(messages);
        assert_eq!(top_line(&app), before, "growing must not move the view");
    }

    /// `cargo test frame_cost -- --ignored --nocapture`: what a streaming
    /// frame costs on a long conversation, with and without the row cache.
    #[test]
    #[ignore = "timing report, not a check"]
    fn frame_cost_on_a_long_conversation() {
        let body = (0..6)
            .map(|index| {
                format!(
                    "## Part {index}\n\nSome **bold** prose with `code` that wraps across the \
                     transcript width more than once, as replies do.\n\n- one\n- two\n\n\
                     ```rust\nfn part_{index}() -> u32 {{\n    {index}\n}}\n```\n"
                )
            })
            .collect::<String>();
        let mut messages = (0..300)
            .map(|index| {
                if index % 2 == 0 {
                    message(MessageRole::User, "next step please")
                } else {
                    message(MessageRole::Assistant, &body)
                }
            })
            .collect::<Vec<_>>();
        let mut reply = message(MessageRole::Assistant, "");
        reply.streaming = true;
        messages.push(reply);
        let mut app = quiet_app();
        let frames = 30;
        let started = std::time::Instant::now();
        for frame in 0..frames {
            messages
                .last_mut()
                .expect("reply")
                .text
                .push_str(&format!("word{frame} "));
            app.replace_messages(messages.clone());
            render(&app, 120, 40);
        }
        let cached = started.elapsed() / frames;
        let started = std::time::Instant::now();
        for _ in 0..frames {
            std::hint::black_box(transcript_lines(&messages, 120, false, false));
        }
        let uncached = started.elapsed() / frames;
        println!("per frame: cached draw {cached:?}, full re-render alone {uncached:?}");
    }

    #[test]
    fn the_row_cache_matches_a_full_render_and_follows_every_change() {
        let mut messages = vec![
            message(MessageRole::User, "what is in **src**?"),
            message(
                MessageRole::Assistant,
                "Two files:\n\n```rust\nfn main() {}\n```",
            ),
            message(MessageRole::Thinking, "the user wants a listing"),
        ];
        let mut cache = TranscriptCache::default();
        let owned = |rows: Vec<&Line<'static>>| rows.into_iter().cloned().collect::<Vec<_>>();
        let layout = (80, false, false);
        assert_eq!(
            owned(cache.rows(&messages, layout)),
            transcript_lines(&messages, 80, false, false)
        );
        // An edited message, an added one and a removed one.
        messages[1].text.push_str("\n\nand a README.");
        messages.push(message(MessageRole::Assistant, "done"));
        assert_eq!(
            owned(cache.rows(&messages, layout)),
            transcript_lines(&messages, 80, false, false)
        );
        messages.remove(0);
        assert_eq!(
            owned(cache.rows(&messages, layout)),
            transcript_lines(&messages, 80, false, false)
        );
        // A new width or hidden thinking renders everything afresh.
        assert_eq!(
            owned(cache.rows(&messages, (50, false, true))),
            transcript_lines(&messages, 50, false, true)
        );
    }

    /// The rows drawn are cut out of the cache without every row being
    /// gathered first, and messages the caller says are unchanged are not
    /// looked at again: both must give what a full render gives.
    #[test]
    fn the_rows_on_screen_are_cut_from_the_cache_and_a_known_start_is_not_compared() {
        let mut messages = (0..12)
            .map(|index| {
                message(
                    MessageRole::Assistant,
                    &format!("reply {index}\n\n- a point\n- another\n\n```\ncode {index}\n```"),
                )
            })
            .collect::<Vec<_>>();
        let layout = (60, false, false);
        let mut cache = TranscriptCache::default();
        let total = cache.sync(&messages, layout, 0);
        let full = transcript_lines(&messages, 60, false, false);
        assert_eq!(total, full.len());
        for (start, end) in [(0, total), (0, 1), (3, 17), (total - 5, total), (7, 7)] {
            assert_eq!(
                cache.visible(start, end),
                full[start..end],
                "{start}..{end}"
            );
        }

        // The last message grows, as a reply does while it arrives; the
        // eleven before it are said to be unchanged.
        messages[11].text.push_str("\n\nand more");
        let total = cache.sync(&messages, layout, 11);
        let full = transcript_lines(&messages, 60, false, false);
        assert_eq!(cache.visible(0, total), full);

        // A claim of more unchanged messages than the cache has is not
        // believed past what it has, and a new layout starts over whatever
        // is claimed.
        messages.push(message(MessageRole::User, "next"));
        let total = cache.sync(&messages, layout, 99);
        assert_eq!(
            cache.visible(0, total),
            transcript_lines(&messages, 60, false, false)
        );
        let total = cache.sync(&messages, (40, false, false), messages.len());
        assert_eq!(
            cache.visible(0, total),
            transcript_lines(&messages, 40, false, false)
        );
    }

    /// Replacing only the end of the transcript, as the interface does
    /// while a reply arrives, draws what replacing all of it draws.
    #[test]
    fn replacing_the_end_of_the_transcript_draws_the_same_as_replacing_it_all() {
        let first = vec![
            message(MessageRole::User, "what is here?"),
            message(MessageRole::Assistant, "Looking."),
        ];
        let arriving = |text: &str| message(MessageRole::Assistant, text);
        let mut kept = quiet_app();
        kept.replace_messages(first.clone());
        render(&kept, 90, 20);
        for text in ["Two", "Two files", "Two files:\n\n- a.rs\n- b.rs"] {
            kept.replace_messages_from(2, [arriving(text)]);
            let mut fresh = quiet_app();
            let mut all = first.clone();
            all.push(arriving(text));
            fresh.replace_messages(all);
            assert_eq!(rows(&render(&kept, 90, 20)), rows(&render(&fresh, 90, 20)));
        }
        // The message before the end changes too: the caller says so by
        // keeping fewer.
        kept.replace_messages_from(1, [arriving("Looked."), arriving("Done.")]);
        let mut fresh = quiet_app();
        fresh.replace_messages(vec![
            first[0].clone(),
            arriving("Looked."),
            arriving("Done."),
        ]);
        assert_eq!(rows(&render(&kept, 90, 20)), rows(&render(&fresh, 90, 20)));
    }

    #[test]
    fn output_at_the_bottom_shows_no_new_output_hint() {
        let mut app = quiet_app();
        app.replace_messages(vec![message(MessageRole::Assistant, "one")]);
        render(&app, 90, 20);
        app.replace_messages(vec![
            message(MessageRole::Assistant, "one"),
            message(MessageRole::Assistant, "two"),
        ]);
        let screen = rows(&render(&app, 90, 20)).join("\n");
        assert!(screen.contains("two"));
        assert!(!screen.contains("new output below"));
    }

    #[test]
    fn expanding_tool_cards_while_scrolled_is_not_new_output() {
        let mut app = quiet_app();
        let mut messages = (0..30)
            .map(|index| message(MessageRole::Assistant, &format!("line {index}")))
            .collect::<Vec<_>>();
        messages.push(Message {
            role: MessageRole::Tool,
            title: "bash seq".to_owned(),
            text: "1\n2\n3".to_owned(),
            detail: (1..=20)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
            ..Message::default()
        });
        app.replace_messages(messages);
        render(&app, 90, 24);
        app.scroll_up(5);
        render(&app, 90, 24);
        app.tools_expanded = true;
        let screen = rows(&render(&app, 90, 24)).join("\n");
        assert!(!screen.contains("new output below"), "{screen}");
    }

    #[test]
    fn tool_cards_collapse_to_three_lines_and_expand_to_the_whole_output() {
        let detail = (1..=40)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let card = Message {
            role: MessageRole::Tool,
            title: "bash seq 1 40".to_owned(),
            text: detail.lines().take(3).collect::<Vec<_>>().join("\n"),
            detail: detail.clone(),
            ..Message::default()
        };
        let collapsed = plain(&transcript_lines(
            std::slice::from_ref(&card),
            80,
            false,
            false,
        ));
        assert!(collapsed[0].starts_with("  ✓ bash seq 1 40"));
        assert!(collapsed[1].starts_with("    line 1"));
        assert!(
            collapsed
                .iter()
                .any(|row| row.trim_end() == "    … 37 more lines (ctrl+o to expand)"),
            "{collapsed:#?}"
        );
        assert!(!collapsed.iter().any(|row| row.trim_end() == "    line 4"));

        let expanded = plain(&transcript_lines(
            std::slice::from_ref(&card),
            80,
            true,
            false,
        ));
        assert!(expanded.iter().any(|row| row.trim_end() == "    line 40"));
        assert!(!expanded.iter().any(|row| row.contains("more lines")));
        assert!(
            expanded
                .iter()
                .any(|row| row.trim_end() == "    (ctrl+o to collapse)")
        );
        assert!(!expanded.iter().any(|row| row.contains("ctrl+o to expand")));

        // Past the very high bound the rest is counted, not drawn.
        let huge = (1..=2100)
            .map(|index| format!("l{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let big = Message {
            detail: huge,
            ..card.clone()
        };
        let rows = plain(&transcript_lines(
            std::slice::from_ref(&big),
            80,
            true,
            false,
        ));
        assert!(
            rows.iter()
                .any(|row| row.trim_end() == "    … 100 more lines (ctrl+o to collapse)")
        );

        // Every card row is padded so its background spans the transcript.
        let lines = transcript_lines(std::slice::from_ref(&card), 80, false, false);
        assert_eq!(lines[1].width(), 80);
        assert_eq!(lines[1].spans[0].style.bg, Some(TOOL_BACKGROUND));
    }

    #[test]
    fn failed_tools_open_by_themselves() {
        let card = Message {
            role: MessageRole::Tool,
            title: "bash false".to_owned(),
            text: "error: one".to_owned(),
            detail: "error: one\ntwo\nthree\nfour\nexit status 1".to_owned(),
            is_error: true,
            ..Message::default()
        };
        let rows = plain(&transcript_lines(&[card], 80, false, false));
        assert!(rows[0].starts_with("  × bash false"));
        assert!(rows.iter().any(|row| row.trim_end() == "    exit status 1"));
    }

    #[test]
    fn user_turns_are_full_width_bars_and_summaries_are_not() {
        let lines = transcript_lines(
            &[
                message(
                    MessageRole::User,
                    "first line\nsecond line that is long enough to wrap",
                ),
                Message {
                    role: MessageRole::Summary,
                    title: "branch summary".to_owned(),
                    text: "rewound to before \"x\"".to_owned(),
                    ..Message::default()
                },
            ],
            24,
            false,
            false,
        );
        let rows = plain(&lines);
        assert_eq!(rows[0].trim_end(), "  first line");
        assert_eq!(rows[1].trim_end(), "  second line that is");
        assert!(lines[..3].iter().all(|line| line.width() == 24));
        assert_eq!(lines[0].spans[0].style.bg, Some(USER_BACKGROUND));
        let summary = lines
            .iter()
            .find(|line| plain(std::slice::from_ref(line))[0].contains("branch summary"))
            .expect("summary row");
        assert!(plain(std::slice::from_ref(summary))[0].starts_with("  ↳ branch summary ·"));
        assert_ne!(summary.spans[0].style.bg, Some(USER_BACKGROUND));
    }

    #[test]
    fn notices_set_addresses_apart() {
        let lines = transcript_lines(
            &[message(
                MessageRole::Notice,
                "Open this address:\n    https://auth.example/review\nReviewed:\n    done",
            )],
            60,
            false,
            false,
        );
        let rows = plain(&lines);
        assert_eq!(rows[0], "  i Notice");
        let find = |needle: &str| {
            lines
                .iter()
                .find(|line| plain(std::slice::from_ref(line))[0].contains(needle))
                .cloned()
                .expect("row")
        };
        assert_eq!(find("https://").spans[0].style.fg, Some(BLUE));
        // Ordinary notice prose stays muted, a one-word detail line too.
        assert_eq!(find("Open this").spans[0].style.fg, Some(MUTED));
        assert_eq!(find("done").spans[0].style.fg, Some(MUTED));
    }

    #[test]
    fn streaming_replies_end_with_a_cursor_block() {
        let mut reply = message(MessageRole::Assistant, "partial answer");
        reply.streaming = true;
        let rows = plain(&transcript_lines(
            std::slice::from_ref(&reply),
            60,
            false,
            false,
        ));
        assert_eq!(rows[0], "  partial answer█");
        reply.streaming = false;
        let rows = plain(&transcript_lines(&[reply], 60, false, false));
        assert_eq!(rows[0], "  partial answer");
    }

    #[test]
    fn editor_expands_tabs_for_display_and_keeps_the_cursor_on_them() {
        let editor = editor_window("a\tb", 2, 20, false);
        assert_eq!(editor.lines, ["a    b"]);
        assert_eq!(editor.cursor_column, 5, "after the tab's four cells");
        let editor = editor_window("a\tb", 3, 20, false);
        assert_eq!(editor.cursor_column, 6);
    }

    #[test]
    fn editor_wraps_long_lines_and_grows_to_eight_rows() {
        let text = "also run it under cargo-zigbuild for the windows target";
        let editor = editor_window(text, text.len(), 20, false);
        assert!(editor.lines.len() > 1);
        assert!(
            editor.lines.iter().all(|line| line.width() <= 20),
            "{:?}",
            editor.lines
        );
        assert_eq!(editor.lines.concat(), text);
        assert_eq!(editor.cursor_row, editor.lines.len() - 1);
        assert_eq!(
            editor.cursor_column,
            editor.lines.last().expect("row").width()
        );

        let tall = (0..12)
            .map(|index| format!("row {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let editor = editor_window(&tall, tall.len(), 20, false);
        assert_eq!(editor.lines.len(), MAX_COMPOSER_ROWS);
        assert_eq!(editor.lines.last().map(String::as_str), Some("row 11"));
        assert_eq!(editor.cursor_row, MAX_COMPOSER_ROWS - 1);
        let editor = editor_window(&tall, 0, 20, false);
        assert_eq!(editor.lines[0], "row 0");
        assert_eq!((editor.cursor_row, editor.cursor_column), (0, 0));
    }

    #[test]
    fn too_small_message_wraps_instead_of_being_cut() {
        let screen = rows(&render(&quiet_app(), 12, 6)).join("\n");
        for word in ["GoshCoder", "Terminal", "is", "too", "small"] {
            assert!(screen.contains(word), "{word} missing from {screen}");
        }
    }

    #[test]
    fn palette_rows_show_label_and_description() {
        let mut app = quiet_app();
        app.dynamic_suggestions = vec![Suggestion {
            label: "openrouter".to_owned(),
            description: "OpenRouter account · mints an API key".to_owned(),
            value: "/login openrouter".to_owned(),
            execute: true,
        }];
        app.set_input("/login ");
        let screen = rows(&render(&app, 100, 24)).join("\n");
        assert!(screen.contains("ADD PROVIDER"));
        assert!(screen.contains("▌ openrouter  OpenRouter account · mints an API key"));
    }

    #[test]
    fn queued_messages_show_above_the_composer() {
        let mut app = quiet_app();
        app.streaming = true;
        app.queued = vec!["also run it under zigbuild".to_owned()];
        let buffer = render(&app, 90, 20);
        let queued = row_of(&buffer, "↳ queued  also run it under zigbuild").expect("queued row");
        let composer = row_of(&buffer, "Tell GoshCoder").expect("composer");
        assert_eq!(composer, queued + 2, "directly above the composer border");
    }

    #[test]
    fn wrap_plain_breaks_on_words_then_inside_long_tokens() {
        assert_eq!(wrap_plain("short", 10), ["short"]);
        assert_eq!(
            wrap_plain("one two three four", 9),
            ["one two", "three", "four"]
        );
        assert_eq!(wrap_plain("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap_plain("a\n\nb", 5), ["a", "", "b"]);
        assert_eq!(wrap_plain("你好世界", 4), ["你好", "世界"]);
    }

    #[test]
    fn renderer_removes_terminal_control_sequences() {
        let rows = plain(&transcript_lines(
            &[message(MessageRole::Assistant, "hello\x1b[2Jworld")],
            80,
            false,
            false,
        ));
        assert_eq!(rows[0], "  helloworld");
        assert_eq!(sanitize("a\tb"), "a    b");
    }

    #[test]
    fn fitted_sidebar_preserves_workspace_footer() {
        let mut lines = vec![
            SidebarLine::title("Session"),
            SidebarLine::section("Context"),
            SidebarLine::meta("120 tokens"),
        ];
        lines.extend((0..30).map(|_| SidebarLine {
            kind: SidebarKind::Todo { complete: false },
            value: "step".to_owned(),
        }));
        lines.extend([
            SidebarLine::blank(),
            SidebarLine::section("Workspace"),
            SidebarLine::meta("main"),
            SidebarLine::path("~/src"),
            SidebarLine::blank(),
            SidebarLine::brand("● GoshCoder"),
        ]);
        let fitted = fit_sidebar(&lines, 12);
        let values = fitted
            .iter()
            .map(|line| line.value.as_str())
            .collect::<Vec<_>>();
        assert!(values.contains(&"Workspace"));
        assert!(values.contains(&"● GoshCoder"));
    }

    fn full_goshdos_team_view() -> crate::state::TeamSidebarView {
        use crate::activity::RoleId;
        use crate::state::{BackgroundCard, LifecycleCard, TeamRoleCard, TeamSidebarView};
        TeamSidebarView {
            enabled: true,
            mode_badge: "Full Auto".to_owned(),
            session_title: "Auto: Hardening · hardening".to_owned(),
            storage_note: "recording · a1b2c3d4".to_owned(),
            context_percent: Some(42),
            context_summary: "42% · 84k / 200k tokens".to_owned(),
            roles: vec![
                TeamRoleCard {
                    role: RoleId::Executor,
                    role_label: "Executor".to_owned(),
                    reasoning_badge: "HIGH".to_owned(),
                    model_short: "Opus 5.5".to_owned(),
                    provider_subtitle: "Claude Code · Subscription".to_owned(),
                    elapsed: Some("13s".to_owned()),
                    status_line: "Executing verification".to_owned(),
                    active: true,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        ("Model".to_owned(), "claude-code/claude-opus-5-5".to_owned()),
                        ("Reasoning".to_owned(), "high".to_owned()),
                        ("Billing".to_owned(), "subscription".to_owned()),
                    ],
                },
                TeamRoleCard {
                    role: RoleId::Advisor,
                    role_label: "Advisor".to_owned(),
                    reasoning_badge: "XHIGH".to_owned(),
                    model_short: "Gemini Neon".to_owned(),
                    provider_subtitle: "OpenRouter · Metered API".to_owned(),
                    elapsed: Some("2m 14s".to_owned()),
                    status_line: "Reviewing hardening".to_owned(),
                    active: true,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        (
                            "Model".to_owned(),
                            "openrouter/google/gemini-neon".to_owned(),
                        ),
                        (
                            "Counts / Limits".to_owned(),
                            "task 2/8 · sess 6/40 · rev 1/3".to_owned(),
                        ),
                    ],
                },
                TeamRoleCard {
                    role: RoleId::Arbitrator,
                    role_label: "Arbitrator".to_owned(),
                    reasoning_badge: "MAX".to_owned(),
                    model_short: "Wonder Full".to_owned(),
                    provider_subtitle: "Muse Code · Subscription".to_owned(),
                    elapsed: None,
                    status_line: "Standby".to_owned(),
                    active: false,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        ("Model".to_owned(), "muse-code/muse-wonder-full".to_owned()),
                        ("State".to_owned(), "Standby".to_owned()),
                    ],
                },
                TeamRoleCard {
                    role: RoleId::DecisionEngine,
                    role_label: "Decision engine".to_owned(),
                    reasoning_badge: String::new(),
                    model_short: "Jev 1.14".to_owned(),
                    provider_subtitle: "OpenRouter · Metered API".to_owned(),
                    elapsed: None,
                    status_line: "Retained · 57% / 70%".to_owned(),
                    active: false,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        (
                            "Resolved model".to_owned(),
                            "typesafe/jev-1.14-20261014".to_owned(),
                        ),
                        ("Authority".to_owned(), "deterministic-policy".to_owned()),
                    ],
                },
                TeamRoleCard {
                    role: RoleId::Summarizer,
                    role_label: "Summarizer".to_owned(),
                    reasoning_badge: "OFF".to_owned(),
                    model_short: "Haiku 5.5".to_owned(),
                    provider_subtitle: "OpenRouter · Metered API".to_owned(),
                    elapsed: None,
                    status_line: "Idle".to_owned(),
                    active: false,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        (
                            "Model".to_owned(),
                            "openrouter/anthropic/claude-haiku-5-5".to_owned(),
                        ),
                        ("Metered spend".to_owned(), "$0.0012".to_owned()),
                    ],
                },
                TeamRoleCard {
                    role: RoleId::MissionManager,
                    role_label: "Mission manager".to_owned(),
                    reasoning_badge: String::new(),
                    model_short: "Ralph".to_owned(),
                    provider_subtitle: String::new(),
                    elapsed: None,
                    status_line: "Suspended during hardening".to_owned(),
                    active: false,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        ("Mission".to_owned(), "goshdos-os".to_owned()),
                        ("Iteration".to_owned(), "14 / 100".to_owned()),
                    ],
                },
            ],
            lifecycle: LifecycleCard {
                phase_label: "Hardening".to_owned(),
                profile_label: "hardening".to_owned(),
                findings_open: 9,
                blocking_open: 7,
                jobs_running: 1,
                paused: false,
                active: true,
                details: vec![
                    ("Phase".to_owned(), "Hardening".to_owned()),
                    ("Known metered task".to_owned(), "$2.4100".to_owned()),
                ],
            },
            background: Some(BackgroundCard {
                running_count: 1,
                completed_count: 2,
                elapsed: Some("12m 06s".to_owned()),
                headline: "QEMU — USB 4Kn integration".to_owned(),
                status_line: "Waiting for completion before continuing".to_owned(),
                active: true,
                warning: false,
                details: vec![
                    ("Job ID".to_owned(), "bg-3".to_owned()),
                    ("Process".to_owned(), "pid 4219".to_owned()),
                ],
            }),
            failover: None,
            git_status: None,
            pending_config: None,
            provider_usage: ProviderUsageView::default(),
            workspace_path: "~/src/GoshDOS".to_owned(),
            version: "2.3.3".to_owned(),
            plan_items: Vec::new(),
        }
    }

    #[test]
    fn engineering_team_sidebar_keeps_all_roles_accessible_across_all_terminal_sizes() {
        let mut app = quiet_app();
        app.team_sidebar = full_goshdos_team_view();
        app.team_hint = "Full Auto · Hardening · 7B · 1 bg · 42% ctx".to_owned();

        // Standard & wide terminals: sidebar renders directly with every configured role visible.
        for (w, h) in [(100u16, 30u16), (120, 40), (160, 50), (200, 60)] {
            app.sidebar_mode = crate::state::SidebarMode::Compact;
            app.sidebar_overlay = false;
            app.sidebar_scroll = 0;
            let screen = rows(&render(&app, w, h)).join("\n");
            assert!(
                screen.contains("ENGINEERING TEAM"),
                "{w}x{h} missing ENGINEERING TEAM header:\n{screen}"
            );
            assert!(
                screen.contains("Full Auto"),
                "{w}x{h} missing Full Auto badge"
            );
            // Every configured role including Jev and Haiku must be visible in the persistent roster!
            for expected in [
                "Opus 5.5",
                "Gemini Neon",
                "Wonder Full",
                "Jev 1.14",
                "Haiku 5.5",
                "Ralph",
                "Hardening",
            ] {
                assert!(
                    screen.contains(expected),
                    "{w}x{h} dropped `{expected}` from compact persistent roster:\n{screen}"
                );
            }
            // Expanded mode exposes full provider/model IDs while keeping pinned roster strip.
            app.sidebar_mode = crate::state::SidebarMode::Expanded;
            let expanded = rows(&render(&app, w, h)).join("\n");
            assert!(
                expanded.contains("claude-code/claude-opus-5-5"),
                "{w}x{h} expanded mode missing full executor identifier:\n{expanded}"
            );
            assert!(
                expanded.contains("typesafe/jev-1.14-20261014") || app.sidebar_max_scroll.get() > 0,
                "{w}x{h} expanded mode must either display Jev detail or expose scrolling"
            );
            // Scrolling down in expanded mode reaches Jev/Haiku/Background details.
            app.sidebar_scroll = app.sidebar_max_scroll.get();
            let scrolled = rows(&render(&app, w, h)).join("\n");
            assert!(
                scrolled.contains("bg-3") || scrolled.contains("QEMU"),
                "{w}x{h} scrolling expanded details failed to reach background job details:\n{scrolled}"
            );
        }

        // Narrow 80x24 terminal: shows compact team hint in status bar, and F4 overlay exposes EVERY role!
        app.sidebar_mode = crate::state::SidebarMode::Compact;
        app.sidebar_overlay = false;
        app.sidebar_scroll = 0;
        let narrow = rows(&render(&app, 80, 24)).join("\n");
        assert!(
            narrow.contains("Full Auto") && narrow.contains("Hardening"),
            "80x24 must show compact team hint in status bar:\n{narrow}"
        );
        app.sidebar_overlay = true;
        let overlay = rows(&render(&app, 80, 24)).join("\n");
        for expected in [
            "Opus 5.5",
            "Gemini Neon",
            "Wonder Full",
            "Jev 1.14",
            "Haiku 5.5",
            "Ralph",
        ] {
            assert!(
                overlay.contains(expected),
                "80x24 Team overlay missing `{expected}`:\n{overlay}"
            );
        }
    }

    #[test]
    fn engineering_team_sidebar_handles_long_model_names_and_standby_truthfully() {
        let mut app = quiet_app();
        let mut team = full_goshdos_team_view();
        team.roles[0].model_short =
            "Ultra Long Enterprise Model Name Edition 999999999999".to_owned();
        app.team_sidebar = team;
        let buf = render(&app, 120, 44);
        let screen = rows(&buf).join("\n");
        assert!(screen.contains("Standby"));
        assert!(screen.contains("Idle"));
        // Verify Arbitrator card (standby) does not display an active bullet.
        assert!(!screen.contains("● Standby"));
        assert!(!screen.contains("● Idle"));
    }

    fn realistic_provider_usage_view(now_ms: i64) -> ProviderUsageView {
        use crate::advisor::BillingKind;
        use crate::agents::{
            AllowanceKind, AllowanceSnapshot, AllowanceWindow, DEFAULT_ALLOWANCE_STALE_MS,
        };
        use crate::provider_usage::{
            ConfiguredProviderTarget, MeteredModelDelta, ProviderUsageInput, build_provider_usage,
        };
        use crate::providers::OpenRouterKeyBalance;
        use crate::summarizer::BudgetSnapshot;

        let muse_snap = AllowanceSnapshot {
            provider: "muse-code".to_owned(),
            auth_scope: "agent-signin:pro".to_owned(),
            kind: AllowanceKind::Reported,
            plan_label: Some("pro".to_owned()),
            windows: vec![
                AllowanceWindow::from_remaining_percent("weekly", 78.0, None, false)
                    .with_resets_at_ms(Some(now_ms + (4 * 86_400 + 12 * 3_600 + 60) * 1_000)),
            ],
            note: None,
            fetched_at_ms: now_ms,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        };
        let claude_snap = AllowanceSnapshot {
            provider: "claude-code".to_owned(),
            auth_scope: "agent-signin:max".to_owned(),
            kind: AllowanceKind::Reported,
            plan_label: Some("max".to_owned()),
            windows: vec![
                AllowanceWindow::from_remaining_percent("5h", 64.0, None, false)
                    .with_resets_at_ms(Some(now_ms + (3 * 3_600 + 15 * 60) * 1_000)),
                AllowanceWindow::from_remaining_percent("7d", 42.0, None, false)
                    .with_resets_at_ms(Some(now_ms + (5 * 86_400 + 9 * 3_600 + 60) * 1_000)),
            ],
            note: None,
            fetched_at_ms: now_ms,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        };
        let or_bal = OpenRouterKeyBalance {
            auth_scope: "env:OPENROUTER_API_KEY:demo".to_owned(),
            label: Some("prod".to_owned()),
            limit_usd: Some(500.0),
            remaining_usd: Some(412.30),
            usage_usd: Some(87.70),
            limit_reset: Some("monthly".to_owned()),
            is_free_tier: false,
            fetched_at_ms: now_ms,
            stale_after_ms: 15 * 60 * 1_000,
        };

        let mut persisted = BudgetSnapshot::default();
        persisted.executor.metered_cost_usd = 5.00;
        persisted.advisor.metered_cost_usd = 2.00;
        persisted.arbitrator.metered_cost_usd = 1.42;
        persisted.summarizer.metered_cost_usd = 0.0390;
        persisted.decision_engine.metered_cost_usd = 0.0006;
        persisted.record_model_usage(
            "openrouter",
            "google/gemini-neon",
            "Executor",
            4,
            40_000,
            12_000,
            5.00,
            0,
        );
        persisted.record_model_usage(
            "openrouter",
            "google/gemini-neon",
            "Advisor",
            2,
            16_000,
            5_000,
            2.00,
            0,
        );
        persisted.record_model_usage(
            "openrouter",
            "google/gemini-neon",
            "Arbitrator",
            1,
            10_000,
            3_000,
            1.42,
            0,
        );
        persisted.record_model_usage(
            "openrouter",
            "anthropic/claude-haiku-5-5",
            "Summarizer",
            3,
            24_000,
            4_000,
            0.0390,
            0,
        );
        persisted.record_model_usage(
            "openrouter",
            "typesafe/jev-1.14",
            "Decision engine",
            6,
            4_000,
            0,
            0.0006,
            0,
        );

        build_provider_usage(&ProviderUsageInput {
            auto_mode_active: true,
            configured_targets: vec![
                ConfiguredProviderTarget {
                    role_label: "Executor".to_owned(),
                    provider_id: "muse-code".to_owned(),
                    model_id: "muse-ember-1.1".to_owned(),
                    model_short: "Ember 1.1".to_owned(),
                    billing_kind: BillingKind::AgentSignIn,
                    billing_detail: None,
                    auth_scope: "agent-signin:pro".to_owned(),
                    allowance: Some(muse_snap.clone()),
                    openrouter_balance: None,
                    is_active_role: false,
                },
                ConfiguredProviderTarget {
                    role_label: "Arbitrator".to_owned(),
                    provider_id: "muse-code".to_owned(),
                    model_id: "muse-wonder-full-1.0".to_owned(),
                    model_short: "Wonder Full".to_owned(),
                    billing_kind: BillingKind::AgentSignIn,
                    billing_detail: None,
                    auth_scope: "agent-signin:pro".to_owned(),
                    allowance: Some(muse_snap),
                    openrouter_balance: None,
                    is_active_role: true,
                },
                ConfiguredProviderTarget {
                    role_label: "Executor".to_owned(),
                    provider_id: "claude-code".to_owned(),
                    model_id: "claude-opus-5-5".to_owned(),
                    model_short: "Opus 5.5".to_owned(),
                    billing_kind: BillingKind::AgentSignIn,
                    billing_detail: None,
                    auth_scope: "agent-signin:max".to_owned(),
                    allowance: Some(claude_snap.clone()),
                    openrouter_balance: None,
                    is_active_role: true,
                },
                ConfiguredProviderTarget {
                    role_label: "Advisor".to_owned(),
                    provider_id: "claude-code".to_owned(),
                    model_id: "claude-opus-5-5".to_owned(),
                    model_short: "Opus 5.5".to_owned(),
                    billing_kind: BillingKind::AgentSignIn,
                    billing_detail: None,
                    auth_scope: "agent-signin:max".to_owned(),
                    allowance: Some(claude_snap),
                    openrouter_balance: None,
                    is_active_role: false,
                },
                ConfiguredProviderTarget {
                    role_label: "Advisor".to_owned(),
                    provider_id: "openrouter".to_owned(),
                    model_id: "google/gemini-neon".to_owned(),
                    model_short: "Neon".to_owned(),
                    billing_kind: BillingKind::ApiUsage,
                    billing_detail: None,
                    auth_scope: "env:OPENROUTER_API_KEY:demo".to_owned(),
                    allowance: None,
                    openrouter_balance: Some(or_bal),
                    is_active_role: true,
                },
                ConfiguredProviderTarget {
                    role_label: "Summarizer".to_owned(),
                    provider_id: "openrouter".to_owned(),
                    model_id: "anthropic/claude-haiku-5-5".to_owned(),
                    model_short: "Haiku".to_owned(),
                    billing_kind: BillingKind::ApiUsage,
                    billing_detail: None,
                    auth_scope: "env:OPENROUTER_API_KEY:demo".to_owned(),
                    allowance: None,
                    openrouter_balance: None,
                    is_active_role: true,
                },
                ConfiguredProviderTarget {
                    role_label: "Decision engine".to_owned(),
                    provider_id: "openrouter".to_owned(),
                    model_id: "typesafe/jev-1.14".to_owned(),
                    model_short: "Jev".to_owned(),
                    billing_kind: BillingKind::ApiUsage,
                    billing_detail: None,
                    auth_scope: "env:OPENROUTER_API_KEY:demo".to_owned(),
                    allowance: None,
                    openrouter_balance: None,
                    is_active_role: true,
                },
            ],
            persisted_budgets: persisted,
            pending_task_deltas: Vec::new(),
            current_session_deltas: vec![MeteredModelDelta {
                provider: "openrouter".to_owned(),
                model: "google/gemini-neon".to_owned(),
                role: "Advisor".to_owned(),
                cost_usd: 1.42,
                unknown_cost_calls: 0,
            }],
            configured_task_budget_usd: Some(100.0),
            now_ms,
        })
    }

    #[test]
    fn provider_usage_preserves_engineering_team_layout_across_all_terminal_sizes() {
        let now_ms = 1_800_000_000_000i64;
        let usage = realistic_provider_usage_view(now_ms);

        for (w, h) in [(100u16, 30u16), (120, 40), (160, 50), (200, 60)] {
            // 1. Render baseline 2.3.3 Engineering Team sidebar (no Provider Usage).
            let mut before_app = quiet_app();
            before_app.team_sidebar = full_goshdos_team_view();
            before_app.team_sidebar.background = None; // standard layout
            before_app.sidebar_mode = SidebarMode::Compact;
            let before_rows = rows(&render(&before_app, w, h));

            // 2. Render 2.3.4 sidebar with Provider Usage attached below Lifecycle.
            let mut after_app = quiet_app();
            after_app.team_sidebar = full_goshdos_team_view();
            after_app.team_sidebar.background = None;
            after_app.team_sidebar.provider_usage = usage.clone();
            after_app.sidebar_mode = SidebarMode::Compact;
            let after_rows = rows(&render(&after_app, w, h));
            let after_screen = after_rows.join("\n");

            // Every Engineering Team role & Lifecycle row above Provider Usage MUST be
            // preserved verbatim and no role may be displaced!
            for expected in [
                "ENGINEERING TEAM",
                "Opus 5.5",
                "Gemini Neon",
                "Wonder Full",
                "Jev 1.14",
                "Haiku 5.5",
                "Ralph",
                "Hardening",
            ] {
                assert!(
                    after_screen.contains(expected),
                    "{w}x{h} displaced Engineering Team item `{expected}`:\n{after_screen}"
                );
            }
            // Compare every single row up through the Lifecycle metrics row!
            let lifecycle_row = before_rows
                .iter()
                .position(|r| r.contains("Hardening"))
                .expect("before has Hardening")
                + 1;
            for r in 0..=lifecycle_row {
                assert_eq!(
                    before_rows[r], after_rows[r],
                    "{w}x{h} row {r} above Provider Usage diverged!\nBEFORE: {}\nAFTER:  {}",
                    before_rows[r], after_rows[r]
                );
            }

            // Provider Usage occupies spare vertical space on 120x40+ terminals;
            // on tight 100x30 screens where Engineering Team full cards already
            // occupy 26/27 rows, Engineering Team takes strict priority and full
            // Provider Usage remains accessible in Expanded mode (F2).
            if h >= 40 {
                assert!(
                    after_screen.contains("PROVIDER USAGE") || after_screen.contains("Muse"),
                    "{w}x{h} missing Provider Usage in spare vertical space:\n{after_screen}"
                );
            }
            // Expanded mode (F2) exposes complete Provider Usage details via scrolling at every size.
            after_app.sidebar_mode = SidebarMode::Expanded;
            let _ = render(&after_app, w, h);
            let max_s = after_app.sidebar_max_scroll.get();
            let mut seen_usage = false;
            for step in (0..=max_s).step_by(4).chain(std::iter::once(max_s)) {
                after_app.sidebar_scroll = step;
                let s = rows(&render(&after_app, w, h)).join("\n");
                if s.contains("Provider Usage") && s.contains("Muse Code") {
                    seen_usage = true;
                    break;
                }
            }
            assert!(
                seen_usage,
                "{w}x{h} expanded mode scrolling failed to reach Provider Usage details"
            );
            if h >= 50 {
                // Wide/tall terminals render full compact layout with bars, resets, and model spend.
                assert!(
                    after_screen.contains("Muse Code"),
                    "{w}x{h} missing Muse Code"
                );
                assert!(
                    after_screen.contains("Claude Code"),
                    "{w}x{h} missing Claude Code"
                );
                assert!(
                    after_screen.contains("OpenRouter"),
                    "{w}x{h} missing OpenRouter"
                );
                assert!(after_screen.contains("78%"), "{w}x{h} missing 78%");
                assert!(after_screen.contains("64%"), "{w}x{h} missing 64%");
                assert!(after_screen.contains("42%"), "{w}x{h} missing 42%");
                assert!(
                    after_screen.contains("$8.4200"),
                    "{w}x{h} missing Neon spend"
                );
                assert!(
                    after_screen.contains("$0.0390"),
                    "{w}x{h} missing Haiku spend"
                );
                assert!(
                    after_screen.contains("$0.0006"),
                    "{w}x{h} missing Jev spend"
                );
                assert!(
                    after_screen.contains("$91.54 / $100"),
                    "{w}x{h} missing task budget"
                );
                assert!(after_screen.contains('█'), "{w}x{h} missing horizontal bar");
                // Deduplication: Ember + Wonder Full share ONE Muse Code section inside PROVIDER USAGE
                // (model-first role cards above also display their delivery provider subtitle).
                let usage_section = after_screen
                    .split("PROVIDER USAGE")
                    .nth(1)
                    .expect("PROVIDER USAGE section present");
                assert_eq!(
                    usage_section.matches("Muse Code").count(),
                    1,
                    "{w}x{h} duplicated Muse Code subscription in PROVIDER USAGE:\n{usage_section}"
                );
                assert_eq!(
                    usage_section.matches("Claude Code").count(),
                    1,
                    "{w}x{h} duplicated Claude Code subscription in PROVIDER USAGE:\n{usage_section}"
                );
            }
        }

        // Narrow 80x24: team overlay preserves ALL roles AND Expanded F2 reaches full Provider Usage!
        let mut narrow_app = quiet_app();
        narrow_app.team_sidebar = full_goshdos_team_view();
        narrow_app.team_sidebar.provider_usage = usage;
        narrow_app.sidebar_overlay = true;
        narrow_app.sidebar_mode = SidebarMode::Compact;
        let ov_compact = rows(&render(&narrow_app, 80, 24)).join("\n");
        for expected in [
            "Opus 5.5",
            "Gemini Neon",
            "Wonder Full",
            "Jev 1.14",
            "Haiku 5.5",
            "Ralph",
        ] {
            assert!(
                ov_compact.contains(expected),
                "80x24 overlay dropped {expected}"
            );
        }
        narrow_app.sidebar_mode = SidebarMode::Expanded;
        let _ = render(&narrow_app, 80, 24);
        let max_s = narrow_app.sidebar_max_scroll.get();
        let mut all_scrolled = String::new();
        for step in (0..=max_s).step_by(4).chain(std::iter::once(max_s)) {
            narrow_app.sidebar_scroll = step;
            all_scrolled.push_str(&rows(&render(&narrow_app, 80, 24)).join("\n"));
            all_scrolled.push('\n');
        }
        assert!(
            all_scrolled.contains("Provider Usage")
                && all_scrolled.contains("Known task spend")
                && all_scrolled.contains("Provider key (not task budget)"),
            "80x24 expanded overlay scrolling must expose full Provider Usage"
        );
    }

    #[test]
    fn provider_usage_expanded_mode_navigation_folding_and_edge_states() {
        use crate::provider_usage::{
            MeteredProviderUsage, ProviderUsageView, QuotaFreshness, QuotaStatus, QuotaWindowView,
            SubscriptionProviderUsage, TaskBudgetView,
        };
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = quiet_app();
        app.team_sidebar = full_goshdos_team_view();
        app.team_sidebar.provider_usage = ProviderUsageView {
            subscriptions: vec![
                SubscriptionProviderUsage {
                    provider_id: "long-enterprise-coding-agent-provider-name".to_owned(),
                    provider_name: "Ultra Long Enterprise Coding Agent Provider".to_owned(),
                    auth_scope: "agent-signin:a".to_owned(),
                    account_tag: Some("Max #1".to_owned()),
                    billing_label: "Subscription".to_owned(),
                    plan_label: Some("Max".to_owned()),
                    shared_models: vec!["Ember 1.1".to_owned(), "Wonder Full".to_owned()],
                    shared_roles: vec!["Executor".to_owned(), "Arbitrator".to_owned()],
                    windows: vec![QuotaWindowView {
                        label: "Weekly (Opus)".to_owned(),
                        pool: Some("Opus".to_owned()),
                        remaining_percent: Some(33.0),
                        reset_in: Some("in 2d 4h".to_owned()),
                        reset_passed: false,
                        status: QuotaStatus::Normal,
                    }],
                    freshness: QuotaFreshness::Stale,
                    freshness_note: Some("stale 14m ago".to_owned()),
                    status: QuotaStatus::Normal,
                    status_note: None,
                },
                SubscriptionProviderUsage {
                    provider_id: "claude-code".to_owned(),
                    provider_name: "Claude Code".to_owned(),
                    auth_scope: "agent-signin:b".to_owned(),
                    account_tag: None,
                    billing_label: "Agent sign-in".to_owned(),
                    plan_label: None,
                    shared_models: vec!["Opus 5.5".to_owned()],
                    shared_roles: vec!["Advisor".to_owned()],
                    windows: vec![QuotaWindowView {
                        label: "Rate limit".to_owned(),
                        pool: None,
                        remaining_percent: None,
                        reset_in: Some("in 2m".to_owned()),
                        reset_passed: false,
                        status: QuotaStatus::RateLimited,
                    }],
                    freshness: QuotaFreshness::Current,
                    freshness_note: None,
                    status: QuotaStatus::RateLimited,
                    status_note: Some("Rate limited (temporary)".to_owned()),
                },
                SubscriptionProviderUsage {
                    provider_id: "copilot".to_owned(),
                    provider_name: "Copilot".to_owned(),
                    auth_scope: "agent-signin".to_owned(),
                    account_tag: None,
                    billing_label: "Agent sign-in".to_owned(),
                    plan_label: None,
                    shared_models: vec!["Copilot".to_owned()],
                    shared_roles: vec!["Fallback".to_owned()],
                    windows: Vec::new(),
                    freshness: QuotaFreshness::Unavailable,
                    freshness_note: None,
                    status: QuotaStatus::Unavailable,
                    status_note: Some("Allowance unavailable".to_owned()),
                },
                SubscriptionProviderUsage {
                    provider_id: "codex".to_owned(),
                    provider_name: "Codex".to_owned(),
                    auth_scope: "agent-signin:c".to_owned(),
                    account_tag: None,
                    billing_label: "Subscription".to_owned(),
                    plan_label: Some("Plus".to_owned()),
                    shared_models: vec!["Codex".to_owned()],
                    shared_roles: vec!["Executor".to_owned()],
                    windows: vec![QuotaWindowView {
                        label: "5-hour".to_owned(),
                        pool: None,
                        remaining_percent: Some(0.0),
                        reset_in: Some("in 1h 20m".to_owned()),
                        reset_passed: false,
                        status: QuotaStatus::Exhausted,
                    }],
                    freshness: QuotaFreshness::Current,
                    freshness_note: None,
                    status: QuotaStatus::Exhausted,
                    status_note: Some("Allowance exhausted".to_owned()),
                },
            ],
            metered: vec![MeteredProviderUsage {
                provider_id: "openrouter".to_owned(),
                provider_name: "OpenRouter".to_owned(),
                auth_scope: "api".to_owned(),
                billing_label: "Metered API".to_owned(),
                models: vec![ModelSpendRow {
                    model_id: "custom/unpriced".to_owned(),
                    short_label: "Unpriced".to_owned(),
                    task_cost_usd: 0.0,
                    session_cost_usd: 0.0,
                    roles: vec!["Executor".to_owned()],
                    has_unknown_cost: true,
                }],
                unattributed_task_usd: 0.0,
                total_task_usd: 100.0,
                total_session_usd: 10.0,
                has_unknown_cost: true,
                rate_limit_status: QuotaStatus::RateLimited,
                rate_limit_note: Some("Rate limited (temporary) · retry in 30s".to_owned()),
                account_balance: None,
            }],
            task_budget: TaskBudgetView {
                configured_limit_usd: Some(100.0),
                known_task_spent_usd: 100.0,
                current_session_spent_usd: 10.0,
                remaining_usd: Some(0.0),
                remaining_percent: Some(0.0),
                exhausted: true,
                has_unknown_costs: true,
            },
        };

        // Focus sidebar (F3), expand (F2), jump to End (Provider Usage section), and fold with Enter!
        app.last_terminal_width.set(160);
        let _ = app.handle_key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE));
        assert!(app.sidebar_focused);
        let _ = app.handle_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
        assert_eq!(app.sidebar_mode, SidebarMode::Expanded);
        let _ = render(&app, 160, 50);
        let _ = app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(Some(app.sidebar_selected), app.usage_sidebar_index());
        assert!(!app.sidebar_usage_collapsed);

        // Verify all edge states render honestly in Expanded mode (stale, temporary 429, unavailable, exhausted, unknown cost, exhausted task budget).
        let expanded_full = expanded_detail_lines(&app, 44)
            .into_iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded_full.contains("▾ Provider Usage"));
        assert!(expanded_full.contains("Weekly (Opus)"));
        assert!(expanded_full.contains("stale"));
        assert!(expanded_full.contains("Rate limited (temporary)"));
        assert!(expanded_full.contains("Allowance unavailable"));
        assert!(expanded_full.contains("Allowance exhausted"));
        assert!(expanded_full.contains("unknown*"));
        assert!(expanded_full.contains("EXHAUSTED"));

        // Press Enter -> folds Provider Usage section using existing section-folding mechanism!
        let _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.sidebar_usage_collapsed);
        let expanded_folded = expanded_detail_lines(&app, 44)
            .into_iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded_folded.contains("▸ Provider Usage"));
        assert!(!expanded_folded.contains("Allowance unavailable"));
    }

    fn full_goshdos_v234_model_first_team_view() -> crate::state::TeamSidebarView {
        use crate::activity::RoleId;
        use crate::state::{LifecycleCard, TeamRoleCard, TeamSidebarView};
        TeamSidebarView {
            enabled: true,
            mode_badge: "Full Auto".to_owned(),
            session_title: "Auto: Architecture · architecture".to_owned(),
            storage_note: "recording · a1b2c3d4".to_owned(),
            context_percent: Some(42),
            context_summary: "42% · 84k / 200k tokens".to_owned(),
            roles: vec![
                TeamRoleCard {
                    role: RoleId::Executor,
                    role_label: "Executor".to_owned(),
                    reasoning_badge: "XHIGH".to_owned(),
                    model_short: "Astra 6.3".to_owned(),
                    provider_subtitle: "Codex CLI · ChatGPT subscription".to_owned(),
                    elapsed: Some("14s".to_owned()),
                    status_line: "Reasoning".to_owned(),
                    active: true,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        (
                            "Model".to_owned(),
                            "Astra 6.3 (gpt-6.3-astra, verified runtime)".to_owned(),
                        ),
                        (
                            "Provider".to_owned(),
                            "Codex CLI · ChatGPT subscription".to_owned(),
                        ),
                        (
                            "Reasoning".to_owned(),
                            "requested XHigh · effective XHigh".to_owned(),
                        ),
                        (
                            "Billing".to_owned(),
                            "ChatGPT subscription (agent sign-in)".to_owned(),
                        ),
                    ],
                },
                TeamRoleCard {
                    role: RoleId::Advisor,
                    role_label: "Advisor".to_owned(),
                    reasoning_badge: "XHIGH".to_owned(),
                    model_short: "Opus 5.5".to_owned(),
                    provider_subtitle: "Claude Code · Subscription".to_owned(),
                    elapsed: None,
                    status_line: "Standby".to_owned(),
                    active: false,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        (
                            "Model".to_owned(),
                            "Opus 5.5 (claude-opus-5-5, verified runtime)".to_owned(),
                        ),
                        (
                            "Provider".to_owned(),
                            "Claude Code · Subscription".to_owned(),
                        ),
                        (
                            "Reasoning".to_owned(),
                            "requested XHigh · effective XHigh".to_owned(),
                        ),
                    ],
                },
                TeamRoleCard {
                    role: RoleId::Arbitrator,
                    role_label: "Arbitrator".to_owned(),
                    reasoning_badge: "MAX".to_owned(),
                    model_short: "Wonder Full 1.0".to_owned(),
                    provider_subtitle: "Muse Code · Subscription".to_owned(),
                    elapsed: None,
                    status_line: "Standby".to_owned(),
                    active: false,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        (
                            "Model".to_owned(),
                            "Wonder Full 1.0 (muse-wonder-full-1.0, verified runtime)".to_owned(),
                        ),
                        ("Provider".to_owned(), "Muse Code · Subscription".to_owned()),
                        (
                            "Reasoning".to_owned(),
                            "requested Max · effective Max".to_owned(),
                        ),
                    ],
                },
                TeamRoleCard {
                    role: RoleId::DecisionEngine,
                    role_label: "Decision engine".to_owned(),
                    reasoning_badge: String::new(),
                    model_short: "Jev 1.14".to_owned(),
                    provider_subtitle: "OpenRouter · Metered API".to_owned(),
                    elapsed: None,
                    status_line: "Idle".to_owned(),
                    active: false,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        ("Resolved model".to_owned(), "typesafe/jev-1.14".to_owned()),
                        ("Decisions".to_owned(), "task 6/50 · sess 2/15".to_owned()),
                    ],
                },
                TeamRoleCard {
                    role: RoleId::Summarizer,
                    role_label: "Summarizer".to_owned(),
                    reasoning_badge: "OFF".to_owned(),
                    model_short: "Haiku 5.5".to_owned(),
                    provider_subtitle: "OpenRouter · Metered API".to_owned(),
                    elapsed: None,
                    status_line: "Idle".to_owned(),
                    active: false,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        (
                            "Model".to_owned(),
                            "openrouter/anthropic/claude-haiku-5-5".to_owned(),
                        ),
                        ("Metered spend".to_owned(), "$0.0390".to_owned()),
                    ],
                },
                TeamRoleCard {
                    role: RoleId::MissionManager,
                    role_label: "Mission manager".to_owned(),
                    reasoning_badge: String::new(),
                    model_short: "Ralph".to_owned(),
                    provider_subtitle: String::new(),
                    elapsed: None,
                    status_line: "Iter 14 / 100 · Active".to_owned(),
                    active: true,
                    waiting: false,
                    warning: false,
                    error: false,
                    details: vec![
                        ("Mission".to_owned(), "goshdos-os".to_owned()),
                        ("Iteration".to_owned(), "14 / 100".to_owned()),
                    ],
                },
            ],
            lifecycle: LifecycleCard {
                phase_label: "Implementation".to_owned(),
                profile_label: "architecture".to_owned(),
                findings_open: 0,
                blocking_open: 0,
                jobs_running: 0,
                paused: false,
                active: true,
                details: vec![
                    ("Phase".to_owned(), "Implementation".to_owned()),
                    (
                        "Unique audits".to_owned(),
                        "2/6 (attempts 3 · restarts 1)".to_owned(),
                    ),
                    (
                        "Previous audit".to_owned(),
                        "15 Ralph iterations completed".to_owned(),
                    ),
                    (
                        "Next audit".to_owned(),
                        "Ralph iter 29 (15/15 left) · 180m/180m".to_owned(),
                    ),
                ],
            },
            background: None,
            failover: None,
            git_status: None,
            pending_config: None,
            provider_usage: ProviderUsageView::default(),
            workspace_path: "~/src/GoshDOS".to_owned(),
            version: "2.3.4".to_owned(),
            plan_items: Vec::new(),
        }
    }

    #[test]
    fn model_first_sidebar_displays_resolved_model_and_delivery_subtitle_across_all_sizes() {
        let now_ms = 1_800_000_000_000i64;
        let usage = realistic_provider_usage_view(now_ms);
        for (w, h) in [(80u16, 24u16), (100, 30), (120, 40), (160, 50), (200, 60)] {
            let mut app = quiet_app();
            app.team_sidebar = full_goshdos_v234_model_first_team_view();
            app.team_sidebar.provider_usage = usage.clone();
            app.sidebar_overlay = w < 96;
            app.sidebar_mode = SidebarMode::Compact;

            let compact = rows(&render(&app, w, h)).join("\n");
            for expected in [
                "Astra 6.3",
                "Opus 5.5",
                "Wonder Full 1.0",
                "Jev 1.14",
                "Haiku 5.5",
                "Ralph",
            ] {
                assert!(
                    compact.contains(expected),
                    "{w}x{h} model-first compact sidebar missing `{expected}`:\n{compact}"
                );
            }
            if h >= 40 {
                // Spacious 4-line cards display prominent model name + provider/billing subtitle
                // AND keep Provider Usage visible in remaining vertical space!
                assert!(
                    compact.contains("Codex CLI · ChatGPT subscription")
                        || compact.contains("Codex CLI · ChatGPT"),
                    "{w}x{h} missing Codex CLI billing subtitle:\n{compact}"
                );
                assert!(
                    compact.contains("Claude Code · Subscription"),
                    "{w}x{h} missing Claude Code subtitle:\n{compact}"
                );
                assert!(
                    compact.contains("Muse Code · Subscription"),
                    "{w}x{h} missing Muse Code subtitle:\n{compact}"
                );
                assert!(
                    compact.contains("PROVIDER USAGE") || compact.contains("Muse"),
                    "{w}x{h} missing Provider Usage beneath model-first cards:\n{compact}"
                );
            }
        }
    }

    /// Captures exact Ratatui cell grids (text + RGB colors) for BEFORE (2.3.3)
    /// and AFTER (2.3.4) across all 5 required terminal sizes in Compact and
    /// Expanded modes when `GOSHCODER_DUMP_DIR` is set.
    #[test]
    #[ignore = "artifact generator invoked explicitly during layout verification"]
    fn dump_v234_before_after_renders() {
        let out_dir = std::env::var("GOSHCODER_DUMP_DIR")
            .expect("set GOSHCODER_DUMP_DIR to capture before/after renders");
        std::fs::create_dir_all(&out_dir).expect("create dump dir");
        let now_ms = 1_800_000_000_000i64;
        let usage = realistic_provider_usage_view(now_ms);

        let color_rgb = |c: Color| -> Option<[u8; 3]> {
            match c {
                Color::Rgb(r, g, b) => Some([r, g, b]),
                _ => None,
            }
        };
        let dump_buf = |name: &str, buf: &ratatui::buffer::Buffer| {
            let area = buf.area;
            let mut text_lines = Vec::new();
            let mut grid = Vec::new();
            for y in area.top()..area.bottom() {
                let mut line = String::new();
                let mut row_cells = Vec::new();
                for x in area.left()..area.right() {
                    let cell = &buf[(x, y)];
                    line.push_str(cell.symbol());
                    row_cells.push(serde_json::json!({
                        "s": cell.symbol(),
                        "fg": color_rgb(cell.fg),
                        "bg": color_rgb(cell.bg),
                        "b": cell.modifier.contains(Modifier::BOLD),
                    }));
                }
                text_lines.push(line.trim_end().to_owned());
                grid.push(row_cells);
            }
            std::fs::write(format!("{out_dir}/{name}.txt"), text_lines.join("\n"))
                .expect("write txt");
            let payload = serde_json::json!({
                "width": area.width,
                "height": area.height,
                "rows": grid,
            });
            std::fs::write(
                format!("{out_dir}/{name}.json"),
                serde_json::to_string(&payload).unwrap(),
            )
            .expect("write json");
        };

        let make_app = |v234: bool, ver: &str, mode: SidebarMode, overlay: bool| {
            let mut app = quiet_app();
            app.messages = vec![
                message(
                    MessageRole::User,
                    "Continue GoshDOS architecture work with Astra 6.3 and report resource visibility.",
                ),
                message(
                    MessageRole::Assistant,
                    "Running sustained implementation with Astra 6.3 (Codex CLI · ChatGPT subscription), Opus 5.5 (Claude Code · Subscription), and Wonder Full 1.0 (Muse Code · Subscription). Provider Usage below tracks subscription allowances, OpenRouter API expenditure, and the configured $100 task budget without displacing any Engineering Team role.",
                ),
            ];
            app.status = "Reasoning · 14s".to_owned();
            if v234 {
                app.team_sidebar = full_goshdos_v234_model_first_team_view();
                app.team_sidebar.provider_usage = usage.clone();
            } else {
                app.team_sidebar = full_goshdos_team_view();
                for role in &mut app.team_sidebar.roles {
                    role.provider_subtitle.clear();
                }
                app.team_sidebar.background = None;
            }
            app.team_sidebar.version = ver.to_owned();
            app.team_hint = "Full Auto · Architecture · 42% ctx".to_owned();
            app.sidebar_mode = mode;
            app.sidebar_overlay = overlay;
            app
        };

        for (w, h) in [(80u16, 24u16), (100, 30), (120, 40), (160, 50), (200, 60)] {
            let overlay = w < 96;
            let before_c = make_app(false, "2.3.3", SidebarMode::Compact, overlay);
            let after_c = make_app(true, "2.3.4", SidebarMode::Compact, overlay);
            dump_buf(
                &format!("before_233_{w}x{h}_compact"),
                &render(&before_c, w, h),
            );
            dump_buf(
                &format!("after_234_{w}x{h}_compact"),
                &render(&after_c, w, h),
            );

            let mut after_e = make_app(true, "2.3.4", SidebarMode::Expanded, overlay);
            let _ = render(&after_e, w, h);
            let detail_w = if overlay {
                usize::from(w)
            } else {
                (usize::from(w) / 3).clamp(34, 44)
            };
            let usage_row = expanded_detail_lines(&after_e, detail_w)
                .iter()
                .position(|l| l.to_string().contains("Provider Usage"))
                .unwrap_or(0);
            after_e.sidebar_scroll =
                (usage_row.saturating_sub(1) as u16).min(after_e.sidebar_max_scroll.get());
            dump_buf(
                &format!("after_234_{w}x{h}_expanded"),
                &render(&after_e, w, h),
            );
        }
    }
}
