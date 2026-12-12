use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::chat::{ChatItem, ChatLog, ChatSelection, Timing};
use crate::editor::{CONTINUATION_PREFIX, PROMPT_PREFIX};
use crate::harness::Status;
use crate::menu::Menu;
use crate::theme::Theme;

const MAX_PROMPT_HEIGHT: u16 = 7;

pub fn draw(frame: &mut Frame<'_>, app: &mut App, theme: &Theme) {
    app.sync_menu();
    let area = frame.area();
    if area.is_empty() {
        return;
    }
    if app.tree_selection.is_some() {
        draw_tree(frame, area, app, theme);
        return;
    }

    frame.render_widget(
        Block::default().style(Style::default().fg(theme.fg).bg(theme.bg)),
        area,
    );
    if area.height == 1 {
        app.chat_area = Rect::ZERO;
        app.chat_visible_start = 0;
        draw_status(frame, area, &app.status, theme);
        return;
    }

    let prompt_width = area
        .width
        .saturating_sub(PROMPT_PREFIX.width() as u16)
        .max(1) as usize;
    let wrapped = app.editor.wrapped(prompt_width);
    let status_height = 1;
    let menu = app.menu().cloned();
    let menu_height = menu
        .as_ref()
        .map_or(0, |menu| (menu.items.len().min(5) + 1) as u16);
    let reserved_height = status_height + 1 + menu_height;
    let max_prompt_height = area.height.saturating_sub(reserved_height).max(1);
    let prompt_height =
        (wrapped.lines.len() as u16).clamp(1, max_prompt_height.min(MAX_PROMPT_HEIGHT));

    let mut constraints = vec![Constraint::Min(0)];
    if menu_height > 0 {
        constraints.push(Constraint::Length(menu_height));
    }
    constraints.extend([
        Constraint::Length(status_height),
        Constraint::Length(prompt_height),
    ]);
    let areas = Layout::vertical(constraints).split(area);
    let chat_area = areas[0];
    let menu_area = (menu_height > 0).then_some(areas[1]);
    let status_area = areas[areas.len() - 2];
    let prompt_area = areas[areas.len() - 1];

    draw_chat(frame, chat_area, app, theme);
    if let (Some(menu_area), Some(menu)) = (menu_area, menu.as_ref()) {
        draw_menu(frame, menu_area, menu, theme);
    }
    draw_status(frame, status_area, &app.status, theme);
    draw_prompt(frame, prompt_area, &wrapped, theme, app.cursor_visible());
}

fn draw_tree(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    frame.buffer_mut().reset();
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    frame.render_widget(Block::default().style(normal), area);
    let entries = app.tree_entries();
    frame.render_widget(
        Paragraph::new(format!("session tree ({} queries)", entries.len())).style(
            Style::default()
                .fg(theme.accent)
                .bg(theme.bg)
                .add_modifier(Modifier::BOLD),
        ),
        Rect { height: 1, ..area },
    );
    frame.render_widget(
        Paragraph::new("↑/↓ move · enter jump · esc close")
            .style(Style::default().fg(theme.fg_light).bg(theme.bg)),
        Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1,
            ..area
        },
    );

    let height = area.height.saturating_sub(2) as usize;
    if height == 0 {
        return;
    }
    if entries.is_empty() {
        frame.render_widget(
            Paragraph::new("no user prompts").style(normal),
            Rect {
                y: area.y + 1,
                height: 1,
                ..area
            },
        );
        return;
    }

    let selected = app
        .selected_tree_entry()
        .unwrap_or(0)
        .min(entries.len() - 1);
    if selected < app.tree_scroll {
        app.tree_scroll = selected;
    }
    if selected >= app.tree_scroll + height {
        app.tree_scroll = selected + 1 - height;
    }
    app.tree_scroll = app.tree_scroll.min(entries.len().saturating_sub(height));

    for (display, (index, entry)) in entries
        .iter()
        .enumerate()
        .skip(app.tree_scroll)
        .take(height)
        .enumerate()
    {
        let last = index + 1 == entries.len();
        let branch = if last { "└─ " } else { "├─ " };
        let style = if index == selected {
            Style::default().fg(theme.fg).bg(theme.cursor)
        } else {
            normal
        };
        let line = ellipsize_line(
            Line::from(vec![
                Span::styled(
                    branch,
                    Style::default()
                        .fg(theme.fg_light)
                        .bg(style.bg.unwrap_or(theme.bg)),
                ),
                Span::styled(
                    format!("Q{} ", entry.query),
                    style.add_modifier(Modifier::BOLD),
                ),
                Span::styled(entry.text.clone(), style),
            ]),
            area.width as usize,
            theme.fg_light,
        );
        frame.render_widget(
            Paragraph::new(line).style(style),
            Rect {
                y: area.y + 1 + display as u16,
                height: 1,
                ..area
            },
        );
    }
}

struct ChatLine {
    line: Line<'static>,
    background: Option<Color>,
    owner: Option<usize>,
    user_first_line: Option<String>,
    inset: u16,
    right_inset: u16,
    counter: Option<String>,
    single_line: bool,
}

#[derive(Debug)]
struct ItemRange {
    owner: usize,
    start: usize,
    end: usize,
    user_first_line: Option<String>,
}

#[derive(Debug)]
struct CachedChatLine {
    paragraph: Paragraph<'static>,
    background: Option<Color>,
    start: usize,
    height: usize,
    inset: u16,
    right_inset: u16,
    counter: Option<String>,
}

impl CachedChatLine {
    fn end(&self) -> usize {
        self.start + self.height
    }
}

#[derive(Debug, Default)]
pub(crate) struct ChatLayout {
    revision: u64,
    epoch: u64,
    item_count: usize,
    last_update_item_count: usize,
    last_was_model: Option<bool>,
    width: u16,
    show_thinking: bool,
    show_tool_content: bool,
    theme: Option<Theme>,
    lines: Vec<CachedChatLine>,
    user_prompts: Vec<ItemRange>,
    total_height: usize,
}

impl ChatLayout {
    fn needs_rebuild(&self, app: &App, width: u16, theme: &Theme) -> bool {
        self.epoch != app.chat.epoch()
            || app.chat.len() < self.item_count
            || self.width != width
            || self.show_thinking != app.show_thinking
            || self.show_tool_content != app.show_tool_content
            || self.theme.as_ref() != Some(theme)
    }

    fn new(app: &App, width: u16, theme: &Theme) -> Self {
        Self {
            epoch: app.chat.epoch(),
            width,
            show_thinking: app.show_thinking,
            show_tool_content: app.show_tool_content,
            theme: Some(theme.clone()),
            ..Self::default()
        }
    }
}

fn styled_heading(label: &str, details: &str, theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::styled(
        label.to_owned(),
        Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
    )];
    let details = details.trim();
    if !details.is_empty() {
        spans.push(Span::styled(
            format!(" {details}"),
            Style::default().fg(theme.fg),
        ));
    }
    Line::from(spans)
}

fn draw_chat(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    app.chat_area = area;
    if area.is_empty() {
        app.chat_visible_start = 0;
        app.user_prompt_rows.clear();
        app.chat_scroll.update_metrics(0, 0);
        return;
    }

    let rebuild = app.chat_layout.needs_rebuild(app, area.width, theme);
    let update = rebuild || app.chat_layout.revision != app.chat.revision();
    if rebuild {
        app.chat_layout = ChatLayout::new(app, area.width, theme);
    }
    if update {
        let start = app.chat_layout.item_count;
        extend_chat_layout(
            &mut app.chat_layout,
            &app.chat,
            app.show_thinking,
            app.show_tool_content,
            area.width,
            theme,
            start,
        );
        app.user_prompt_rows = app
            .chat_layout
            .user_prompts
            .iter()
            .map(|range| range.start)
            .collect();
    }

    app.chat_scroll
        .update_metrics(app.chat_layout.total_height, area.height as usize);
    let visible_start = app.chat_scroll.top();
    app.chat_visible_start = visible_start;
    let visible_end = visible_start + area.height as usize;

    let first = app
        .chat_layout
        .lines
        .partition_point(|line| line.end() <= visible_start);
    for line in &app.chat_layout.lines[first..] {
        if line.start >= visible_end {
            break;
        }
        let top = line.start.max(visible_start);
        let bottom = line.end().min(visible_end);
        let target = Rect {
            x: area.x,
            y: area.y + (top - visible_start) as u16,
            width: area.width,
            height: (bottom - top) as u16,
        };
        if let Some(background) = line.background {
            frame.render_widget(
                Block::default().style(Style::default().fg(theme.fg).bg(background)),
                target,
            );
        }
        let counter_width = line
            .counter
            .as_ref()
            .map_or(0, |counter| counter.width() as u16);
        let content = Rect {
            x: target.x + line.inset,
            width: target
                .width
                .saturating_sub(line.inset + line.right_inset + counter_width),
            ..target
        };
        let skip = (top - line.start).min(u16::MAX as usize) as u16;
        frame.render_widget(line.paragraph.clone().scroll((skip, 0)), content);
        if let Some(counter) = &line.counter {
            let counter_area = Rect {
                x: target.x + target.width - counter_width,
                width: counter_width,
                ..target
            };
            frame.render_widget(
                Paragraph::new(counter.as_str())
                    .alignment(Alignment::Right)
                    .style(
                        Style::default()
                            .fg(theme.fg_light)
                            .bg(line.background.unwrap_or(theme.bg)),
                    ),
                counter_area,
            );
        }
    }

    app.selected_text = app.chat_selection.and_then(|selection| {
        apply_chat_selection(frame.buffer_mut(), area, visible_start, &selection, theme)
    });

    if let Some(first_line) = sticky_user_line(&app.chat_layout.user_prompts, visible_start) {
        let sticky = Rect { height: 1, ..area };
        let base_style = Style::default().fg(theme.fg).bg(theme.user_bg);
        let style = base_style.add_modifier(Modifier::ITALIC);
        // Blocks patch existing cells rather than erasing them. Reset symbols
        // and styles so neither long text nor modifiers can leak through.
        for x in sticky.x..sticky.x + sticky.width {
            if let Some(cell) = frame.buffer_mut().cell_mut((x, sticky.y)) {
                cell.reset();
            }
        }
        frame.render_widget(Block::default().style(base_style), sticky);
        let content = Rect {
            x: sticky.x + 2,
            width: sticky.width.saturating_sub(4),
            ..sticky
        };
        let line = ellipsize_line(
            Line::from(vec![
                Span::styled("> ", base_style),
                Span::styled(first_line.to_owned(), style),
            ]),
            content.width as usize,
            theme.fg_light,
        );
        frame.render_widget(Paragraph::new(line), content);
    }
}

fn ellipsize_line(line: Line<'static>, max_width: usize, ellipsis_fg: Color) -> Line<'static> {
    let total_width = line
        .spans
        .iter()
        .map(|span| span.content.width())
        .sum::<usize>();
    if total_width <= max_width {
        return line;
    }
    if max_width <= 3 {
        return Line::from(Span::styled(".".repeat(max_width), ellipsis_fg));
    }

    let mut remaining = max_width - 3;
    let mut spans = Vec::new();
    'lines: for span in line.spans {
        let mut text = String::new();
        for grapheme in span.content.graphemes(true) {
            let width = grapheme.width();
            if width > remaining {
                break;
            }
            text.push_str(grapheme);
            remaining -= width;
        }
        if !text.is_empty() {
            spans.push(Span::styled(text, span.style));
        }
        if remaining == 0 {
            break 'lines;
        }
    }
    spans.push(Span::styled("...", ellipsis_fg));
    Line::from(spans)
}

fn extend_chat_layout(
    layout: &mut ChatLayout,
    chat: &ChatLog,
    show_thinking: bool,
    show_tool_content: bool,
    width: u16,
    theme: &Theme,
    start_index: usize,
) {
    let mut lines = Vec::new();
    let mut previous_was_model = layout.last_was_model;
    for (item_index, item) in chat.iter().enumerate().skip(start_index) {
        if !show_thinking && matches!(item, ChatItem::Thinking(_)) {
            continue;
        }

        let is_model = matches!(item, ChatItem::Thinking(_) | ChatItem::Assistant(_));
        if previous_was_model.is_some_and(|previous| previous != is_model) {
            lines.push(ChatLine {
                line: Line::default(),
                background: None,
                owner: None,
                user_first_line: None,
                inset: 0,
                right_inset: 0,
                counter: None,
                single_line: false,
            });
        }
        previous_was_model = Some(is_model);

        let user_first_line = match item {
            ChatItem::User(text) => text.split('\n').next().map(str::to_owned),
            _ => None,
        };
        let background = match item {
            ChatItem::User(_) => Some(theme.user_bg),
            ChatItem::ToolCall { .. } => Some(theme.tool_bg),
            ChatItem::System { .. } => Some(theme.sys_bg),
            ChatItem::Error { .. } => Some(theme.err_bg),
            _ => None,
        };
        let mut item_lines = Vec::new();
        let mut line_insets = Vec::new();
        let mut counter = None;
        match item {
            ChatItem::User(text) => {
                item_lines.extend(crate::highlight::markdown_lines(text, theme));
            }
            ChatItem::Assistant(text) => {
                item_lines.extend(crate::highlight::markdown_lines(text, theme));
            }
            ChatItem::Thinking(text) => {
                item_lines.extend(text.split('\n').map(|text| {
                    Line::from(Span::styled(
                        text.to_owned(),
                        Style::default()
                            .fg(theme.fg_light)
                            .add_modifier(Modifier::ITALIC),
                    ))
                }));
            }
            ChatItem::System {
                name,
                params,
                body,
                timing,
            } => {
                counter = Some(format_timing(*timing));
                item_lines.push(styled_heading(name, params, theme));
                item_lines.extend(body.split('\n').map(|text| {
                    Line::from(Span::styled(
                        text.to_owned(),
                        Style::default().fg(theme.fg_light),
                    ))
                }));
            }
            ChatItem::Error {
                source,
                body,
                timing,
            } => {
                counter = Some(format_timing(*timing));
                item_lines.push(styled_heading("error", source, theme));
                item_lines.extend(body.split('\n').map(|text| {
                    Line::from(Span::styled(
                        text.to_owned(),
                        Style::default().fg(theme.fg_light),
                    ))
                }));
            }
            ChatItem::ToolCall {
                name,
                arguments,
                result,
                timing,
            } => {
                counter = Some(format_timing(*timing));
                item_lines.push(styled_heading(name, arguments, theme));
                if show_tool_content {
                    item_lines.push(Line::from(Span::styled(
                        result.clone(),
                        Style::default().fg(theme.fg_light),
                    )));
                }
            }
        }
        let default_insets = if matches!(item, ChatItem::User(_)) {
            (2, 2)
        } else {
            (0, 0)
        };
        if line_insets.is_empty() {
            line_insets.resize(item_lines.len(), default_insets);
        }
        lines.extend(item_lines.into_iter().zip(line_insets).enumerate().map(
            |(index, (line, (inset, right_inset)))| ChatLine {
                line,
                background,
                owner: Some(item_index),
                user_first_line: user_first_line.clone(),
                inset,
                right_inset,
                counter: (index == 0).then(|| counter.clone()).flatten(),
                single_line: match item {
                    ChatItem::ToolCall { .. } => index == 0 && !show_tool_content,
                    ChatItem::System { .. } | ChatItem::Error { .. } => index == 0,
                    _ => false,
                },
            },
        ));
    }

    layout.lines.reserve(lines.len());
    let mut total_height = layout.total_height;
    for item in lines {
        let style = Style::default()
            .fg(theme.fg)
            .bg(item.background.unwrap_or(theme.bg));
        let inset = if width > 4 { item.inset } else { 0 };
        let counter_width = item.counter.as_ref().map_or(0, |counter| counter.width());
        let content_width = width
            .saturating_sub(inset + item.right_inset + counter_width as u16)
            .max(1);
        let line = if item.single_line {
            ellipsize_line(item.line, content_width as usize, theme.fg_light)
        } else {
            item.line
        };
        let paragraph = Paragraph::new(line).style(style).wrap(Wrap { trim: false });
        let height = if item.single_line {
            1
        } else {
            paragraph.line_count(content_width).max(1)
        };
        let start = total_height;
        total_height = total_height.saturating_add(height);
        if let Some(first_line) = item.user_first_line {
            let owner = item.owner.unwrap();
            if layout
                .user_prompts
                .last()
                .is_some_and(|range| range.owner == owner)
            {
                layout.user_prompts.last_mut().unwrap().end = total_height;
            } else {
                layout.user_prompts.push(ItemRange {
                    owner,
                    start,
                    end: total_height,
                    user_first_line: Some(first_line),
                });
            }
        }
        layout.lines.push(CachedChatLine {
            paragraph,
            background: item.background,
            start,
            height,
            inset,
            right_inset: item.right_inset,
            counter: item.counter,
        });
    }

    layout.revision = chat.revision();
    layout.item_count = chat.len();
    layout.last_update_item_count = chat.len() - start_index;
    layout.last_was_model = previous_was_model;
    layout.total_height = total_height;
}

fn format_timing(timing: Timing) -> String {
    format!(
        "{}/{}",
        format_duration(timing.current),
        format_duration(timing.total)
    )
}

fn format_duration(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{:.1}s", duration.as_secs_f64().max(0.1))
    } else if seconds < 3_600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3_600, seconds % 3_600 / 60)
    }
}

fn apply_chat_selection(
    buffer: &mut Buffer,
    area: Rect,
    visible_start: usize,
    selection: &ChatSelection,
    theme: &Theme,
) -> Option<String> {
    let (start, end) = selection.ordered();
    if start == end {
        return None;
    }
    let visible_end = visible_start + area.height as usize;
    let first_row = start.row.max(visible_start);
    let last_row = end.row.min(visible_end.saturating_sub(1));

    let mut selected_rows = Vec::new();
    for row in first_row..=last_row {
        let screen_y = area.y + (row - visible_start) as u16;
        let text_width = (0..area.width)
            .rev()
            .find(|x| {
                buffer
                    .cell((area.x + x, screen_y))
                    .is_some_and(|cell| !cell.symbol().trim().is_empty())
            })
            .map_or(0, |x| x as usize + 1);
        let from = if row == start.row { start.column } else { 0 };
        let to = if row == end.row {
            end.column
        } else {
            area.width as usize
        };

        let end_column = to.min(text_width);
        let mut selected_row = String::new();
        for column in from..end_column {
            if let Some(cell) = buffer.cell_mut((area.x + column as u16, screen_y)) {
                selected_row.push_str(cell.symbol());
                cell.fg = theme.fg;
                cell.bg = theme.highlight;
            }
        }
        selected_rows.push(selected_row);
    }
    let selected = selected_rows.join("\n");
    (!selected.is_empty()).then_some(selected)
}

fn sticky_user_line(ranges: &[ItemRange], visible_start: usize) -> Option<&str> {
    let next = ranges.partition_point(|range| range.end <= visible_start);
    if next < ranges.len() && ranges[next].start <= visible_start {
        // This prompt is already visible, so an overlay would duplicate it.
        return None;
    }
    next.checked_sub(1)
        .and_then(|index| ranges[index].user_first_line.as_deref())
}

fn format_tps(value: f64) -> String {
    if !value.is_finite() || value == 0.0 {
        return "0TPS".to_owned();
    }

    let exponent = value.abs().log10().floor() as i32;
    let formatted = if !(-3..4).contains(&exponent) {
        trim_decimal_zeros(&format!("{value:.3e}"))
    } else {
        let decimal_places = (3 - exponent).max(0) as usize;
        let formatted = trim_decimal_zeros(&format!("{value:.decimal_places$}"));
        // Rounding at a decade boundary can add a digit (for example,
        // 9999.9 becoming 10000), so switch to scientific notation.
        if !formatted.contains('.') && formatted.len() > 4 {
            trim_decimal_zeros(&format!("{value:.3e}"))
        } else {
            formatted
        }
    };
    format!("{formatted}TPS")
}

fn trim_decimal_zeros(value: &str) -> String {
    let (mantissa, exponent) = value
        .split_once('e')
        .map_or((value, None), |(mantissa, exponent)| {
            (mantissa, Some(exponent))
        });
    let mantissa = if mantissa.contains('.') {
        mantissa.trim_end_matches('0').trim_end_matches('.')
    } else {
        mantissa
    };
    exponent.map_or_else(
        || mantissa.to_owned(),
        |exponent| format!("{mantissa}e{exponent}"),
    )
}

fn draw_status(frame: &mut Frame<'_>, area: Rect, status: &Status, theme: &Theme) {
    if area.is_empty() {
        return;
    }

    let normal = Style::default().fg(theme.fg).bg(theme.status_bg);
    // Emacs' mode-line-buffer-id uses a red underline (and overline, which
    // terminals cannot draw) around the buffer/project name.
    let mut project_style = Style::default()
        .fg(theme.fg)
        .bg(theme.status_bg)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    project_style.underline_color = Some(theme.status_highlight);
    frame.render_widget(Block::default().style(normal), area);

    let session = format!("{} ", status.session_status);
    let project = status.directory.clone();
    let context = format!(
        "{}%/{} ",
        status.context_percent(),
        status.formatted_context_limit()
    );
    let speed = format!("{} ", format_tps(status.tokens_per_second));
    let cost = format!("${:.3} ", status.cost_usd);
    let left_width =
        session.width() + project.width() + context.width() + speed.width() + cost.width();
    let left = Paragraph::new(Line::from(vec![
        Span::styled(session, normal),
        Span::styled(project, project_style),
        Span::raw(" "),
        Span::styled(context, normal),
        Span::styled(speed, normal),
        Span::styled(cost, normal),
    ]))
    .style(normal);

    if left_width >= area.width as usize {
        frame.render_widget(left, area);
        return;
    }
    let [left_area, right_area] =
        Layout::horizontal([Constraint::Length(left_width as u16), Constraint::Min(0)]).areas(area);
    frame.render_widget(left, left_area);
    frame.render_widget(
        Paragraph::new(format!("{} ({}) ", status.model, status.thinking_level))
            .style(normal)
            .alignment(Alignment::Right),
        right_area,
    );
}

fn draw_menu(frame: &mut Frame<'_>, area: Rect, menu: &Menu, theme: &Theme) {
    if area.is_empty() {
        return;
    }
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    frame.render_widget(Block::default().style(normal), area);
    frame.render_widget(
        Paragraph::new(menu.kind.title()).style(Style::default().fg(theme.fg).bg(theme.status_bg)),
        Rect { height: 1, ..area },
    );
    let selected = menu.selected_index();
    let visible = area.height.saturating_sub(1) as usize;
    let start = selected
        .saturating_sub(visible.saturating_sub(1))
        .min(menu.items.len().saturating_sub(visible));
    for (index, item) in menu.items.iter().enumerate().skip(start).take(visible) {
        let background = if index == selected {
            theme.menu_selection
        } else {
            theme.bg
        };
        let style = Style::default().fg(theme.fg).bg(background);
        let name_style = Style::default().fg(theme.menu_command).bg(background);
        let marker = if index == selected { "> " } else { "  " };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(marker, style),
                Span::styled(item.label.clone(), name_style),
                Span::styled(format!("  {}", item.description), style),
            ]))
            .style(style),
            Rect {
                y: area.y + 1 + (index - start) as u16,
                height: 1,
                ..area
            },
        );
    }
}

fn draw_prompt(
    frame: &mut Frame<'_>,
    area: Rect,
    wrapped: &crate::editor::WrappedText,
    theme: &Theme,
    show_cursor: bool,
) {
    if area.is_empty() {
        return;
    }

    let height = area.height as usize;
    let first_row = wrapped
        .cursor_row
        .saturating_sub(height.saturating_sub(1))
        .min(wrapped.lines.len().saturating_sub(height));
    let hidden_above = first_row > 0;
    let hidden_below = first_row + height < wrapped.lines.len();
    let lines = wrapped
        .lines
        .iter()
        .enumerate()
        .skip(first_row)
        .take(height)
        .map(|(index, text)| {
            let (prefix, style) = if index == first_row && hidden_above {
                ("^ ", Style::default().fg(theme.accent))
            } else if index + 1 == first_row + height && hidden_below {
                ("v ", Style::default().fg(theme.accent))
            } else if index == 0 {
                (PROMPT_PREFIX, Style::default().fg(theme.accent))
            } else {
                (
                    CONTINUATION_PREFIX,
                    Style::default().fg(theme.fg).add_modifier(Modifier::DIM),
                )
            };
            let highlighted = wrapped.lines.len() > 1 && index == wrapped.cursor_row;
            let text_background = if highlighted {
                theme.line_highlight
            } else {
                theme.bg
            };
            Line::from(vec![
                Span::styled(prefix, style),
                Span::styled(
                    text.as_str(),
                    Style::default().fg(theme.fg).bg(text_background),
                ),
            ])
        })
        .collect::<Vec<_>>();

    frame.render_widget(
        Paragraph::new(lines).style(Style::default().fg(theme.fg).bg(theme.bg)),
        area,
    );

    let cursor_x = (area.x + PROMPT_PREFIX.width() as u16 + wrapped.cursor_column as u16)
        .min(area.x + area.width.saturating_sub(1));
    let cursor_y = area.y + wrapped.cursor_row.saturating_sub(first_row) as u16;
    if show_cursor && let Some(cell) = frame.buffer_mut().cell_mut((cursor_x, cursor_y)) {
        cell.fg = theme.fg;
        cell.bg = theme.cursor;
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::chat::ChatPosition;
    use crate::config::Config;

    fn row(terminal: &Terminal<TestBackend>, y: u16) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer.cell((x, y)).unwrap().symbol())
            .collect()
    }

    #[test]
    fn status_uses_one_line_with_left_priority_and_model_on_the_right() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("slop/qw".into());
        let backend = TestBackend::new(100, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let status = row(&terminal, 4);
        assert!(status.starts_with("new slop/qw 42%/130k 42.8TPS $0.137 "));
        assert!(status.contains("claude-sonnet-4.5 (high)"));
        let project_cell = terminal.backend().buffer().cell((4, 4)).unwrap();
        assert_eq!(project_cell.fg, theme.fg);
        assert_eq!(project_cell.bg, theme.status_bg);
        assert!(project_cell.modifier.contains(Modifier::UNDERLINED));
        assert_eq!(project_cell.underline_color, theme.status_highlight);
        let project_padding = terminal.backend().buffer().cell((11, 4)).unwrap();
        assert_eq!(project_padding.bg, theme.status_bg);
        assert_eq!(project_padding.fg, theme.fg);
        let status_cell = terminal.backend().buffer().cell((0, 4)).unwrap();
        assert_eq!(status_cell.fg, theme.fg);
        assert_eq!(status_cell.bg, theme.status_bg);
    }

    #[test]
    fn offscreen_user_prompt_sticks_until_the_next_turn() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let response = (0..30)
            .map(|line| format!("response line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.set_chat(vec![
            ChatItem::User("first prompt\ncontinued prompt".into()),
            ChatItem::Assistant(response.clone()),
        ]);
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).starts_with("  > first prompt"));
        assert!(!row(&terminal, 0).contains("continued prompt"));
        assert_eq!(
            terminal.backend().buffer().cell((39, 0)).unwrap().bg,
            theme.user_bg
        );

        app.extend_chat([
            ChatItem::User("second prompt".into()),
            ChatItem::Assistant(response),
        ]);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 0).starts_with("  > second prompt"));
    }

    #[test]
    fn sticky_prompt_does_not_inherit_modifiers_from_covered_text() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::User("pinned prompt".into())]);
        app.extend_chat((0..20).map(|index| ChatItem::ToolCall {
            name: format!("tool{index}"),
            arguments: "argument".into(),
            result: "result".into(),
            timing: Timing::new(100, 100),
        }));
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 0).trim_end(), "  > pinned prompt");
        for x in 0..4 {
            assert_eq!(
                terminal.backend().buffer().cell((x, 0)).unwrap().modifier,
                Modifier::empty()
            );
        }
        for x in 4..17 {
            assert_eq!(
                terminal.backend().buffer().cell((x, 0)).unwrap().modifier,
                Modifier::ITALIC
            );
        }
        for x in 17..40 {
            assert_eq!(
                terminal.backend().buffer().cell((x, 0)).unwrap().modifier,
                Modifier::empty()
            );
        }
    }

    #[test]
    fn sticky_prompt_clips_with_a_light_ellipsis() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let response = (0..30)
            .map(|line| format!("response line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.set_chat(vec![
            ChatItem::User("a very long prompt that cannot fit in one row".into()),
            ChatItem::Assistant(response),
        ]);
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).trim_end().ends_with("..."));
        assert_eq!(
            terminal.backend().buffer().cell((37, 0)).unwrap().fg,
            theme.fg_light
        );
    }

    #[test]
    fn visible_or_upcoming_prompt_replaces_the_sticky_prompt() {
        let ranges = vec![
            ItemRange {
                owner: 0,
                start: 0,
                end: 2,
                user_first_line: Some("first".to_owned()),
            },
            ItemRange {
                owner: 2,
                start: 6,
                end: 7,
                user_first_line: Some("second".to_owned()),
            },
        ];
        assert_eq!(sticky_user_line(&ranges, 2), Some("first"));
        assert_eq!(sticky_user_line(&ranges, 5), Some("first"));
        assert_eq!(sticky_user_line(&ranges, 6), None);
        assert_eq!(sticky_user_line(&ranges, 7), Some("second"));
        assert_eq!(sticky_user_line(&ranges, 1), None);
    }

    #[test]
    fn repeated_draws_reuse_the_cached_layout() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Assistant(
            (0..100)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        )]);
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let lines = app.chat_layout.lines.as_ptr();
        let ranges = app.chat_layout.user_prompts.as_ptr();

        app.chat_scroll.scroll_up(1);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(app.chat_layout.lines.as_ptr(), lines);
        assert_eq!(app.chat_layout.user_prompts.as_ptr(), ranges);
    }

    #[test]
    fn appending_items_only_lays_out_the_new_items() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::User("first".into()),
            ChatItem::Assistant("answer".into()),
        ]);
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(app.chat_layout.last_update_item_count, 2);

        app.extend_chat([
            ChatItem::User("second".into()),
            ChatItem::Assistant("next answer".into()),
        ]);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(app.chat_layout.last_update_item_count, 2);
        assert_eq!(app.user_prompt_rows.len(), 2);
        assert_eq!(app.chat.len(), 4);
    }

    #[test]
    #[ignore = "million-word performance smoke test"]
    fn million_word_chat_redraws_from_cache() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::Assistant(
                "one two three four five six seven eight nine ten".into()
            );
            100_000
        ]);
        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        let started = std::time::Instant::now();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        eprintln!("initial million-word layout: {:?}", started.elapsed());

        let started = std::time::Instant::now();
        for _ in 0..100 {
            terminal
                .draw(|frame| draw(frame, &mut app, &theme))
                .unwrap();
        }
        eprintln!("100 cached million-word redraws: {:?}", started.elapsed());

        app.extend_chat([ChatItem::Assistant("one appended item".into())]);
        let started = std::time::Instant::now();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        eprintln!("million-word one-item append: {:?}", started.elapsed());
        assert_eq!(app.chat_layout.last_update_item_count, 1);
    }

    #[test]
    fn chat_scroll_is_clamped_to_available_content() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.chat_scroll.update_metrics(1_000, 6);
        app.chat_scroll.scroll_up(usize::MAX);
        let backend = TestBackend::new(40, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(app.chat_scroll.offset() > 0);
        assert_ne!(app.chat_scroll.offset(), usize::MAX);
        assert_eq!(app.chat_scroll.viewport_height(), 6);
    }

    #[test]
    fn tps_is_compact_and_limited_to_four_significant_figures() {
        assert_eq!(format_tps(42.8), "42.8TPS");
        assert_eq!(format_tps(1_234.56), "1235TPS");
        assert_eq!(format_tps(0.123_456), "0.1235TPS");
        assert_eq!(format_tps(12_345.6), "1.235e4TPS");
        assert_eq!(format_tps(9_999.9), "1e4TPS");
        assert_eq!(format_tps(0.0), "0TPS");
    }

    #[test]
    fn mouse_selection_highlights_only_selected_text_cells() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Assistant("select me".into())]);
        let mut selection = ChatSelection::new(ChatPosition { row: 0, column: 7 });
        selection.update_focus(ChatPosition { row: 0, column: 2 });
        selection.finish();
        app.chat_selection = Some(selection);
        let backend = TestBackend::new(20, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(app.selected_text(), Some("lect "));
        for x in 2..7 {
            let cell = terminal.backend().buffer().cell((x, 0)).unwrap();
            assert_eq!(cell.fg, theme.fg);
            assert_eq!(cell.bg, theme.highlight);
        }
        for x in [1, 7, 15] {
            assert_eq!(
                terminal.backend().buffer().cell((x, 0)).unwrap().bg,
                theme.bg
            );
        }
    }

    #[test]
    fn selection_text_preserves_newlines_between_rows() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Assistant("one\ntwo".into())]);
        let mut selection = ChatSelection::new(ChatPosition { row: 0, column: 1 });
        selection.update_focus(ChatPosition { row: 1, column: 2 });
        selection.finish();
        app.chat_selection = Some(selection);
        let backend = TestBackend::new(20, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(app.selected_text(), Some("ne two\n"));
    }

    #[test]
    fn user_prompt_lines_have_full_width_backgrounds() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::User("hello".into())]);
        let backend = TestBackend::new(20, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        for x in 0..20 {
            assert_eq!(
                terminal.backend().buffer().cell((x, 0)).unwrap().bg,
                theme.user_bg
            );
            assert_eq!(
                terminal.backend().buffer().cell((x, 1)).unwrap().bg,
                theme.bg
            );
        }
        assert!(row(&terminal, 0).starts_with("  hello  "));
        assert_eq!(
            terminal.backend().buffer().cell((0, 0)).unwrap().fg,
            theme.fg
        );
    }

    #[test]
    fn tool_system_and_error_lines_have_full_width_backgrounds() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.show_tool_content = true;
        app.set_chat(vec![
            ChatItem::ToolCall {
                name: "read".into(),
                arguments: "src/main.rs".into(),
                result: "done".into(),
                timing: Timing::new(100, 100),
            },
            ChatItem::System {
                name: "session".into(),
                params: "demo".into(),
                body: "system message".into(),
                timing: Timing::new(100, 100),
            },
            ChatItem::Error {
                source: "test".into(),
                body: "error message".into(),
                timing: Timing::new(100, 100),
            },
        ]);
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).starts_with("read src/main.rs"));
        assert!(row(&terminal, 2).starts_with("session demo"));
        assert!(row(&terminal, 4).starts_with("error test"));
        assert!(row(&terminal, 4).ends_with("0.1s/0.1s"));
        assert_eq!(
            terminal.backend().buffer().cell((39, 4)).unwrap().fg,
            theme.fg_light
        );
        for (name_end, arguments, y) in [(4, 5, 0), (7, 8, 2), (5, 6, 4)] {
            let buffer = terminal.backend().buffer();
            assert!(
                buffer
                    .cell((name_end - 1, y))
                    .unwrap()
                    .modifier
                    .contains(Modifier::BOLD)
            );
            assert!(
                !buffer
                    .cell((arguments, y))
                    .unwrap()
                    .modifier
                    .contains(Modifier::BOLD)
            );
        }
        for (y, background) in [
            (0, theme.tool_bg),
            (1, theme.tool_bg),
            (2, theme.sys_bg),
            (3, theme.sys_bg),
            (4, theme.err_bg),
            (5, theme.err_bg),
            (6, theme.bg),
        ] {
            assert_eq!(
                terminal.backend().buffer().cell((0, y)).unwrap().bg,
                background
            );
            assert_eq!(
                terminal.backend().buffer().cell((39, y)).unwrap().bg,
                background
            );
        }
        assert_eq!(
            terminal.backend().buffer().cell((0, 0)).unwrap().fg,
            theme.fg
        );
        assert_eq!(
            terminal.backend().buffer().cell((0, 2)).unwrap().fg,
            theme.fg
        );
        assert_eq!(
            terminal.backend().buffer().cell((0, 4)).unwrap().fg,
            theme.fg
        );
        for position in [(0, 1), (0, 3), (0, 5)] {
            assert_eq!(
                terminal.backend().buffer().cell(position).unwrap().fg,
                theme.fg_light
            );
        }
    }

    #[test]
    fn tool_and_system_counters_have_right_render_priority() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::ToolCall {
                name: "bash".into(),
                arguments: "x".into(),
                result: "done".into(),
                timing: Timing::new(100, 5_000),
            },
            ChatItem::System {
                name: "session".into(),
                params: "parameters that use space".into(),
                body: "body".into(),
                timing: Timing::new(1_000, 10_000),
            },
        ]);
        let backend = TestBackend::new(20, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).ends_with("0.1s/5.0s"));
        assert!(row(&terminal, 1).ends_with("1.0s/10.0s"));
    }

    #[test]
    fn duration_format_uses_tenths_seconds_minutes_and_hours() {
        assert_eq!(format_duration(std::time::Duration::ZERO), "0.1s");
        assert_eq!(
            format_duration(std::time::Duration::from_millis(1_234)),
            "1.2s"
        );
        assert_eq!(format_duration(std::time::Duration::from_secs(61)), "1m01s");
        assert_eq!(
            format_duration(std::time::Duration::from_secs(3_600)),
            "1h00m"
        );
        assert_eq!(
            format_duration(std::time::Duration::from_secs(7_380)),
            "2h03m"
        );
    }

    #[test]
    fn collapsed_headers_ellipsize_and_expanded_tools_wrap_fully() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            name: "bash".into(),
            arguments: "a command with many arguments".into(),
            result: "expanded result".into(),
            timing: Timing::new(100, 100),
        }]);
        let backend = TestBackend::new(20, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 0).contains("..."));
        assert_eq!(row(&terminal, 1).trim(), "");

        app.show_tool_content = true;
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(!row(&terminal, 0).contains("..."));
        assert!(row(&terminal, 2).contains("with many"));
        assert!(row(&terminal, 4).contains("expanded result"));
    }

    #[test]
    fn ellipses_use_light_foreground_and_preserve_leading_styles() {
        let line = ellipsize_line(
            Line::from(Span::styled("abcdef", Modifier::BOLD)),
            5,
            Color::Red,
        );
        assert_eq!(line.spans[0].content, "ab");
        assert_eq!(line.spans[0].style.add_modifier, Modifier::BOLD);
        assert_eq!(line.spans[1].content, "...");
        assert_eq!(line.spans[1].style.fg, Some(Color::Red));
    }

    #[test]
    fn tool_results_are_collapsed_by_default_and_expand_with_ctrl_o() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            name: "bash".into(),
            arguments: "cargo test".into(),
            result: "all tests passed".into(),
            timing: Timing::new(100, 100),
        }]);
        let backend = TestBackend::new(40, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 0).starts_with("bash cargo test"));
        assert!(!row(&terminal, 1).contains("all tests passed"));

        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        )));
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 1).starts_with("all tests passed"));
        assert_eq!(
            terminal.backend().buffer().cell((0, 1)).unwrap().fg,
            theme.fg_light
        );
    }

    #[test]
    fn expanding_tools_keeps_the_bottom_visible_line_in_place() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let response = (0..30)
            .map(|line| format!("response line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.set_chat(vec![
            ChatItem::User("question".into()),
            ChatItem::ToolCall {
                name: "bash".into(),
                arguments: "cargo test".into(),
                result: "expanded tool result".into(),
                timing: Timing::new(100, 100),
            },
            ChatItem::Assistant(response),
        ]);
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        app.chat_scroll.scroll_up(5);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let bottom_before = row(&terminal, 8);

        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        )));
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 8), bottom_before);
    }

    #[test]
    fn wrapped_background_lines_cover_the_full_width() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::System {
            name: "session".into(),
            params: "wrap-test".into(),
            body: "a system message long enough to wrap more than once".into(),
            timing: Timing::new(100, 100),
        }]);
        let backend = TestBackend::new(10, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        for y in 0..6 {
            for x in 0..10 {
                assert_eq!(
                    terminal.backend().buffer().cell((x, y)).unwrap().bg,
                    theme.sys_bg
                );
            }
        }
    }

    #[test]
    fn assistant_code_fences_render_as_highlighted_code() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Assistant(
            "```rust\nfn main() {}\n```".into(),
        )]);
        let backend = TestBackend::new(30, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).starts_with("```rust"));
        assert!(row(&terminal, 1).starts_with("fn main() {}"));
        assert!(terminal.backend().buffer().cell((2, 0)).unwrap().fg != theme.fg);
    }

    #[test]
    fn user_code_fences_are_highlighted_without_losing_user_styling() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::User(
            "```python\nprint('hello')\n```".into(),
        )]);
        let backend = TestBackend::new(30, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).starts_with("  ```python"));
        assert!(row(&terminal, 1).starts_with("  print('hello')"));
        assert_eq!(
            terminal.backend().buffer().cell((29, 0)).unwrap().bg,
            theme.user_bg
        );
        assert!(terminal.backend().buffer().cell((2, 0)).unwrap().fg != theme.fg);
    }

    #[test]
    fn model_output_has_boundary_spacing_but_thinking_and_text_stay_together() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.show_thinking = true;
        app.set_chat(vec![
            ChatItem::User("question".into()),
            ChatItem::Thinking("reasoning".into()),
            ChatItem::Assistant("answer".into()),
            ChatItem::User("follow up".into()),
        ]);
        let backend = TestBackend::new(30, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).starts_with("  question"));
        assert!(row(&terminal, 1).trim().is_empty());
        assert!(row(&terminal, 2).starts_with("reasoning"));
        assert_eq!(
            terminal.backend().buffer().cell((0, 2)).unwrap().fg,
            theme.fg_light
        );
        assert!(row(&terminal, 3).starts_with("answer"));
        assert!(row(&terminal, 4).trim().is_empty());
        assert!(row(&terminal, 5).starts_with("  follow up"));
    }

    #[test]
    fn hidden_thinking_traces_are_not_rendered() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Thinking("secret reasoning".into())]);
        app.show_thinking = false;
        let backend = TestBackend::new(40, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        for y in 0..4 {
            assert!(!row(&terminal, y).contains("secret reasoning"));
        }
        assert_eq!(app.chat_scroll.offset(), 0);
    }

    #[test]
    fn prompt_caps_at_seven_rows_and_shows_overflow_arrows() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let text = (0..20)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.handle_event(Event::Paste(text));
        for _ in 0..10 {
            app.editor.move_up();
        }
        let backend = TestBackend::new(20, 15);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 8).starts_with("^ "));
        assert!(row(&terminal, 14).starts_with("v "));
        assert!(!terminal.backend().cursor_visible());
    }

    #[test]
    fn tree_view_shows_queries_and_selected_entry() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::User("first prompt".into()),
            ChatItem::Assistant("answer".into()),
            ChatItem::User("second prompt".into()),
        ]);
        app.user_prompt_rows = vec![0, 3];
        app.tree_selection = Some(1);
        let backend = TestBackend::new(50, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).contains("session tree (2 queries)"));
        assert!(row(&terminal, 1).contains("Q1 first prompt"));
        assert!(row(&terminal, 2).contains("Q2 second prompt"));
        assert_eq!(
            terminal.backend().buffer().cell((0, 2)).unwrap().bg,
            theme.cursor
        );
    }

    #[test]
    fn slash_command_menu_appears_and_disappears_with_filter() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/h".into()));
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 8).trim(), "commands");
        let commands_header = terminal.backend().buffer().cell((0, 8)).unwrap();
        assert_eq!(commands_header.fg, theme.fg);
        assert_eq!(commands_header.bg, theme.status_bg);
        assert!(row(&terminal, 9).contains("/help"));
        assert!(row(&terminal, 9).contains("Show keybindings"));
        assert_eq!(
            terminal.backend().buffer().cell((0, 9)).unwrap().bg,
            theme.menu_selection
        );
        assert_eq!(
            terminal.backend().buffer().cell((2, 9)).unwrap().fg,
            theme.menu_command
        );
        assert_eq!(
            terminal.backend().buffer().cell((9, 9)).unwrap().fg,
            theme.fg
        );
        assert_eq!(
            terminal.backend().buffer().cell((2, 11)).unwrap().bg,
            theme.bg
        );
        assert_eq!(
            terminal.backend().buffer().cell((4, 11)).unwrap().bg,
            theme.cursor
        );

        app.handle_event(Event::Paste("x".into()));
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(!row(&terminal, 8).contains("commands"));
    }

    #[test]
    fn at_mention_opens_the_file_menu() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("src")).unwrap();
        std::fs::write(directory.path().join("src/main.rs"), "").unwrap();

        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.completion_root = directory.path().to_owned();
        app.handle_event(Event::Paste("@src/ma".into()));
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 8).trim(), "files");
        assert!(row(&terminal, 9).contains("main.rs"));
        let label = terminal.backend().buffer().cell((2, 9)).unwrap();
        assert_eq!(label.fg, theme.menu_command);
        assert_eq!(label.bg, theme.menu_selection);
    }

    #[test]
    fn command_menu_scrolls_to_keep_selection_visible() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/dummy".into()));
        for _ in 0..5 {
            app.handle_event(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
        }
        let backend = TestBackend::new(40, 14);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 7).contains("/dummy2"));
        assert!(row(&terminal, 11).contains("/dummy6"));
        assert!(!row(&terminal, 7).contains("/dummy1"));
        assert_eq!(
            terminal.backend().buffer().cell((0, 11)).unwrap().bg,
            theme.menu_selection
        );
    }

    #[test]
    fn multiline_prompt_highlights_the_cursor_line() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("first line\nsecond line".into()));
        let backend = TestBackend::new(20, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 6).starts_with("> first"));
        assert!(row(&terminal, 7).starts_with("  second"));
        assert_eq!(
            terminal.backend().buffer().cell((0, 6)).unwrap().bg,
            theme.bg
        );
        for x in 0..2 {
            assert_eq!(
                terminal.backend().buffer().cell((x, 7)).unwrap().bg,
                theme.bg
            );
        }
        for x in 2..13 {
            assert_eq!(
                terminal.backend().buffer().cell((x, 7)).unwrap().bg,
                theme.line_highlight
            );
        }
        for x in [14, 19] {
            assert_eq!(
                terminal.backend().buffer().cell((x, 7)).unwrap().bg,
                theme.bg
            );
        }
    }

    #[test]
    fn prompt_cursor_blinks_while_focused_and_is_solid_when_unfocused() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let backend = TestBackend::new(20, 6);
        let mut terminal = Terminal::new(backend).unwrap();

        app.set_cursor_blink(false);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_ne!(
            terminal.backend().buffer().cell((2, 5)).unwrap().bg,
            theme.cursor
        );

        app.handle_event(Event::FocusLost);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer().cell((2, 5)).unwrap().bg,
            theme.cursor
        );

        app.handle_event(Event::FocusGained);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_ne!(
            terminal.backend().buffer().cell((2, 5)).unwrap().bg,
            theme.cursor
        );

        app.set_cursor_blink(true);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer().cell((2, 5)).unwrap().bg,
            theme.cursor
        );
    }

    #[test]
    fn prompt_expands_when_input_wraps() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )));
        app.handle_event(Event::Paste("abcdefgh".into()));
        let backend = TestBackend::new(10, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 4).starts_with("> "));
        assert!(row(&terminal, 5).starts_with("  h"));
        assert!(!terminal.backend().cursor_visible());
        assert_eq!(
            terminal.backend().buffer().cell((3, 5)).unwrap().bg,
            theme.cursor
        );
    }
}
