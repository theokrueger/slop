//! Drawing the shared UI into a ratatui buffer.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, StatefulWidget, Widget, Wrap};

use crate::integrations::PaneIntegration;
use crate::memory::DocKind;
use crate::session::{PaneId, Project, Session};
use crate::theme::{ACCENT, FOCUS_BORDER};
use crate::ui::{Mode, Rendered, Selection, UiState, help};

const INACTIVE_BORDER: Color = Color::Rgb(0x65, 0x7b, 0x83);
const STATUS_FG: Color = Color::Rgb(0xff, 0xff, 0xff);
/// Selection style shared by every selectable list.
const HIGHLIGHT: Style = Style::new().fg(STATUS_FG).bg(ACCENT);
const HIGHLIGHT_SYMBOL: &str = "> ";

/// Left status segment, in the spirit of a PS1 prompt: `user@host`. Its width
/// sets the offset of the project badge, so it is resolved once per process.
fn brand() -> &'static str {
    static BRAND: OnceLock<String> = OnceLock::new();
    BRAND.get_or_init(|| format!("{}@{}  ", account(), short_hostname()))
}

/// The invoking user's name, from the environment the daemon inherited, then
/// from the passwd database.
fn account() -> String {
    let from_environment = ["USER", "LOGNAME", "USERNAME"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .map(|value| value.trim().to_owned())
        .find(|value| !value.is_empty());
    from_environment
        .or_else(|| {
            nix::unistd::User::from_uid(nix::unistd::getuid())
                .ok()
                .flatten()
                .map(|user| user.name)
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

/// The host name up to its first dot, like PS1's `\h`.
fn short_hostname() -> String {
    let hostname = nix::unistd::gethostname()
        .ok()
        .map(|name| name.to_string_lossy().into_owned())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_default();
    let hostname = hostname.trim();
    let short = hostname.split('.').next().unwrap_or_default();
    if short.is_empty() {
        "localhost".to_owned()
    } else {
        short.to_owned()
    }
}

pub fn render(
    session: &Session,
    ui: &UiState,
    screen: Rect,
    memories: usize,
    integration_warning: Option<&str>,
) -> Rendered {
    let mut buffer = Buffer::empty(screen);
    if screen.height == 0 || screen.width == 0 {
        return Rendered {
            buffer,
            cursor: None,
        };
    }
    let (screen_content, screen_status) = split_status(screen);

    // Panels replace the panes and use this client's own terminal size.
    if ui.mode.is_fullscreen() {
        let cursor = match ui.mode {
            Mode::Projects => {
                render_projects(ui, session, screen_content, &mut buffer);
                None
            }
            Mode::PathPicker => {
                render_path_picker(ui, screen_content, &mut buffer);
                None
            }
            Mode::Memory => {
                render_memory(
                    ui,
                    session,
                    screen_content,
                    &mut buffer,
                    integration_warning,
                );
                None
            }
            Mode::Help => {
                render_help(ui, screen_content, &mut buffer);
                None
            }
            Mode::Prompt => render_prompt(ui, screen_content, &mut buffer),
            Mode::Normal => None,
        };
        if let Some(status) = screen_status {
            render_status(ui, session, memories, status, &mut buffer);
        }
        return Rendered { buffer, cursor };
    }

    // Pane views use the project's recorded size, not this client's terminal:
    // two clients viewing one project must agree on the pane geometry. The
    // most recent resize wins; a smaller client sees the top-left of it and a
    // larger one gets blank space around it.
    let view = session.resolve(&ui.view);
    let mut cursor = None;
    if let Some(project) = session.view_project(&view) {
        if project.layout.is_some() {
            let geometry = session
                .project_content_area(project.id)
                .unwrap_or(screen_content);
            let mut panes = Buffer::empty(geometry);
            render_project(
                project,
                session,
                view.focus,
                geometry,
                &mut panes,
                &mut cursor,
                ui.mode,
                ui.selection,
            );
            // Cells and the cursor both cross from the project's layout to this
            // client's terminal through one mapping, so neither can land on a
            // row or column the other considers invisible.
            let projection = Projection::new(geometry, screen_content);
            projection.copy(&mut buffer, &panes);
            cursor = cursor.and_then(|point| projection.point(point));
        } else {
            render_message(&mut buffer, screen_content, "No panes. C-v 2 to open one.");
        }
    }

    if ui.prefix {
        cursor = None;
    }
    if let Some(status) = screen_status {
        render_status(ui, session, memories, status, &mut buffer);
    }

    Rendered { buffer, cursor }
}

fn split_status(area: Rect) -> (Rect, Option<Rect>) {
    if area.height >= 2 {
        (
            Rect::new(area.x, area.y, area.width, area.height - 1),
            Some(Rect::new(area.x, area.y + area.height - 1, area.width, 1)),
        )
    } else {
        (area, None)
    }
}

/// The bridge between a project's layout and this client's terminal.
///
/// A project records its own size, so two clients viewing it agree on the pane
/// geometry. A client smaller than that size sees the top-left of the layout
/// and clips the rest; a larger one gets blank space around it. Cells and the
/// cursor both cross that boundary, so both go through this mapping rather than
/// assuming the two coordinate systems line up.
#[derive(Debug, Clone, Copy)]
struct Projection {
    layout: Rect,
    screen: Rect,
}

impl Projection {
    fn new(layout: Rect, screen: Rect) -> Self {
        Self { layout, screen }
    }

    /// The part of the layout this client can actually show. It never extends
    /// past the client's content area, so the status bar is out of reach.
    fn visible(&self) -> Rect {
        Rect::new(
            self.screen.x,
            self.screen.y,
            self.layout.width.min(self.screen.width),
            self.layout.height.min(self.screen.height),
        )
    }

    /// Copies the visible part of a rendered layout onto this client's buffer.
    fn copy(&self, dst: &mut Buffer, src: &Buffer) {
        let visible = self.visible();
        for y in 0..visible.height {
            for x in 0..visible.width {
                let from = (self.layout.x + x, self.layout.y + y);
                let to = (visible.x + x, visible.y + y);
                if let (Some(source), Some(target)) = (src.cell(from), dst.cell_mut(to)) {
                    *target = source.clone();
                }
            }
        }
    }

    /// Maps a layout coordinate onto this client's terminal, or `None` when the
    /// point is clipped away.
    fn point(&self, (x, y): (u16, u16)) -> Option<(u16, u16)> {
        let visible = self.visible();
        let x = x.checked_sub(self.layout.x)?;
        let y = y.checked_sub(self.layout.y)?;
        if x >= visible.width || y >= visible.height {
            return None;
        }
        Some((visible.x + x, visible.y + y))
    }
}

#[allow(clippy::too_many_arguments)]
fn render_project(
    project: &Project,
    session: &Session,
    focus: Option<PaneId>,
    area: Rect,
    buffer: &mut Buffer,
    cursor: &mut Option<(u16, u16)>,
    mode: Mode,
    selection: Option<Selection>,
) {
    let rects = project.visible_geometry(area);
    for (pane_id, rect) in &rects {
        if let Some(pane) = project.panes.get(pane_id) {
            let highlight = selection.filter(|selection| selection.pane == *pane_id);
            render_pane(pane, *rect, buffer, highlight);
            if mode == Mode::Normal && focus == Some(*pane_id) {
                *cursor = pane_cursor(pane, *rect);
            }
        } else if let Some(selector) = project.selector(*pane_id) {
            let focused = mode == Mode::Normal && focus == Some(*pane_id);
            render_selector(selector, session.shell(), *rect, buffer, focused);
        }
    }
    draw_pane_borders(&rects, focus, area, buffer);
}

/// Borders occupy only the gaps between panes, never the screen edge. The
/// focused pane's border wins on shared edges and is drawn as a solid band,
/// which is the focus cue; every border keeps its plain glyph. The band alone
/// is ambiguous on even splits that look alike, so the midpoint of each of the
/// focused pane's borders carries a short run of arrows pointing into it.
fn draw_pane_borders(
    rects: &[(crate::session::PaneId, Rect)],
    focus: Option<crate::session::PaneId>,
    area: Rect,
    buffer: &mut Buffer,
) {
    let content: Vec<Rect> = rects.iter().map(|(_, rect)| *rect).collect();
    let area_right = area.x.saturating_add(area.width);
    let area_bottom = area.y.saturating_add(area.height);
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
        if x < area_right && y < area_bottom && !inside_content(x, y) {
            let entry = borders.entry((x, y)).or_insert(color);
            if color == FOCUS_BORDER {
                *entry = FOCUS_BORDER;
            }
        }
    };

    for (pane_id, rect) in rects {
        let color = if Some(*pane_id) == focus {
            FOCUS_BORDER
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
        if bottom < area_bottom {
            for x in rect.x..right {
                add(x, bottom, color);
            }
        }
        if rect.x > area.x {
            for y in rect.y..bottom {
                add(rect.x - 1, y, color);
            }
        }
        if right < area_right {
            for y in rect.y..bottom {
                add(right, y, color);
            }
        }
        // Outer corners are not covered by the edge loops; claim them when
        // both adjacent gaps exist so separator crossings and the focused
        // pane's corners get the right color.
        if rect.x > area.x && rect.y > area.y {
            add(rect.x - 1, rect.y - 1, color);
        }
        if right < area_right && rect.y > area.y {
            add(right, rect.y - 1, color);
        }
        if rect.x > area.x && bottom < area_bottom {
            add(rect.x - 1, bottom, color);
        }
        if right < area_right && bottom < area_bottom {
            add(right, bottom, color);
        }
    }

    let arrows = focus
        .and_then(|focus| rects.iter().find(|(pane_id, _)| *pane_id == focus))
        .map(|(_, rect)| focus_arrows(*rect, area))
        .unwrap_or_default();

    let cells: HashSet<(u16, u16)> = borders.keys().copied().collect();
    for ((x, y), color) in borders {
        // Arrows only ever land on the focused band, so a stray entry in the
        // map cannot leak onto an inactive separator.
        let arrow = if color == FOCUS_BORDER {
            arrows.get(&(x, y)).copied()
        } else {
            None
        };
        let symbol = arrow.unwrap_or_else(|| border_symbol((x, y), &cells));
        if let Some(cell) = buffer.cell_mut((x, y)) {
            cell.set_symbol(symbol);
            // The focused separator is a solid band: the glyphs are painted
            // in the background color so the line disappears into the fill.
            // Its arrows are the exception, painted bright so they read.
            let style = match (color == FOCUS_BORDER, arrow.is_some()) {
                (false, _) => Style::default().fg(color),
                (true, true) => Style::default().fg(STATUS_FG).bg(FOCUS_BORDER),
                (true, false) => Style::default().fg(FOCUS_BORDER).bg(FOCUS_BORDER),
            };
            cell.set_style(style);
        }
    }
}

/// Arrows marking the midpoint of every border the focused pane has, keyed by
/// the cell to paint. Each run points into the pane: `v` and `^` on the
/// horizontal borders, `>` and `<` on the vertical ones.
fn focus_arrows(rect: Rect, area: Rect) -> HashMap<(u16, u16), &'static str> {
    let content_right = rect.x.saturating_add(rect.width);
    let content_bottom = rect.y.saturating_add(rect.height);
    let area_right = area.x.saturating_add(area.width);
    let area_bottom = area.y.saturating_add(area.height);
    let mut arrows = HashMap::new();
    let mut mark = |x: u16, y: u16, glyph: &'static str| {
        arrows.insert((x, y), glyph);
    };
    if rect.y > area.y {
        for x in midpoint_cells(rect.x, content_right) {
            mark(x, rect.y - 1, "v");
        }
    }
    if content_bottom < area_bottom {
        for x in midpoint_cells(rect.x, content_right) {
            mark(x, content_bottom, "^");
        }
    }
    if rect.x > area.x {
        for y in midpoint_cells(rect.y, content_bottom) {
            mark(rect.x - 1, y, ">");
        }
    }
    if content_right < area_right {
        for y in midpoint_cells(rect.y, content_bottom) {
            mark(content_right, y, "<");
        }
    }
    arrows
}

/// The cells at the exact midpoint of a run, three of them where the run is
/// long enough and fewer on short ones. `start..end` is the run, `end`
/// exclusive.
fn midpoint_cells(start: u16, end: u16) -> std::ops::RangeInclusive<u16> {
    let len = end.saturating_sub(start).max(1);
    let count = len.min(3);
    let first = start + len / 2 + 1 - count.div_ceil(2);
    first..=first + count - 1
}

fn border_symbol((x, y): (u16, u16), cells: &HashSet<(u16, u16)>) -> &'static str {
    let up = y > 0 && cells.contains(&(x, y - 1));
    let down = cells.contains(&(x, y.saturating_add(1)));
    let left = x > 0 && cells.contains(&(x - 1, y));
    let right = cells.contains(&(x.saturating_add(1), y));
    let mask =
        u8::from(up) | (u8::from(down) << 1) | (u8::from(left) << 2) | (u8::from(right) << 3);
    match mask {
        1..=3 => "|",
        4 | 8 | 12 => "-",
        _ => "+",
    }
}

fn render_pane(
    pane: &crate::session::pane::Pane,
    area: Rect,
    buffer: &mut Buffer,
    selection: Option<Selection>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (screen_rows, screen_cols) = pane.size();
    let rows = screen_rows.min(area.height);
    let cols = screen_cols.min(area.width);
    // Line ids let a highlight survive output and scrolling; only the pane's
    // own rows are ever painted, so a selection cannot reach a border or a
    // neighbouring pane.
    let (bounds, first_line) = match selection {
        Some(selection) => (Some(selection.bounds()), pane.first_visible_line()),
        None => (None, 0),
    };
    pane.with_screen(|screen| {
        for row in 0..rows {
            let line = first_line + u64::from(row);
            let highlighted =
                bounds.and_then(|(start, end)| selection_columns(start, end, line, cols));
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let symbol = cell.contents();
                let mut style = cell_style(cell);
                if highlighted.is_some_and(|(from, to)| col >= from && col < to) {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                if symbol.is_empty()
                    && cell.bgcolor() == vt100::Color::Default
                    && highlighted.is_none_or(|(from, to)| col < from || col >= to)
                {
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

/// The half-open column range a selection covers on `line`, or `None` when the
/// line is outside it. The first and last lines are partial, the rest full.
fn selection_columns(
    start: crate::session::pane::LinePos,
    end: crate::session::pane::LinePos,
    line: u64,
    cols: u16,
) -> Option<(u16, u16)> {
    if line < start.line || line > end.line {
        return None;
    }
    let from = if line == start.line { start.column } else { 0 };
    let to = if line == end.line { end.column } else { cols };
    Some((from, to))
}

fn pane_cursor(pane: &crate::session::pane::Pane, area: Rect) -> Option<(u16, u16)> {
    pane.with_screen(|screen| {
        // The cursor belongs to the live screen; while the view is scrolled
        // back its position would point at the wrong line.
        if screen.hide_cursor() || screen.scrollback() > 0 {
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

    let view = session.resolve(&ui.view);
    let project = session
        .view_project(&view)
        .map(|project| project.name.as_str())
        .unwrap_or("projects");
    let active = active_label(ui, session);
    let noun = if memories == 1 { "memory" } else { "memories" };
    let left = format!("{}{project}  [{active}]  {memories} {noun}", brand());
    let left = truncate(&left, area.width as usize);
    buffer.set_stringn(area.x, area.y, &left, area.width as usize, style);

    let badge = Style::default().fg(ACCENT).bg(STATUS_FG);
    let project_offset = brand().chars().count() as u16;
    if project_offset < area.width {
        let badge_width = (project.chars().count() as u16)
            .min(area.width.saturating_sub(project_offset)) as usize;
        buffer.set_stringn(area.x + project_offset, area.y, project, badge_width, badge);
    }

    let left_len = left.chars().count() as u16;
    let available = area.width.saturating_sub(left_len + 1) as usize;
    let mut right = ui.status.clone().unwrap_or_default();
    if let Some(offset) = session
        .view_pane(&view)
        .map(|pane| pane.history_offset())
        .filter(|offset| *offset > 0)
    {
        if !right.is_empty() {
            right.push_str("  ");
        }
        right.push_str(&format!("[history -{offset}]"));
    }
    if session
        .view_project(&view)
        .is_some_and(|project| project.monocle)
    {
        if !right.is_empty() {
            right.push_str("  ");
        }
        right.push_str("[monocle]");
    }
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

/// The focused pane or full-screen panel shown by this client.
fn active_label(ui: &UiState, session: &Session) -> String {
    if ui.prefix {
        return "prefix".to_owned();
    }
    match ui.mode {
        Mode::Projects => "projects".to_owned(),
        Mode::PathPicker => "project path".to_owned(),
        Mode::Memory => "memories".to_owned(),
        Mode::Help => "help".to_owned(),
        Mode::Prompt => match ui.prompt.as_ref().map(|prompt| prompt.kind) {
            Some(crate::ui::PromptKind::NewProjectName) => "project name",
            Some(crate::ui::PromptKind::NewDirectory) => "new directory",
            Some(crate::ui::PromptKind::NewMemory) => "new memory",
            Some(crate::ui::PromptKind::RenameProject) => "rename project",
            Some(crate::ui::PromptKind::RenameMemory) => "rename memory",
            None => "prompt",
        }
        .to_owned(),
        Mode::Normal => {
            let view = session.resolve(&ui.view);
            let Some(project) = session.view_project(&view) else {
                return "no project".to_owned();
            };
            let Some(focus) = view.focus else {
                return "no pane".to_owned();
            };
            let index = project
                .layout
                .as_ref()
                .and_then(|layout| layout.leaves().iter().position(|pane| *pane == focus));
            index.map_or_else(|| "no pane".to_owned(), |index| format!("pane {index}"))
        }
    }
}

/// Truncate from the left so the tail of the transient status survives.
fn truncate_left(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    if max <= 3 {
        return text
            .chars()
            .rev()
            .take(max)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
    }
    let mut out = String::from("...");
    out.extend(
        text.chars()
            .rev()
            .take(max - 3)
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

/// The muted placeholder drawn in place of a list with no rows.
fn render_empty(buffer: &mut Buffer, area: Rect, text: &str) {
    Paragraph::new(text)
        .style(Style::default().fg(Color::Gray))
        .render(area, buffer);
}

/// Draw `items` with the shared highlight on the row at `selected`.
fn render_selectable_list(
    items: impl IntoIterator<Item = ListItem<'static>>,
    selected: Option<usize>,
    area: Rect,
    buffer: &mut Buffer,
) {
    let mut state = ListState::default().with_selected(selected);
    StatefulWidget::render(
        List::new(items)
            .highlight_symbol(HIGHLIGHT_SYMBOL)
            .highlight_style(HIGHLIGHT),
        area,
        buffer,
        &mut state,
    );
}

/// Fill `area` with vertical separator glyphs; a one-column area is a line.
fn draw_separator(area: Rect, color: Color, buffer: &mut Buffer) {
    for y in area.y..area.y.saturating_add(area.height) {
        for x in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = buffer.cell_mut((x, y)) {
                cell.set_symbol("|");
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
        PendingAction::DeleteDirectory(_) => "delete",
    };
    format!("{verb} \"{}\"? (y/n) | C-g cancel", pending.label)
}

fn render_path_picker(ui: &UiState, area: Rect, buffer: &mut Buffer) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);
    let Some(picker) = ui.path_picker.as_ref() else {
        return;
    };
    let header = if picker.show_hidden {
        format!("new project: {}  [hidden]", picker.cwd.display())
    } else {
        format!("new project: {}", picker.cwd.display())
    };
    render_header(buffer, chunks[0], &header);
    let path_line = if picker.query.is_empty() {
        " path: type to filter or enter a path".to_owned()
    } else {
        format!(" path: {}", picker.query)
    };
    Paragraph::new(path_line)
        .style(Style::default().fg(Color::Gray))
        .render(chunks[1], buffer);
    let default_footer = if picker.entries.is_empty() {
        "Enter choose | C-u clear filter | C-n new dir | C-h hidden | C-g cancel"
    } else {
        "Enter choose | Right enter | Left up | C-n new dir | C-d delete | C-h hidden | C-g cancel"
    };
    let footer = picker
        .pending
        .as_ref()
        .map_or_else(|| default_footer.to_owned(), pending_footer);
    if picker.entries.is_empty() {
        render_empty(buffer, chunks[2], " no matching directories");
        render_footer(buffer, chunks[3], &footer, false);
        return;
    }
    let items: Vec<ListItem> = picker
        .entries
        .iter()
        .map(|entry| match entry {
            crate::ui::PathEntry::Current => ListItem::new(" ."),
            crate::ui::PathEntry::New { name } => {
                ListItem::new(format!(" + {name}/  (new directory)"))
            }
            crate::ui::PathEntry::Directory { name, .. } => ListItem::new(format!(" {name}/")),
        })
        .collect();
    render_selectable_list(items, Some(picker.selected), chunks[2], buffer);
    render_footer(buffer, chunks[3], &footer, false);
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
    let view = session.resolve(&ui.view);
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
            let marker = if Some(project.id) == view.project {
                "*"
            } else {
                " "
            };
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
        render_empty(buffer, chunks[1], message);
    } else {
        render_selectable_list(items, Some(ui.switcher.selected), chunks[1], buffer);
    }

    let footer = if let Some(pending) = &ui.switcher.pending {
        pending_footer(pending)
    } else if ui.switcher.filter_editing {
        "filter: type | Enter apply | C-g cancel".to_owned()
    } else if ui.switcher.archived {
        "Enter restore | C-d delete | C-s filter | C-b back".to_owned()
    } else {
        "C-r rename | C-n new | C-s filter | C-d archive | C-b archives".to_owned()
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

    draw_separator(columns[1], Color::DarkGray, buffer);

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
        format!("{error} | C-g close")
    } else if let Some(warning) = integration_warning.or(ui.memory.warning.as_deref()) {
        warning.to_owned()
    } else if ui.memory.archived {
        "Enter restore | C-d delete | C-s filter | C-b back".to_owned()
    } else {
        "Enter edit | C-r rename | C-n new | C-s filter | C-d archive | C-b archives".to_owned()
    };
    render_footer(buffer, chunks[2], &footer, ui.memory.error.is_some());
}

fn render_memory_list(ui: &UiState, area: Rect, buffer: &mut Buffer) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let items: Vec<ListItem> = if ui.memory.archived {
        ui.visible_archived_docs()
            .iter()
            .map(|doc| ListItem::new(doc_row(&doc.archived_at, doc.kind, &doc.title)))
            .collect()
    } else {
        ui.visible_docs()
            .iter()
            .map(|doc| ListItem::new(doc_row(&doc.updated, doc.kind, &doc.title)))
            .collect()
    };
    if items.is_empty() {
        render_empty(buffer, area, "none!");
        return;
    }
    render_selectable_list(items, Some(ui.memory.selected), area, buffer);
}

fn doc_row(date: &str, kind: DocKind, title: &str) -> String {
    format!(" {} [{}] {}", date.get(0..10).unwrap_or(date), kind, title)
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
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(buffer, chunks[0], "help");
    let line_count = help::TEXT.lines().count() as u16;
    let max_scroll = line_count.saturating_sub(chunks[1].height.max(1));
    Paragraph::new(help::TEXT)
        .style(Style::default().fg(Color::Gray))
        .scroll((ui.help_scroll.min(max_scroll), 0))
        .render(chunks[1], buffer);
    render_footer(buffer, chunks[2], "Up/Down scroll | C-g close", false);
}

fn render_selector(
    selector: &crate::session::Selector,
    shell: &str,
    area: Rect,
    buffer: &mut Buffer,
    focused: bool,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (header, list_area, footer) = if area.height >= 3 {
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);
        (Some(chunks[0]), chunks[1], Some(chunks[2]))
    } else {
        (None, area, None)
    };
    if let Some(header) = header {
        render_header(buffer, header, "open pane");
    }
    let items: Vec<ListItem> = PaneIntegration::ALL
        .iter()
        .map(|integration| ListItem::new(format!(" {}", integration.label(shell))))
        .collect();
    let selected = focused.then_some(selector.selected);
    render_selectable_list(items, selected, list_area, buffer);
    if let Some(footer) = footer {
        render_footer(buffer, footer, "Enter open", false);
    }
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
    let verb = match prompt.kind {
        crate::ui::PromptKind::RenameProject | crate::ui::PromptKind::RenameMemory => "rename",
        _ => "create",
    };
    render_footer(
        buffer,
        chunks[3],
        &format!("enter {verb} | esc cancel"),
        false,
    );
    Some((x, input.y))
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    if max <= 3 {
        return text.chars().take(max).collect();
    }
    let mut out: String = text.chars().take(max - 3).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Session, SessionConfig};

    fn session() -> (tempfile::TempDir, Session) {
        let dir = tempfile::TempDir::new().unwrap();
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let config = SessionConfig::new((24, 80), None);
        let mut session = Session::new(config, events);
        session
            .create_project(
                dir.path().to_path_buf(),
                Some("api".into()),
                PaneIntegration::Bash,
            )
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
        assert!(text.contains(brand()), "{text}");
        assert!(text.contains("api"), "{text}");
        assert!(text.contains("[pane 0]"), "{text}");
        let brand_cell = &rendered.buffer[(0, 23)];
        assert_eq!(brand_cell.fg, STATUS_FG);
        assert_eq!(brand_cell.bg, ACCENT);
        let badge_x = brand().chars().count() as u16;
        let badge = &rendered.buffer[(badge_x, 23)];
        assert_eq!(badge.fg, ACCENT);
        assert_eq!(badge.bg, STATUS_FG);
        drop(dir);
    }

    #[test]
    fn status_bar_shows_monocle_mode_right_aligned() {
        let (dir, mut session) = session();
        assert!(session.toggle_monocle());
        let mut ui = UiState::new(dir.path().to_path_buf());
        ui.set_status("ready");
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let text = text(&rendered.buffer);
        let last = text.lines().last().unwrap_or_default().trim_end();
        assert!(last.contains("ready"), "{text}");
        assert!(last.ends_with("ready  [monocle]"), "{text}");
        session.shutdown();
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
                .contains("[projects]"),
            "{text}"
        );
        // The selected menu row uses the accent background.
        assert_eq!(rendered.buffer[(0, 1)].bg, ACCENT);
        // The pane empty state is not underneath the panel.
        assert!(!text.contains("No panes"), "{text}");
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
        assert!(text.contains("[memories]"), "{text}");
        assert!(text.contains("Restart policy"), "{text}");
        assert!(text.contains("panes are relaunched"), "{text}");
        drop(dir);
    }

    #[test]
    fn borders_are_thin_and_only_between_panes() {
        use crate::session::layout::Direction;

        let (dir, mut session) = session();
        session
            .split_focused(Direction::Right, PaneIntegration::Bash)
            .unwrap();
        session
            .split_focused(Direction::Down, PaneIntegration::Bash)
            .unwrap();
        let content = Rect::new(0, 0, 80, 23);
        session.focus_direction(Direction::Left, content);
        session
            .split_focused(Direction::Down, PaneIntegration::Bash)
            .unwrap();

        let ui = UiState::new(dir.path().to_path_buf());
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let buffer = &rendered.buffer;

        // Left and right columns meet at x=39. The upper pair is inactive;
        // the lower pair shares the focused pane's border.
        assert_eq!(buffer[(39, 0)].fg, INACTIVE_BORDER);
        assert_eq!(buffer[(39, 0)].bg, Color::Reset);
        assert_eq!(buffer[(39, 20)].bg, FOCUS_BORDER);
        assert_eq!(buffer[(39, 20)].fg, FOCUS_BORDER);
        // The focused separator is a solid band; its glyphs are invisible.
        assert_eq!(buffer[(10, 11)].bg, FOCUS_BORDER);
        assert_eq!(buffer[(10, 11)].fg, FOCUS_BORDER);
        assert_eq!(buffer[(10, 11)].symbol(), "-");
        assert_eq!(buffer[(38, 11)].symbol(), "-");
        assert_eq!(buffer[(39, 20)].symbol(), "|");
        // The border between the two inactive right panes stays muted.
        assert_eq!(buffer[(60, 11)].fg, INACTIVE_BORDER);
        assert_eq!(buffer[(60, 11)].bg, Color::Reset);
        assert_eq!(buffer[(60, 11)].symbol(), "-");
        assert_eq!(buffer[(39, 0)].symbol(), "|");
        // The separator crossing is a real junction, not a hole.
        assert_eq!(buffer[(39, 11)].bg, FOCUS_BORDER);
        assert_eq!(buffer[(39, 11)].fg, FOCUS_BORDER);
        assert_eq!(buffer[(39, 11)].symbol(), "+");
        // The screen edge is not a border.
        assert_ne!(buffer[(0, 0)].fg, FOCUS_BORDER);
        assert_ne!(buffer[(0, 0)].bg, FOCUS_BORDER);
        assert_ne!(buffer[(0, 0)].fg, INACTIVE_BORDER);

        session.shutdown();
        drop(dir);
    }

    #[test]
    fn focused_border_is_a_highlighted_band() {
        use crate::session::layout::Direction;

        let (dir, mut session) = session();
        session
            .split_focused(Direction::Right, PaneIntegration::Bash)
            .unwrap();
        session
            .split_focused(Direction::Down, PaneIntegration::Bash)
            .unwrap();
        session.focus_direction(Direction::Up, Rect::new(0, 0, 80, 23));

        let ui = UiState::new(dir.path().to_path_buf());
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let buffer = &rendered.buffer;

        // The focused upper-right pane's separators are solid bands: glyph and
        // background share one color, so the line itself is not visible. Its
        // midpoint carries arrows pointing into the pane instead.
        assert_eq!(buffer[(39, 2)].bg, FOCUS_BORDER);
        assert_eq!(buffer[(39, 2)].fg, FOCUS_BORDER);
        assert_eq!(buffer[(39, 2)].symbol(), "|");
        for y in 4..=6 {
            assert_eq!(buffer[(39, y)].symbol(), ">");
            assert_eq!(buffer[(39, y)].fg, STATUS_FG);
            assert_eq!(buffer[(39, y)].bg, FOCUS_BORDER);
        }
        assert_eq!(buffer[(50, 11)].bg, FOCUS_BORDER);
        assert_eq!(buffer[(50, 11)].fg, FOCUS_BORDER);
        assert_eq!(buffer[(50, 11)].symbol(), "-");
        // The midpoint of the bottom border points up into the pane.
        for x in 59..=61 {
            assert_eq!(buffer[(x, 11)].symbol(), "^");
            assert_eq!(buffer[(x, 11)].fg, STATUS_FG);
            assert_eq!(buffer[(x, 11)].bg, FOCUS_BORDER);
        }
        // A divider between two inactive panes keeps the muted style.
        assert_eq!(buffer[(39, 20)].fg, INACTIVE_BORDER);
        assert_eq!(buffer[(39, 20)].bg, Color::Reset);
        assert_eq!(buffer[(39, 20)].symbol(), "|");

        session.shutdown();
        drop(dir);
    }

    #[test]
    fn focused_border_midpoints_point_into_the_pane() {
        use crate::session::layout::Direction;

        let (dir, mut session) = session();
        session
            .split_focused(Direction::Right, PaneIntegration::Bash)
            .unwrap();
        session.focus_direction(Direction::Left, Rect::new(0, 0, 80, 23));

        let ui = UiState::new(dir.path().to_path_buf());
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let buffer = &rendered.buffer;

        // An even split looks the same on both sides, so the focused left
        // pane's dividers carry arrows at their midpoint. The divider at x=39
        // is its right border, so the arrows point left, into the pane.
        for y in 10..=12 {
            assert_eq!(buffer[(39, y)].symbol(), "<", "y={y}");
            assert_eq!(buffer[(39, y)].fg, STATUS_FG);
            assert_eq!(buffer[(39, y)].bg, FOCUS_BORDER);
        }
        // The band between the arrow runs keeps its invisible glyph.
        assert_eq!(buffer[(39, 5)].symbol(), "|");
        assert_eq!(buffer[(39, 5)].fg, FOCUS_BORDER);
        assert_eq!(buffer[(39, 17)].symbol(), "|");
        // Neither pane has a border on the screen edge, so no arrows there.
        for y in 0..23 {
            assert_ne!(buffer[(0, y)].symbol(), ">");
            assert_ne!(buffer[(79, y)].symbol(), "<");
        }

        session.shutdown();
        drop(dir);
    }

    #[test]
    fn focused_lower_pane_colors_its_upper_corner() {
        use crate::session::layout::Direction;

        let (dir, mut session) = session();
        session
            .split_focused(Direction::Right, PaneIntegration::Bash)
            .unwrap();
        session.focus_direction(Direction::Left, Rect::new(0, 0, 80, 23));
        session
            .split_focused(Direction::Down, PaneIntegration::Bash)
            .unwrap();

        let ui = UiState::new(dir.path().to_path_buf());
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let buffer = &rendered.buffer;

        // The focused bottom-left pane's top-right corner sits at the crossing
        // with the divider; it must not be left blank or muted.
        assert_eq!(buffer[(39, 11)].bg, FOCUS_BORDER);
        assert_eq!(buffer[(39, 11)].fg, FOCUS_BORDER);
        assert_eq!(buffer[(39, 11)].symbol(), "+");
        assert_eq!(buffer[(38, 11)].bg, FOCUS_BORDER);
        assert_eq!(buffer[(38, 11)].fg, FOCUS_BORDER);
        assert_eq!(buffer[(38, 11)].symbol(), "-");
        assert_eq!(buffer[(39, 10)].fg, INACTIVE_BORDER);
        assert_eq!(buffer[(39, 10)].bg, Color::Reset);
        assert_eq!(buffer[(39, 10)].symbol(), "|");

        session.shutdown();
        drop(dir);
    }

    #[test]
    fn renders_the_integration_selector_inside_its_pane() {
        let (dir, mut session) = session();
        session
            .create_project(
                dir.path().to_path_buf(),
                Some("select".into()),
                PaneIntegration::Select,
            )
            .unwrap();
        let ui = UiState::new(dir.path().to_path_buf());
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let text = text(&rendered.buffer);
        assert!(text.contains("open pane"), "{text}");
        assert!(text.contains("bash"), "{text}");
        assert!(text.contains("pi"), "{text}");
        assert!(text.contains("emacs"), "{text}");
        assert!(text.contains("Enter open"), "{text}");
        assert!(text.contains("[pane 0]"), "{text}");
        assert!(!text.contains("[open pane]"), "{text}");
        // The selector is pane content; the status bar still spans the screen.
        assert!(text.lines().last().unwrap_or_default().contains(brand()));
        session.shutdown();
        drop(dir);
    }

    #[test]
    fn renders_the_rename_prompt_label() {
        let (dir, session) = session();
        let mut ui = UiState::new(dir.path().to_path_buf());
        ui.open_prompt(crate::ui::Prompt::rename(
            crate::ui::PromptKind::RenameMemory,
            crate::ui::PromptTarget::Memory("note".into()),
            "rename memory: ",
            "Note",
        ));
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let text = text(&rendered.buffer);
        assert!(text.contains("[rename memory]"), "{text}");
        assert!(text.contains("rename memory:"), "{text}");
        drop(dir);
    }

    #[test]
    fn status_bar_tracks_the_focused_pane_index() {
        use crate::session::layout::Direction;

        let (dir, mut session) = session();
        session
            .split_focused(Direction::Right, PaneIntegration::Bash)
            .unwrap();
        let ui = UiState::new(dir.path().to_path_buf());
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let text = text(&rendered.buffer);
        assert!(text.contains("[pane 1]"), "{text}");
        session.shutdown();
        drop(dir);
    }

    #[test]
    fn renders_the_project_path_picker() {
        let (dir, session) = session();
        let mut ui = UiState::new(dir.path().to_path_buf());
        ui.open_path_picker(crate::ui::PathPicker::new(
            dir.path().to_path_buf(),
            vec![dir.path().join("child")],
        ));
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let text = text(&rendered.buffer);
        assert!(text.contains("new project:"), "{text}");
        assert!(
            text.lines().any(|line| line.trim_end().ends_with(" .")),
            "{text}"
        );
        assert!(!text.contains("use this directory"), "{text}");
        assert!(text.contains("child/"), "{text}");
        assert!(text.contains("C-n new dir"), "{text}");
        assert!(text.contains("[project path]"), "{text}");
        drop(dir);
    }

    #[test]
    fn renders_the_help_overlay() {
        let (dir, session) = session();
        let mut ui = UiState::new(dir.path().to_path_buf());
        ui.open_help();
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 60), 0, None);
        let text = text(&rendered.buffer);
        assert_eq!(text.lines().next().unwrap_or_default().trim_end(), "help");
        assert!(rendered.buffer[(0, 0)].modifier.contains(Modifier::BOLD));
        assert!(
            text.contains("C-v is the prefix for all mmux commands"),
            "{text}"
        );
        assert!(text.contains("Up/Down scroll | C-g close"), "{text}");
        assert!(text.contains("open project switcher"), "{text}");
        assert!(text.contains("C-{0,1,2,3}"), "{text}");
        assert!(text.contains("C-g to cancel mmux actions"), "{text}");
        assert!(text.contains("h/C-h"), "{text}");
        assert!(text.contains("<arrows>     select pane"), "{text}");
        assert!(text.contains("new memory"), "{text}");
        assert!(text.contains("archived list"), "{text}");
        assert!(text.contains("[help]"), "{text}");
        assert!(!text.contains("No panes"), "{text}");
        drop(dir);
    }

    #[test]
    fn prompt_cursor_is_inside_the_screen() {
        let (dir, session) = session();
        let mut ui = UiState::new(dir.path().to_path_buf());
        ui.mode = Mode::Prompt;
        ui.prompt = Some(crate::ui::Prompt::new(
            crate::ui::PromptKind::NewProjectName,
            "project name: ",
            "api",
        ));
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let (x, y) = rendered.cursor.unwrap();
        assert!(x < 80 && y < 24);
        drop(dir);
    }

    #[test]
    fn a_client_view_is_clipped_to_its_own_terminal() {
        let (dir, mut session) = session();
        let project = session.active_project().unwrap().id;

        // The project is wider and taller than this client: the client sees
        // its top-left, and the status bar stays on the client's last row.
        session.set_project_view_size(project, (30, 100));
        session.resize_project(project);
        let ui = UiState::new(dir.path().to_path_buf());
        let screen = Rect::new(0, 0, 60, 20);
        let rendered = render(&session, &ui, screen, 0, None);
        assert_eq!(rendered.buffer.area, screen);
        assert_eq!(rendered.buffer[(0, 19)].bg, ACCENT);
        assert_ne!(rendered.buffer[(0, 0)].bg, ACCENT);

        // A client larger than the project pads instead of stretching panes.
        session.set_project_view_size(project, (10, 30));
        session.resize_project(project);
        let rendered = render(&session, &ui, screen, 0, None);
        assert_eq!(rendered.buffer[(0, 19)].bg, ACCENT);
        assert_eq!(rendered.buffer[(50, 5)].symbol(), " ");

        session.shutdown();
        drop(dir);
    }

    #[test]
    fn renders_pane_output() {
        let dir = tempfile::TempDir::new().unwrap();
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let config = SessionConfig::new((24, 80), None);
        let mut session = Session::new(config, events);
        session
            .create_project(
                dir.path().to_path_buf(),
                Some("api".into()),
                PaneIntegration::Bash,
            )
            .unwrap();
        let pane = session.active_pane().unwrap();
        pane.write_input(b"printf 'PANE_MARKER\\n'\n").unwrap();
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
    fn selection_columns_split_the_first_and_last_lines() {
        use crate::session::pane::LinePos;
        // A selection from line 10 column 3 to line 12 column 7.
        let start = LinePos::new(10, 3);
        let end = LinePos::new(12, 7);
        assert_eq!(selection_columns(start, end, 9, 80), None);
        assert_eq!(selection_columns(start, end, 10, 80), Some((3, 80)));
        assert_eq!(selection_columns(start, end, 11, 80), Some((0, 80)));
        assert_eq!(selection_columns(start, end, 12, 80), Some((0, 7)));
        assert_eq!(selection_columns(start, end, 13, 80), None);
        // Within one line both ends apply.
        let single = (LinePos::new(4, 2), LinePos::new(4, 6));
        assert_eq!(selection_columns(single.0, single.1, 4, 80), Some((2, 6)));
    }

    #[test]
    fn a_selection_reverses_its_cells_and_nothing_else() {
        let dir = tempfile::TempDir::new().unwrap();
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let mut session = Session::new(SessionConfig::new((24, 80), None), events);
        session
            .create_project(
                dir.path().to_path_buf(),
                Some("api".into()),
                PaneIntegration::Bash,
            )
            .unwrap();
        let project = session.active_project().map(|project| project.id).unwrap();
        session.set_project_view_size(project, (24, 80));
        assert!(session.resize_project(project));
        let pane = session.active_pane().unwrap();
        pane.write_input(b"printf 'SELECTME\\n'\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline && !pane.contents().contains("SELECTME") {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        let mut ui = UiState::new(dir.path().to_path_buf());
        let line = pane.line_at(0);
        let selected = crate::session::pane::LinePos::new;
        ui.selection = Some(Selection {
            pane: pane.id(),
            anchor: selected(line, 1),
            focus: selected(line, 5),
        });
        let rendered = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        let reversed = |x: u16, y: u16| {
            rendered.buffer[(x, y)]
                .modifier
                .contains(Modifier::REVERSED)
        };
        // Columns 1..5 of the pane's top row are highlighted, the rest is not.
        assert!(!reversed(0, 0));
        for x in 1..5 {
            assert!(reversed(x, 0), "column {x} should be selected");
        }
        assert!(!reversed(5, 0));
        // The row below is a different line and stays unselected.
        assert!(!reversed(1, 1));
        let text = text(&rendered.buffer);
        assert!(text.contains("SELECTME"), "{text}");

        // Without a selection nothing is reversed.
        ui.selection = None;
        let plain = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        assert!(!plain.buffer[(1, 0)].modifier.contains(Modifier::REVERSED));

        session.shutdown();
        drop(dir);
    }

    #[test]
    fn the_projection_clips_the_layout_to_the_client() {
        // A project recorded at 29 rows shown on a client with 23 content rows:
        // the extra rows are clipped, so neither cells nor the cursor can reach
        // the status bar.
        let layout = Rect::new(0, 0, 80, 29);
        let screen = Rect::new(0, 0, 80, 23);
        let projection = Projection::new(layout, screen);
        assert_eq!(projection.visible(), Rect::new(0, 0, 80, 23));

        // The client's buffer includes the status bar row, which the layout must
        // never reach.
        let mut dst = Buffer::empty(Rect::new(0, 0, 80, 24));
        let mut src = Buffer::empty(layout);
        for y in 0..layout.height {
            src.set_string(0, y, format!("row {y}"), Style::default());
        }
        projection.copy(&mut dst, &src);
        assert_eq!(dst[(0, 22)].symbol(), "r");
        assert_eq!(dst[(0, 23)].symbol(), " ");

        // The cursor follows the same clipping.
        assert_eq!(projection.point((5, 22)), Some((5, 22)));
        assert_eq!(projection.point((5, 23)), None);
        assert_eq!(projection.point((5, 28)), None);
        assert_eq!(projection.point((80, 0)), None);

        // A client larger than the layout sees the layout, not extra rows.
        let big = Projection::new(layout, Rect::new(0, 0, 100, 40));
        assert_eq!(big.visible(), Rect::new(0, 0, 80, 29));
        assert_eq!(big.point((79, 28)), Some((79, 28)));
        assert_eq!(big.point((80, 28)), None);
    }

    #[test]
    fn a_scrolled_pane_shows_history_and_hides_the_cursor() {
        let dir = tempfile::TempDir::new().unwrap();
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let mut session = Session::new(SessionConfig::new((24, 80), None), events);
        session
            .create_project(
                dir.path().to_path_buf(),
                Some("api".into()),
                PaneIntegration::Bash,
            )
            .unwrap();
        // Lay the panes out the size a client would report, status bar included.
        let project = session.active_project().map(|project| project.id).unwrap();
        session.set_project_view_size(project, (24, 80));
        assert!(session.resize_project(project));
        let pane = session.active_pane().unwrap();
        pane.write_input(b"seq 1 200\n").unwrap();

        // Enough output has scrolled for the pane to have a history; the echoed
        // command line alone creates none, so this cannot pass early.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline
            && pane.with_screen(|screen| screen.scrollback_len()) < 5
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            pane.with_screen(|screen| screen.scrollback_len()) >= 5,
            "the pane kept its history"
        );

        let ui = UiState::new(dir.path().to_path_buf());
        let live = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        assert!(live.cursor.is_some(), "the live screen owns the cursor");

        assert!(pane.scroll_history(5));
        let scrolled = render(&session, &ui, Rect::new(0, 0, 80, 24), 0, None);
        // The cursor belongs to the live screen, which is out of view.
        assert_eq!(scrolled.cursor, None);
        let text = text(&scrolled.buffer);
        assert!(text.contains("[history -5]"), "{text}");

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
