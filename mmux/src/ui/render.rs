//! Drawing the shared UI into a ratatui buffer.

use std::collections::{HashMap, HashSet};

use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, StatefulWidget, Widget, Wrap};

use crate::session::{Project, Session};
use crate::theme::ACCENT;
use crate::ui::{Mode, Rendered, UiState, help};

const INACTIVE_BORDER: Color = Color::Rgb(0x65, 0x7b, 0x83);
const STATUS_FG: Color = Color::Rgb(0xff, 0xff, 0xff);

pub fn render(
    session: &Session,
    ui: &UiState,
    area: Rect,
    memories: usize,
    integration_warning: Option<&str>,
) -> Rendered {
    let mut buffer = Buffer::empty(area);
    let mut cursor = None;
    if area.height == 0 || area.width == 0 {
        return Rendered { buffer, cursor };
    }

    let (content, status) = if area.height >= 2 {
        (
            Rect::new(area.x, area.y, area.width, area.height - 1),
            Some(Rect::new(area.x, area.y + area.height - 1, area.width, 1)),
        )
    } else {
        (area, None)
    };

    // Panels fill the screen above the persistent status bar.
    if matches!(
        ui.mode,
        Mode::Projects | Mode::Memory | Mode::Help | Mode::Prompt
    ) {
        cursor = match ui.mode {
            Mode::Projects => {
                render_projects(ui, session, content, &mut buffer);
                None
            }
            Mode::Memory => {
                render_memory(ui, session, content, &mut buffer, integration_warning);
                None
            }
            Mode::Help => {
                render_help(ui, content, &mut buffer);
                None
            }
            Mode::Prompt => render_prompt(ui, content, &mut buffer),
            Mode::Normal => None,
        };
        if let Some(status) = status {
            render_status(ui, session, memories, status, &mut buffer);
        }
        return Rendered { buffer, cursor };
    }

    if let Some(project) = session.active_project() {
        if project.layout.is_some() {
            render_project(project, content, &mut buffer, &mut cursor, ui.mode);
        } else {
            render_message(&mut buffer, content, "No panes.  C-v 2 to open one.");
        }
    }

    if ui.prefix {
        cursor = None;
    }
    if let Some(status) = status {
        render_status(ui, session, memories, status, &mut buffer);
    }

    Rendered { buffer, cursor }
}

fn render_project(
    project: &Project,
    area: Rect,
    buffer: &mut Buffer,
    cursor: &mut Option<(u16, u16)>,
    mode: Mode,
) {
    let rects = project.geometry(area);
    for (pane_id, rect) in &rects {
        if let Some(pane) = project.panes.get(pane_id) {
            render_pane(pane, *rect, buffer);
            if mode == Mode::Normal && project.focus == Some(*pane_id) {
                *cursor = pane_cursor(pane, *rect);
            }
        }
    }
    draw_pane_borders(&rects, project.focus, area, buffer);
}

/// Borders live only in the one-cell gaps between panes. Screen edges are left
/// bare. Inactive borders are painted first, then the focused pane's border,
/// so a shared edge next to the selected pane is highlighted.
fn draw_pane_borders(
    rects: &[(crate::session::PaneId, Rect)],
    focus: Option<crate::session::PaneId>,
    area: Rect,
    buffer: &mut Buffer,
) {
    let content: Vec<Rect> = rects.iter().map(|(_, rect)| *rect).collect();
    let mut borders: HashMap<(u16, u16), Color> = HashMap::new();
    let inside_content = |x: u16, y: u16| {
        content.iter().any(|rect| {
            x >= rect.x
                && x < rect.x.saturating_add(rect.width)
                && y >= rect.y
                && y < rect.y.saturating_add(rect.height)
        })
    };
    let mut add = |x: u16, y: u16, color: Color| {
        if x < area.x.saturating_add(area.width)
            && y < area.y.saturating_add(area.height)
            && !inside_content(x, y)
        {
            let entry = borders.entry((x, y)).or_insert(color);
            if color == ACCENT {
                *entry = ACCENT;
            }
        }
    };

    for (pane_id, rect) in rects {
        let color = if Some(*pane_id) == focus {
            ACCENT
        } else {
            INACTIVE_BORDER
        };
        let bottom = rect.y.saturating_add(rect.height);
        let right = rect.x.saturating_add(rect.width);
        if rect.y > area.y {
            for x in rect.x..right {
                add(x, rect.y - 1, color);
            }
        }
        if bottom < area.y.saturating_add(area.height) {
            for x in rect.x..right {
                add(x, bottom, color);
            }
        }
        if rect.x > area.x {
            for y in rect.y..bottom {
                add(rect.x - 1, y, color);
            }
        }
        if right < area.x.saturating_add(area.width) {
            for y in rect.y..bottom {
                add(right, y, color);
            }
        }
    }

    let cells: HashSet<(u16, u16)> = borders.keys().copied().collect();
    for ((x, y), color) in borders {
        let symbol = border_symbol((x, y), &cells);
        if let Some(cell) = buffer.cell_mut((x, y)) {
            cell.set_symbol(symbol);
            cell.set_style(Style::default().fg(color));
        }
    }
}

fn border_symbol((x, y): (u16, u16), cells: &HashSet<(u16, u16)>) -> &'static str {
    let up = y > 0 && cells.contains(&(x, y - 1));
    let down = cells.contains(&(x, y.saturating_add(1)));
    let left = x > 0 && cells.contains(&(x - 1, y));
    let right = cells.contains(&(x.saturating_add(1), y));
    let mask =
        u8::from(up) | (u8::from(down) << 1) | (u8::from(left) << 2) | (u8::from(right) << 3);
    match mask {
        3 => "│",
        12 => "─",
        5 => "┘",
        9 => "└",
        6 => "┐",
        10 => "┌",
        7 => "┤",
        11 => "├",
        13 => "┴",
        14 => "┬",
        15 => "┼",
        1 | 2 => "│",
        4 | 8 => "─",
        _ => "│",
    }
}

fn render_pane(pane: &crate::session::pane::Pane, area: Rect, buffer: &mut Buffer) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (screen_rows, screen_cols) = pane.size();
    let rows = screen_rows.min(area.height);
    let cols = screen_cols.min(area.width);
    pane.with_screen(|screen| {
        for row in 0..rows {
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let symbol = cell.contents();
                let style = cell_style(cell);
                if symbol.is_empty() && cell.bgcolor() == vt100::Color::Default {
                    continue;
                }
                let x = area.x + col;
                let y = area.y + row;
                if let Some(target) = buffer.cell_mut((x, y)) {
                    target.set_symbol(if symbol.is_empty() { " " } else { symbol });
                    target.set_style(style);
                }
            }
        }
    });
}

fn pane_cursor(pane: &crate::session::pane::Pane, area: Rect) -> Option<(u16, u16)> {
    pane.with_screen(|screen| {
        if screen.hide_cursor() {
            return None;
        }
        let (row, col) = screen.cursor_position();
        let (rows, cols) = screen.size();
        if row >= rows.get() || col >= cols.get() {
            return None;
        }
        let x = area.x + col;
        let y = area.y + row;
        if x < area.x + area.width && y < area.y + area.height {
            Some((x, y))
        } else {
            None
        }
    })
}

fn cell_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::default()
        .fg(vt_color(cell.fgcolor()))
        .bg(vt_color(cell.bgcolor()));
    let mut modifiers = Modifier::empty();
    if cell.bold() {
        modifiers.insert(Modifier::BOLD);
    }
    if cell.italic() {
        modifiers.insert(Modifier::ITALIC);
    }
    if cell.underline() {
        modifiers.insert(Modifier::UNDERLINED);
    }
    if cell.inverse() {
        modifiers.insert(Modifier::REVERSED);
    }
    style = style.add_modifier(modifiers);
    style
}

fn vt_color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(index) => Color::Indexed(index),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn render_message(buffer: &mut Buffer, area: Rect, text: &str) {
    let y = area.y + area.height / 2;
    let x = area.x + area.width.saturating_sub(text.chars().count() as u16) / 2;
    buffer.set_stringn(
        x,
        y,
        text,
        area.width as usize,
        Style::default().fg(Color::Gray),
    );
}

fn render_status(
    ui: &UiState,
    session: &Session,
    memories: usize,
    area: Rect,
    buffer: &mut Buffer,
) {
    let style = Style::default().fg(STATUS_FG).bg(ACCENT);
    for x in area.x..area.x + area.width {
        if let Some(cell) = buffer.cell_mut((x, area.y)) {
            cell.set_symbol(" ");
            cell.set_style(style);
        }
    }

    let project = session
        .active_project()
        .map(|project| project.name.as_str())
        .unwrap_or("projects");
    let noun = if memories == 1 { "memory" } else { "memories" };
    let left = format!("mmux  {project}  {memories} {noun}");
    let left = truncate(&left, area.width as usize);
    buffer.set_stringn(area.x, area.y, &left, area.width as usize, style);

    // The project name is the highlighted badge now, not `mmux`.
    let badge = Style::default().fg(ACCENT).bg(STATUS_FG);
    let project_offset = 6u16;
    if project_offset < area.width {
        let badge_width = (project.chars().count() as u16)
            .min(area.width.saturating_sub(project_offset)) as usize;
        buffer.set_stringn(area.x + project_offset, area.y, project, badge_width, badge);
    }

    // Status and mode are right-aligned as one trailing group.
    let mode = if ui.prefix {
        "[PREFIX]"
    } else {
        match ui.mode {
            Mode::Projects => "[projects]",
            Mode::Memory => "[memory]",
            Mode::Help => "[help]",
            Mode::Prompt => "[new project]",
            Mode::Normal => "",
        }
    };
    let mut right = ui.status.clone().unwrap_or_default();
    if !mode.is_empty() {
        if !right.is_empty() {
            right.push_str("  ");
        }
        right.push_str(mode);
    }
    let left_len = left.chars().count() as u16;
    let available = area.width.saturating_sub(left_len + 1) as usize;
    let right = truncate_left(&right, available);
    let right_len = right.chars().count() as u16;
    if right_len > 0 && right_len <= area.width {
        buffer.set_stringn(
            area.x + area.width - right_len,
            area.y,
            &right,
            right_len as usize,
            style,
        );
    }
}

/// Truncate from the left so the mode label at the end survives.
fn truncate_left(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = "…".to_owned();
    out.extend(
        text.chars()
            .rev()
            .take(max.saturating_sub(1))
            .collect::<Vec<_>>()
            .into_iter()
            .rev(),
    );
    out
}

fn render_header(buffer: &mut Buffer, area: Rect, text: &str) {
    Paragraph::new(text)
        .style(Style::default().add_modifier(Modifier::BOLD))
        .render(area, buffer);
}

fn render_footer(buffer: &mut Buffer, area: Rect, text: &str, error: bool) {
    Paragraph::new(text)
        .alignment(Alignment::Center)
        .style(Style::default().fg(if error { Color::Red } else { Color::DarkGray }))
        .render(area, buffer);
}

fn draw_vline(area: Rect, color: Color, buffer: &mut Buffer) {
    for y in area.y..area.y.saturating_add(area.height) {
        for x in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = buffer.cell_mut((x, y)) {
                cell.set_symbol("│");
                cell.set_style(Style::default().fg(color));
            }
        }
    }
}

fn screen_header(base: &str, archived: bool, filter: &str, editing: bool) -> String {
    let mut header = base.to_owned();
    if archived {
        header.push_str(" [archived]");
    }
    if editing || !filter.is_empty() {
        header.push_str(" / filter: ");
        header.push_str(filter);
        if editing {
            header.push('_');
        }
    }
    header
}

fn pending_footer(pending: &crate::ui::Pending) -> String {
    use crate::ui::PendingAction;
    let verb = match pending.action {
        PendingAction::ArchiveProject(_) | PendingAction::ArchiveMemory(_) => "archive",
        PendingAction::RestoreProject(_) | PendingAction::RestoreMemory(_) => "restore",
        PendingAction::DeleteProject(_) | PendingAction::DeleteMemory(_) => "delete permanently",
    };
    format!("{verb} \"{}\"? (y/n)  ·  C-g cancel", pending.label)
}

fn render_projects(ui: &UiState, session: &Session, area: Rect, buffer: &mut Buffer) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);
    let header = screen_header(
        "projects",
        ui.switcher.archived,
        &ui.switcher.filter,
        ui.switcher.filter_editing,
    );
    render_header(buffer, chunks[0], &header);

    let projects = session.projects();
    let mut items = Vec::new();
    if ui.switcher.archived {
        for project in ui
            .switcher
            .archived_items
            .iter()
            .filter(|project| crate::ui::archived_project_visible(project, &ui.switcher.filter))
        {
            items.push(ListItem::new(format!(
                " {}  {}",
                project.name,
                project.cwd.display()
            )));
        }
    } else {
        for project in projects
            .iter()
            .filter(|project| crate::ui::project_visible(project, &ui.switcher.filter))
        {
            let marker = if project.active { "●" } else { " " };
            items.push(ListItem::new(format!(
                " {marker} {:<24}  {}  ({} panes)",
                project.name,
                project.cwd.display(),
                project.pane_count
            )));
        }
    }
    if items.is_empty() {
        let message = if ui.switcher.archived {
            "no archived projects"
        } else {
            "none!"
        };
        Paragraph::new(message)
            .style(Style::default().fg(Color::Gray))
            .render(chunks[1], buffer);
    } else {
        let mut state = ListState::default().with_selected(Some(ui.switcher.selected));
        StatefulWidget::render(
            List::new(items)
                .highlight_symbol("› ")
                .highlight_style(Style::default().fg(STATUS_FG).bg(ACCENT)),
            chunks[1],
            buffer,
            &mut state,
        );
    }

    let footer = if let Some(pending) = &ui.switcher.pending {
        pending_footer(pending)
    } else if ui.switcher.filter_editing {
        "filter: type | Enter apply | C-g cancel".to_owned()
    } else if ui.switcher.archived {
        "Enter restore | C-k delete | C-s filter | C-b back".to_owned()
    } else {
        "C-n new | C-s filter | C-k archive | C-b archives".to_owned()
    };
    render_footer(buffer, chunks[2], &footer, false);
}

fn render_memory(
    ui: &UiState,
    session: &Session,
    area: Rect,
    buffer: &mut Buffer,
    integration_warning: Option<&str>,
) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);
    let project = session
        .active_project()
        .map(|project| project.name.as_str())
        .unwrap_or("no project");
    let header = screen_header(
        &format!("memory: {project}"),
        ui.memory.archived,
        &ui.memory.filter,
        ui.memory.filter_editing,
    );
    render_header(buffer, chunks[0], &header);

    let columns = Layout::horizontal([
        Constraint::Percentage(38),
        Constraint::Length(1),
        Constraint::Percentage(61),
    ])
    .split(chunks[1]);
    let list_chunks =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(columns[0]);
    render_footer(
        buffer,
        list_chunks[0],
        if ui.memory.archived {
            "archived documents"
        } else {
            "documents"
        },
        false,
    );
    render_memory_list(ui, list_chunks[1], buffer);

    draw_vline(columns[1], Color::DarkGray, buffer);

    let preview_chunks =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(columns[2]);
    let preview_title = if ui.memory.archived {
        "archived"
    } else if ui.memory.preview_title.is_empty() {
        "preview"
    } else {
        &ui.memory.preview_title
    };
    render_footer(buffer, preview_chunks[0], preview_title, false);
    render_memory_preview(ui, preview_chunks[1], buffer);

    let footer = if let Some(pending) = &ui.memory.pending {
        pending_footer(pending)
    } else if ui.memory.filter_editing {
        "filter: type | Enter apply | C-g cancel".to_owned()
    } else if let Some(error) = &ui.memory.error {
        format!("{error}  ·  C-g close")
    } else if let Some(warning) = integration_warning.or(ui.memory.warning.as_deref()) {
        warning.to_owned()
    } else if ui.memory.archived {
        "Enter restore | C-k delete | C-s filter | C-b back".to_owned()
    } else {
        "C-n new | C-s filter | C-k archive | C-b archives".to_owned()
    };
    render_footer(buffer, chunks[2], &footer, ui.memory.error.is_some());
}

fn render_memory_list(ui: &UiState, area: Rect, buffer: &mut Buffer) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    if ui.memory.archived {
        let docs = ui.visible_archived_docs();
        if docs.is_empty() {
            Paragraph::new("none!")
                .style(Style::default().fg(Color::Gray))
                .render(area, buffer);
            return;
        }
        let items: Vec<ListItem> = docs
            .iter()
            .map(|doc| {
                ListItem::new(format!(
                    " {} [{}] {}",
                    doc.archived_at.get(0..10).unwrap_or(&doc.archived_at),
                    doc.kind,
                    doc.title
                ))
            })
            .collect();
        let mut state = ListState::default().with_selected(Some(ui.memory.selected));
        StatefulWidget::render(
            List::new(items)
                .highlight_symbol("› ")
                .highlight_style(Style::default().fg(STATUS_FG).bg(ACCENT)),
            area,
            buffer,
            &mut state,
        );
    } else {
        let docs = ui.visible_docs();
        if docs.is_empty() {
            Paragraph::new("none!")
                .style(Style::default().fg(Color::Gray))
                .render(area, buffer);
            return;
        }
        let items: Vec<ListItem> = docs
            .iter()
            .map(|doc| {
                ListItem::new(format!(
                    " {} [{}] {}",
                    doc.updated.get(0..10).unwrap_or(&doc.updated),
                    doc.kind,
                    doc.title
                ))
            })
            .collect();
        let mut state = ListState::default().with_selected(Some(ui.memory.selected));
        StatefulWidget::render(
            List::new(items)
                .highlight_symbol("› ")
                .highlight_style(Style::default().fg(STATUS_FG).bg(ACCENT)),
            area,
            buffer,
            &mut state,
        );
    }
}

fn render_memory_preview(ui: &UiState, area: Rect, buffer: &mut Buffer) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    if ui.memory.archived {
        let docs = ui.visible_archived_docs();
        let body = docs
            .get(ui.memory.selected)
            .map(|doc| {
                format!(
                    "{}\n[{}]\narchived {}\n\nEnter to restore.",
                    doc.title, doc.kind, doc.archived_at
                )
            })
            .unwrap_or_default();
        Paragraph::new(body)
            .style(Style::default().fg(Color::Gray))
            .wrap(Wrap { trim: false })
            .render(area, buffer);
        return;
    }
    let body = ui.memory.preview.as_deref().unwrap_or_default();
    Paragraph::new(body)
        .style(Style::default().fg(Color::Gray))
        .wrap(Wrap { trim: false })
        .scroll((ui.memory.scroll, 0))
        .render(area, buffer);
}

fn render_help(ui: &UiState, area: Rect, buffer: &mut Buffer) {
    let line_count = help::TEXT.lines().count() as u16;
    let max_scroll = line_count.saturating_sub(area.height.max(1));
    Paragraph::new(help::TEXT)
        .style(Style::default().fg(Color::Gray))
        .scroll((ui.help_scroll.min(max_scroll), 0))
        .render(area, buffer);
}

fn render_prompt(ui: &UiState, area: Rect, buffer: &mut Buffer) -> Option<(u16, u16)> {
    let prompt = ui.prompt.as_ref()?;
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(buffer, chunks[0], prompt.label.trim_end());

    let input = chunks[1];
    if input.height == 0 || input.width == 0 {
        return None;
    }
    buffer.set_stringn(
        input.x,
        input.y,
        "> ",
        input.width as usize,
        Style::default().fg(Color::DarkGray),
    );
    let available = input.width.saturating_sub(2) as usize;
    if available == 0 {
        return None;
    }
    let chars: Vec<char> = prompt.text().chars().collect();
    let cursor = prompt.cursor.min(chars.len());
    let start = cursor.saturating_sub(available.saturating_sub(1));
    let visible: String = chars[start..].iter().take(available).collect();
    buffer.set_stringn(
        input.x + 2,
        input.y,
        &visible,
        available,
        Style::default().fg(Color::Gray),
    );
    let x = (input.x + 2 + (cursor - start) as u16).min(input.x + input.width.saturating_sub(1));
    render_footer(buffer, chunks[3], "enter create  ·  esc cancel", false);
    Some((x, input.y))
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PaneConfig;
    use crate::session::{Session, SessionConfig};
    use std::collections::BTreeMap;

    fn session() -> (tempfile::TempDir, Session) {
        let dir = tempfile::TempDir::new().unwrap();
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let config = SessionConfig::new(
            PaneConfig {
                command: vec!["sleep".into(), "30".into()],
                env: BTreeMap::new(),
            },
            PaneConfig::shell(),
            (24, 80),
            None,
        );
        let mut session = Session::new(config, events);
        session
            .create_project(dir.path().to_path_buf(), Some("api".into()))
            .unwrap();
        (dir, session)
    }

    fn text(buffer: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_the_status_bar_and_empty_state() {
        let (dir, session) = session();
        let ui = UiState::new(dir.path().to_path_buf());
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let text = text(&rendered.buffer);
        assert!(text.contains("mmux"), "{text}");
        assert!(text.contains("api"), "{text}");
        let brand = &rendered.buffer[(0, 23)];
        assert_eq!(brand.fg, STATUS_FG);
        assert_eq!(brand.bg, ACCENT);
        let badge = &rendered.buffer[(6, 23)];
        assert_eq!(badge.fg, ACCENT);
        assert_eq!(badge.bg, STATUS_FG);
        drop(dir);
    }

    #[test]
    fn renders_the_project_switcher() {
        let (dir, session) = session();
        let mut ui = UiState::new(dir.path().to_path_buf());
        ui.mode = Mode::Projects;
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let text = text(&rendered.buffer);
        assert!(text.contains("projects"), "{text}");
        assert!(text.contains("C-n new"), "{text}");
        assert!(
            text.lines()
                .last()
                .unwrap_or_default()
                .trim_end()
                .ends_with("[projects]"),
            "{text}"
        );
        // The selected menu row uses the accent background.
        assert_eq!(rendered.buffer[(0, 1)].bg, ACCENT);
        // The pane empty state is not underneath the panel.
        assert!(!text.contains("No project"), "{text}");
        drop(dir);
    }

    #[test]
    fn renders_the_memory_panel() {
        let (dir, session) = session();
        let mut ui = UiState::new(dir.path().to_path_buf());
        ui.mode = Mode::Memory;
        ui.memory.docs.push(crate::memory::DocSummary {
            slug: "restart-policy".into(),
            title: "Restart policy".into(),
            kind: crate::memory::DocKind::Decision,
            tags: vec!["session".into()],
            created: "2026-11-16T00:00:00Z".into(),
            updated: "2026-11-16T00:00:00Z".into(),
            author: "user".into(),
        });
        ui.memory.preview = Some("panes are relaunched".into());
        ui.memory.preview_title = "Restart policy [decision]".into();
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let text = text(&rendered.buffer);
        assert!(text.contains("documents"), "{text}");
        assert!(text.contains("Restart policy"), "{text}");
        assert!(text.contains("panes are relaunched"), "{text}");
        drop(dir);
    }

    #[test]
    fn borders_are_thin_and_only_between_panes() {
        use crate::session::layout::Direction;

        let (dir, mut session) = session();
        session.split_focused(Direction::Right).unwrap();
        session.split_focused(Direction::Down).unwrap();
        let content = Rect::new(0, 0, 80, 23);
        session.focus_direction(Direction::Left, content);
        session.split_focused(Direction::Down).unwrap();

        let ui = UiState::new(dir.path().to_path_buf());
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let buffer = &rendered.buffer;

        // Left and right columns meet at x=39. The upper pair is inactive;
        // the lower pair shares the focused pane's border.
        assert_eq!(buffer[(39, 0)].fg, INACTIVE_BORDER);
        assert_eq!(buffer[(39, 20)].fg, ACCENT);
        // The horizontal border on the focused side is pink, while the
        // border between the two inactive right panes stays muted.
        assert_eq!(buffer[(10, 11)].fg, ACCENT);
        assert_eq!(buffer[(60, 11)].fg, INACTIVE_BORDER);
        // The screen edge is not a border.
        assert_ne!(buffer[(0, 0)].fg, ACCENT);
        assert_ne!(buffer[(0, 0)].fg, INACTIVE_BORDER);

        session.shutdown();
        drop(dir);
    }

    #[test]
    fn renders_the_help_overlay() {
        let (dir, session) = session();
        let mut ui = UiState::new(dir.path().to_path_buf());
        ui.open_help();
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 30), 0, None);
        let text = text(&rendered.buffer);
        assert!(
            text.contains("C-v is the prefix for all mmux commands"),
            "{text}"
        );
        assert!(text.contains("open project switcher"), "{text}");
        assert!(text.contains("C-{0,2,3}"), "{text}");
        assert!(text.contains("C-g to cancel mmux actions"), "{text}");
        assert!(text.contains("h/C-h"), "{text}");
        assert!(text.contains("<arrows>     select pane"), "{text}");
        assert!(text.contains("new memory"), "{text}");
        assert!(text.contains("archived list"), "{text}");
        assert!(text.contains("[help]"), "{text}");
        assert!(!text.contains("No project"), "{text}");
        drop(dir);
    }

    #[test]
    fn prompt_cursor_is_inside_the_screen() {
        let (dir, session) = session();
        let mut ui = UiState::new(dir.path().to_path_buf());
        ui.mode = Mode::Prompt;
        ui.prompt = Some(crate::ui::Prompt::new(
            crate::ui::PromptKind::NewProject,
            "dir: ",
            "/tmp",
        ));
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let (x, y) = rendered.cursor.unwrap();
        assert!(x < 80 && y < 24);
        drop(dir);
    }

    #[test]
    fn renders_pane_output() {
        let dir = tempfile::TempDir::new().unwrap();
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let config = SessionConfig::new(
            PaneConfig {
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    "printf 'PANE_MARKER\\n'; exec sh".into(),
                ],
                env: BTreeMap::new(),
            },
            PaneConfig::shell(),
            (24, 80),
            None,
        );
        let mut session = Session::new(config, events);
        session
            .create_project(dir.path().to_path_buf(), Some("api".into()))
            .unwrap();
        let pane = session.active_pane().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !pane.contents().contains("PANE_MARKER") {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let ui = UiState::new(dir.path().to_path_buf());
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let text = text(&rendered.buffer);
        assert!(text.contains("PANE_MARKER"), "{text}");
        session.shutdown();
        drop(dir);
    }

    #[test]
    fn tiny_terminals_do_not_panic() {
        let (dir, session) = session();
        let ui = UiState::new(dir.path().to_path_buf());
        for (w, h) in [(1, 1), (2, 3), (10, 5), (0, 0)] {
            let _ = render(&session, &ui, Rect::new(0, 0, w, h), 0, None);
        }
        drop(dir);
    }
}
