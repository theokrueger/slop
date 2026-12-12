use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::chat::ChatItem;
use crate::editor::{CONTINUATION_PREFIX, PROMPT_PREFIX};
use crate::harness::Status;
use crate::theme::Theme;

pub fn draw(frame: &mut Frame<'_>, app: &mut App, theme: &Theme) {
    let area = frame.area();
    if area.is_empty() {
        return;
    }

    frame.render_widget(
        Block::default().style(Style::default().fg(theme.fg).bg(theme.bg)),
        area,
    );
    if area.height == 1 {
        draw_status(frame, area, &app.status, theme);
        return;
    }

    let prompt_width = area
        .width
        .saturating_sub(PROMPT_PREFIX.width() as u16)
        .max(1) as usize;
    let wrapped = app.editor.wrapped(prompt_width);
    let max_prompt_height = area.height.saturating_sub(2).max(1);
    let prompt_height = (wrapped.lines.len() as u16).clamp(1, max_prompt_height);

    let [chat_area, status_area, prompt_area] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(prompt_height),
    ])
    .areas(area);

    draw_chat(frame, chat_area, app, theme);
    draw_status(frame, status_area, &app.status, theme);
    draw_prompt(frame, prompt_area, &wrapped, theme);
}

struct ChatLine<'a> {
    line: Line<'a>,
    background: Option<Color>,
}

fn draw_chat(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    app.chat_view_height = area.height as usize;
    if area.is_empty() {
        app.chat_scroll = 0;
        return;
    }

    let mut lines = Vec::new();
    for item in &app.chat {
        if !app.show_thinking && matches!(item, ChatItem::Thinking(_)) {
            continue;
        }

        let background = match item {
            ChatItem::User(_) => Some(theme.user_bg),
            ChatItem::ToolCall { .. } => Some(theme.tool_bg),
            ChatItem::System(_) => Some(theme.sys_bg),
            ChatItem::Error(_) => Some(theme.err_bg),
            _ => None,
        };
        let mut item_lines = Vec::new();
        match item {
            ChatItem::User(text) => {
                item_lines.push(Line::from(Span::styled(
                    "you",
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                )));
                item_lines.extend(text.split('\n').map(Line::from));
            }
            ChatItem::Assistant(text) => {
                item_lines.push(Line::from(Span::styled(
                    "qw",
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                )));
                item_lines.extend(text.split('\n').map(Line::from));
            }
            ChatItem::Thinking(text) => {
                item_lines.push(Line::from(Span::styled(
                    "thinking",
                    Style::default()
                        .fg(theme.fg)
                        .add_modifier(Modifier::DIM | Modifier::ITALIC),
                )));
                item_lines.extend(text.split('\n').map(|text| {
                    Line::from(Span::styled(
                        text,
                        Style::default().add_modifier(Modifier::DIM | Modifier::ITALIC),
                    ))
                }));
            }
            ChatItem::System(text) => {
                item_lines.push(Line::from(Span::styled(
                    "system",
                    Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
                )));
                item_lines.extend(
                    text.split('\n')
                        .map(|text| Line::from(Span::styled(text, Style::default().fg(theme.fg)))),
                );
            }
            ChatItem::Error(text) => {
                item_lines.push(Line::from(Span::styled(
                    "error",
                    Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
                )));
                item_lines.extend(
                    text.split('\n')
                        .map(|text| Line::from(Span::styled(text, Style::default().fg(theme.fg)))),
                );
            }
            ChatItem::ToolCall {
                name,
                arguments,
                result,
            } => {
                item_lines.push(Line::from(vec![
                    Span::styled("● ", Style::default().fg(theme.fg)),
                    Span::styled(
                        name.as_str(),
                        Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(" "),
                    Span::styled(arguments.as_str(), Style::default().fg(theme.fg)),
                ]));
                item_lines.push(Line::from(Span::styled(
                    format!("  {result}"),
                    Style::default().fg(theme.fg).add_modifier(Modifier::DIM),
                )));
            }
        }
        lines.extend(
            item_lines
                .into_iter()
                .map(|line| ChatLine { line, background }),
        );
        lines.push(ChatLine {
            line: Line::default(),
            background,
        });
    }

    // Wrap each logical line separately so its background can cover the whole
    // terminal row, including cells after the text and every continuation row.
    let mut wrapped = Vec::new();
    let mut total_height = 0_usize;
    for item in lines {
        let style = Style::default()
            .fg(theme.fg)
            .bg(item.background.unwrap_or(theme.bg));
        let paragraph = Paragraph::new(item.line)
            .style(style)
            .wrap(Wrap { trim: false });
        let height = paragraph.line_count(area.width).max(1);
        total_height = total_height.saturating_add(height);
        wrapped.push((paragraph, height, item.background));
    }

    let max_scroll = total_height.saturating_sub(area.height as usize);
    app.chat_scroll = app.chat_scroll.min(max_scroll);
    let visible_start = max_scroll - app.chat_scroll;
    let visible_end = visible_start + area.height as usize;
    let mut line_start = 0_usize;

    for (paragraph, height, background) in wrapped {
        let line_end = line_start + height;
        if line_end <= visible_start {
            line_start = line_end;
            continue;
        }
        if line_start >= visible_end {
            break;
        }

        let top = line_start.max(visible_start);
        let bottom = line_end.min(visible_end);
        let target = Rect {
            x: area.x,
            y: area.y + (top - visible_start) as u16,
            width: area.width,
            height: (bottom - top) as u16,
        };
        if let Some(background) = background {
            frame.render_widget(
                Block::default().style(Style::default().fg(theme.fg).bg(background)),
                target,
            );
        }
        let skip = (top - line_start).min(u16::MAX as usize) as u16;
        frame.render_widget(paragraph.scroll((skip, 0)), target);
        line_start = line_end;
    }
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
        trim_decimal_zeros(&format!("{value:.decimal_places$}"))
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

    let normal = Style::default().fg(theme.highlight).bg(theme.accent);
    let directory_style = Style::default()
        .fg(theme.accent)
        .bg(theme.highlight)
        .add_modifier(Modifier::BOLD);
    frame.render_widget(Block::default().style(normal), area);

    let speed = format!("{} ", format_tps(status.tokens_per_second));
    let directory = format!(" {} ", status.directory);
    let usage = format!(
        " {}%/{}  ${:.3}",
        status.context_percent(),
        status.formatted_context_limit(),
        status.cost_usd
    );
    let left_width = speed.width() + directory.width() + usage.width();
    let left = Paragraph::new(Line::from(vec![
        Span::styled(speed, normal),
        Span::styled(directory, directory_style),
        Span::styled(usage, normal),
    ]))
    .style(normal);

    // Give the left side every cell it needs. Model information is rendered
    // only from the remaining width, so it can never push usage off screen.
    if left_width >= area.width as usize {
        frame.render_widget(left, area);
        return;
    }

    let [left_area, right_area] =
        Layout::horizontal([Constraint::Length(left_width as u16), Constraint::Min(0)]).areas(area);
    frame.render_widget(left, left_area);

    let right = format!(" {} · {}", status.model, status.thinking_level);
    frame.render_widget(
        Paragraph::new(right)
            .style(normal)
            .alignment(Alignment::Right),
        right_area,
    );
}

fn draw_prompt(
    frame: &mut Frame<'_>,
    area: Rect,
    wrapped: &crate::editor::WrappedText,
    theme: &Theme,
) {
    if area.is_empty() {
        return;
    }

    let height = area.height as usize;
    let first_row = wrapped
        .cursor_row
        .saturating_sub(height.saturating_sub(1))
        .min(wrapped.lines.len().saturating_sub(height));
    let lines = wrapped
        .lines
        .iter()
        .enumerate()
        .skip(first_row)
        .take(height)
        .map(|(index, text)| {
            let (prefix, style) = if index == 0 {
                (PROMPT_PREFIX, Style::default().fg(theme.accent))
            } else {
                (
                    CONTINUATION_PREFIX,
                    Style::default().fg(theme.fg).add_modifier(Modifier::DIM),
                )
            };
            Line::from(vec![
                Span::styled(prefix, style),
                Span::styled(text.as_str(), Style::default().fg(theme.fg)),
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
    frame.set_cursor_position(Position::new(cursor_x, cursor_y));
}

#[cfg(test)]
mod tests {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::config::Config;

    fn row(terminal: &Terminal<TestBackend>, y: u16) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer.cell((x, y)).unwrap().symbol())
            .collect()
    }

    #[test]
    fn status_prioritizes_left_side_on_narrow_screens() {
        let theme = Theme::from(&Config::default().theme);
        let mut app = App::new("qw".into());
        let backend = TestBackend::new(32, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let status = row(&terminal, 4);
        assert!(status.starts_with("42.8TPS "));
        assert!(status.contains("qw"));
        assert!(!status.contains("claude"));
        let status_cell = terminal.backend().buffer().cell((0, 4)).unwrap();
        assert_eq!(status_cell.fg, theme.highlight);
        assert_eq!(status_cell.bg, theme.accent);
        let directory_cell = terminal.backend().buffer().cell((8, 4)).unwrap();
        assert_eq!(directory_cell.fg, theme.accent);
        assert_eq!(directory_cell.bg, theme.highlight);
    }

    #[test]
    fn chat_scroll_is_clamped_to_available_content() {
        let theme = Theme::from(&Config::default().theme);
        let mut app = App::new("qw".into());
        app.chat_scroll = usize::MAX;
        let backend = TestBackend::new(40, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(app.chat_scroll > 0);
        assert_ne!(app.chat_scroll, usize::MAX);
        assert_eq!(app.chat_view_height, 6);
    }

    #[test]
    fn tps_is_compact_and_limited_to_four_significant_figures() {
        assert_eq!(format_tps(42.8), "42.8TPS");
        assert_eq!(format_tps(1_234.56), "1235TPS");
        assert_eq!(format_tps(0.123_456), "0.1235TPS");
        assert_eq!(format_tps(12_345.6), "1.235e4TPS");
        assert_eq!(format_tps(0.0), "0TPS");
    }

    #[test]
    fn user_prompt_lines_have_full_width_backgrounds() {
        let theme = Theme::from(&Config::default().theme);
        let mut app = App::new("qw".into());
        app.chat = vec![ChatItem::User("hello".into())];
        let backend = TestBackend::new(20, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        for y in 0..3 {
            for x in 0..20 {
                assert_eq!(
                    terminal.backend().buffer().cell((x, y)).unwrap().bg,
                    theme.user_bg
                );
            }
        }
        assert_eq!(
            terminal.backend().buffer().cell((0, 1)).unwrap().fg,
            theme.fg
        );
    }

    #[test]
    fn tool_system_and_error_lines_have_full_width_backgrounds() {
        let theme = Theme::from(&Config::default().theme);
        let mut app = App::new("qw".into());
        app.chat = vec![
            ChatItem::ToolCall {
                name: "read".into(),
                arguments: "src/main.rs".into(),
                result: "done".into(),
            },
            ChatItem::System("system message".into()),
            ChatItem::Error("error message".into()),
        ];
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        for (y, background) in [
            (0, theme.tool_bg),
            (1, theme.tool_bg),
            (2, theme.tool_bg),
            (3, theme.sys_bg),
            (4, theme.sys_bg),
            (5, theme.sys_bg),
            (6, theme.err_bg),
            (7, theme.err_bg),
            (8, theme.err_bg),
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
            terminal.backend().buffer().cell((2, 0)).unwrap().fg,
            theme.fg
        );
        assert_eq!(
            terminal.backend().buffer().cell((0, 3)).unwrap().fg,
            theme.fg
        );
        assert_eq!(
            terminal.backend().buffer().cell((0, 6)).unwrap().fg,
            theme.fg
        );
    }

    #[test]
    fn wrapped_background_lines_cover_the_full_width() {
        let theme = Theme::from(&Config::default().theme);
        let mut app = App::new("qw".into());
        app.chat = vec![ChatItem::System(
            "a system message long enough to wrap more than once".into(),
        )];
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
    fn hidden_thinking_traces_are_not_rendered() {
        let theme = Theme::from(&Config::default().theme);
        let mut app = App::new("qw".into());
        app.chat = vec![ChatItem::Thinking("secret reasoning".into())];
        app.show_thinking = false;
        let backend = TestBackend::new(40, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        for y in 0..4 {
            assert!(!row(&terminal, y).contains("secret reasoning"));
        }
        assert_eq!(app.chat_scroll, 0);
    }

    #[test]
    fn prompt_expands_when_input_wraps() {
        let theme = Theme::from(&Config::default().theme);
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
        assert_eq!(terminal.backend().cursor_position(), Position::new(3, 5));
    }
}
