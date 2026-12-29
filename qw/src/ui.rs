use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Widget, Wrap};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::app::{App, BranchView, McpAddField, McpView, ProviderView, SessionView};
use crate::chat::{ChatItem, ChatLog, ChatPosition, ChatSelection};
use crate::editor::{CONTINUATION_PREFIX, PROMPT_PREFIX};
use crate::harness::{SPINNER_FRAMES, SessionState, Status};
use crate::highlight::LinkSpan;
use crate::mcp::StatusState;
use crate::menu::Menu;
use crate::theme::Theme;
use crate::tree::{FlatTreeEntry, TreeEntryKind, TreeView};

const MAX_PROMPT_HEIGHT: u16 = 7;
/// Height of the metrics row. The counters row stacked under it is the same
/// height, and both sit above the prompt.
const STATUS_HEIGHT: u16 = 1;
const MAX_QUEUE_LINES: u16 = 3;
const MAX_MENU_VISIBLE_ITEMS: usize = 10;

// Leave room for a wide grapheme even on extremely narrow terminals.
fn prompt_inset(width: u16) -> u16 {
    let inset = PROMPT_PREFIX.width() as u16;
    if width >= inset + 2 { inset } else { 0 }
}

pub fn draw(frame: &mut Frame<'_>, app: &mut App, theme: &Theme) {
    app.sync_menu();
    let area = frame.area();
    if area.is_empty() {
        return;
    }

    // Modal screens render over the chat area so both status rows and the
    // prompt stay visible for context.
    let modal = app.modal_open();

    frame.render_widget(
        Block::default().style(Style::default().fg(theme.fg).bg(theme.bg)),
        area,
    );
    if area.height == 1 {
        app.chat_area = Rect::ZERO;
        app.chat_visible_start = 0;
        draw_status(
            frame,
            area,
            Rect::ZERO,
            &app.status,
            app.spinner_frame(),
            theme,
        );
        return;
    }

    let prompt_width = area.width.saturating_sub(prompt_inset(area.width)).max(1) as usize;
    let wrapped = app.editor.wrapped(prompt_width);
    // Drop the counters row when the terminal is too short to keep the menu
    // header, the metrics row and the prompt visible at once.
    let counters_height = if area.height >= 4 { 1 } else { 0 };
    let menu = if modal { None } else { app.menu() };
    // Metrics and prompt always get a row. Reserve a chat row when there is
    // room for it alongside a menu header and at least one result.
    let extra = area.height - STATUS_HEIGHT - counters_height - 1;
    let menu_budget = if extra > 2 { extra - 1 } else { extra };
    let no_matches = !modal && menu.is_none() && app.picker_open();
    let menu_height = menu.map_or(u16::from(no_matches).min(menu_budget), |menu| {
        ((menu.items.len().min(MAX_MENU_VISIBLE_ITEMS) + 1) as u16).min(menu_budget)
    });
    let chat_and_queue = extra.saturating_sub(menu_height + 1);
    let queue_height = app
        .queued_message_count()
        .min(MAX_QUEUE_LINES.min(chat_and_queue) as usize) as u16;
    let max_prompt_height = (1 + chat_and_queue - queue_height).min(MAX_PROMPT_HEIGHT);
    let prompt_height = wrapped.lines.len().clamp(1, max_prompt_height as usize) as u16;

    let mut constraints = vec![Constraint::Min(0)];
    if menu_height > 0 {
        constraints.push(Constraint::Length(menu_height));
    }
    if queue_height > 0 {
        constraints.push(Constraint::Length(queue_height));
    }
    constraints.push(Constraint::Length(STATUS_HEIGHT));
    if counters_height > 0 {
        constraints.push(Constraint::Length(counters_height));
    }
    constraints.push(Constraint::Length(prompt_height));
    let areas = Layout::vertical(constraints).split(area);
    let chat_area = areas[0];
    let mut next = 1;
    let menu_area = (menu_height > 0).then(|| {
        let area = areas[next];
        next += 1;
        area
    });
    let queue_area = (queue_height > 0).then(|| {
        let area = areas[next];
        next += 1;
        area
    });
    let status_area = areas[next];
    next += 1;
    let counters_area = if counters_height > 0 {
        let area = areas[next];
        next += 1;
        area
    } else {
        Rect::ZERO
    };
    let prompt_area = areas[next];

    if modal {
        app.chat_area = Rect::ZERO;
    }
    if modal && !chat_area.is_empty() {
        if let Some(view) = &mut app.tree_view {
            draw_tree(frame, chat_area, view, theme);
        } else if let Some(view) = &app.provider_view {
            draw_providers(frame, chat_area, view, theme);
        } else if let Some(view) = &mut app.mcp_view {
            draw_mcp(frame, chat_area, view, theme);
        } else if let Some(view) = &app.session_view {
            draw_sessions(frame, chat_area, view, app.session.file(), theme);
        } else if let Some(view) = &app.branch_view {
            draw_branches(frame, chat_area, view, theme);
        }
    } else if !modal {
        draw_chat(frame, chat_area, app, theme);
    }
    if let Some(menu_area) = menu_area {
        if let Some(menu) = app.menu() {
            draw_menu(frame, menu_area, menu, theme);
        } else {
            let label = if app.model_picker_open {
                "No matching models"
            } else {
                "No matching commands"
            };
            frame.render_widget(
                Paragraph::new(format!("{label} | esc cancel"))
                    .style(Style::default().fg(theme.fg_light).bg(theme.bg)),
                menu_area,
            );
        }
    }
    if let Some(queue_area) = queue_area {
        draw_queued(frame, queue_area, &app.queued_messages(), theme);
    }
    draw_status(
        frame,
        status_area,
        counters_area,
        &app.status,
        app.spinner_frame(),
        theme,
    );
    if !modal && !chat_area.is_empty() {
        // The indicator hugs the status rows in the same place whether or not
        // something is queued, so it draws over the queued messages.
        draw_query_indicator(frame, queue_area.unwrap_or(chat_area), app, theme);
    }
    draw_prompt(
        frame,
        prompt_area,
        &wrapped,
        theme,
        app.cursor_visible() && !modal,
    );
}

fn draw_sessions(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &SessionView,
    current: Option<&std::path::Path>,
    theme: &Theme,
) {
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    frame.render_widget(Block::default().style(normal), area);
    let scope = if view.all { "all" } else { "current folder" };
    frame.render_widget(
        Paragraph::new(format!("resume session ({scope})")).style(
            Style::default()
                .fg(theme.accent)
                .bg(theme.bg)
                .add_modifier(Modifier::BOLD),
        ),
        Rect { height: 1, ..area },
    );
    if area.height < 2 {
        return;
    }
    let help = if view.pending_delete.is_some() {
        "y delete permanently | esc cancel"
    } else if view.input.is_some() {
        "enter save | esc cancel"
    } else {
        "up/down move | enter resume/restore | e rename | d archive/delete | a archived | tab all/current | n new | r reload | esc close"
    };
    frame.render_widget(
        Paragraph::new(help).style(Style::default().fg(theme.fg_light).bg(theme.bg)),
        Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1,
            ..area
        },
    );

    let height = area.height.saturating_sub(3) as usize;
    if height > 0 {
        if view.sessions.is_empty() {
            frame.render_widget(
                Paragraph::new("no sessions").style(normal),
                Rect {
                    y: area.y + 1,
                    height: 1,
                    ..area
                },
            );
        } else {
            let selected = view.selected.min(view.sessions.len() - 1);
            let start = selected
                .saturating_sub(height.saturating_sub(1))
                .min(view.sessions.len().saturating_sub(height));
            for (index, info) in view.sessions.iter().enumerate().skip(start).take(height) {
                let background = if index == selected {
                    theme.menu_selection
                } else {
                    theme.bg
                };
                let style = Style::default().fg(theme.fg).bg(background);
                let name_style = Style::default().fg(theme.menu_command).bg(background);
                let marker = if info.archived {
                    "A "
                } else if Some(info.path.as_path()) == current {
                    "* "
                } else {
                    "- "
                };
                let label = info
                    .name
                    .as_deref()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or(&info.first_message);
                let details = format!(
                    "  {}{} | {} msgs | {}",
                    if info.archived { "archived | " } else { "" },
                    cache_age(info.modified),
                    info.message_count,
                    info.cwd
                );
                frame.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled(marker, style),
                        Span::styled(label.to_owned(), name_style),
                        Span::styled(details, style),
                    ]))
                    .style(style)
                    .wrap(Wrap { trim: false }),
                    Rect {
                        y: area.y + 1 + (index - start) as u16,
                        height: 1,
                        ..area
                    },
                );
            }
        }
    }

    if area.height >= 3 {
        let status_row = area.y + area.height.saturating_sub(2);
        if let Some(input) = &view.input {
            draw_modal_input(
                frame,
                Rect {
                    y: status_row,
                    height: 1,
                    ..area
                },
                "name: ",
                input,
                Style::default().fg(theme.accent).bg(theme.bg),
                theme,
            );
        } else if let Some(message) = &view.message {
            frame.render_widget(
                Paragraph::new(message.clone())
                    .style(Style::default().fg(theme.fg_light).bg(theme.bg)),
                Rect {
                    y: status_row,
                    height: 1,
                    ..area
                },
            );
        }
    }
}

fn draw_branches(frame: &mut Frame<'_>, area: Rect, view: &BranchView, theme: &Theme) {
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    frame.render_widget(Block::default().style(normal), area);
    let title = "branch at prompt";
    frame.render_widget(
        Paragraph::new(title).style(
            Style::default()
                .fg(theme.accent)
                .bg(theme.bg)
                .add_modifier(Modifier::BOLD),
        ),
        Rect { height: 1, ..area },
    );
    if area.height < 2 {
        return;
    }
    let action = "branch";
    frame.render_widget(
        Paragraph::new(format!("up/down move | enter {action} | esc close"))
            .style(Style::default().fg(theme.fg_light).bg(theme.bg)),
        Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1,
            ..area
        },
    );
    let height = area.height.saturating_sub(3) as usize;
    if height > 0 {
        if view.points.is_empty() {
            frame.render_widget(
                Paragraph::new("no user prompts").style(normal),
                Rect {
                    y: area.y + 1,
                    height: 1,
                    ..area
                },
            );
        } else {
            let selected = view.selected.min(view.points.len() - 1);
            let start = selected
                .saturating_sub(height.saturating_sub(1))
                .min(view.points.len().saturating_sub(height));
            for (index, point) in view.points.iter().enumerate().skip(start).take(height) {
                let background = if index == selected {
                    theme.menu_selection
                } else {
                    theme.bg
                };
                let style = Style::default().fg(theme.fg).bg(background);
                let text_style = Style::default().fg(theme.menu_command).bg(background);
                frame.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled(if index == selected { "> " } else { "  " }, style),
                        Span::styled(point.text.clone(), text_style),
                        Span::styled(format!("  {}", cache_age(point.timestamp)), style),
                    ]))
                    .style(style)
                    .wrap(Wrap { trim: false }),
                    Rect {
                        y: area.y + 1 + (index - start) as u16,
                        height: 1,
                        ..area
                    },
                );
            }
        }
    }
    if area.height >= 3
        && let Some(message) = &view.message
    {
        frame.render_widget(
            Paragraph::new(message.clone()).style(Style::default().fg(theme.fg_light).bg(theme.bg)),
            Rect {
                y: area.y + area.height.saturating_sub(2),
                height: 1,
                ..area
            },
        );
    }
}

fn draw_providers(frame: &mut Frame<'_>, area: Rect, view: &ProviderView, theme: &Theme) {
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    frame.render_widget(Block::default().style(normal), area);
    frame.render_widget(
        Paragraph::new(format!("providers ({})", view.statuses.len())).style(
            Style::default()
                .fg(theme.accent)
                .bg(theme.bg)
                .add_modifier(Modifier::BOLD),
        ),
        Rect { height: 1, ..area },
    );
    if area.height < 2 {
        return;
    }

    let help = if view.input.is_some() {
        "enter save | esc cancel"
    } else {
        "enter login | h hide/show | l logout | r refresh | esc close"
    };
    frame.render_widget(
        Paragraph::new(help).style(Style::default().fg(theme.fg_light).bg(theme.bg)),
        Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1,
            ..area
        },
    );

    let height = area.height.saturating_sub(3) as usize;
    if height > 0 {
        if view.input.is_some()
            && let Some(message) = &view.message
        {
            // Login guidance and URL validation errors must remain visible
            // while the input occupies the status row.
            frame.render_widget(
                Paragraph::new(message.as_str())
                    .style(normal)
                    .wrap(Wrap { trim: false }),
                Rect {
                    y: area.y + 1,
                    height: height as u16,
                    ..area
                },
            );
        } else if view.statuses.is_empty() {
            frame.render_widget(
                Paragraph::new("no providers").style(normal),
                Rect {
                    y: area.y + 1,
                    height: 1,
                    ..area
                },
            );
        } else {
            let selected = view.selected.min(view.statuses.len() - 1);
            let start = selected
                .saturating_sub(height.saturating_sub(1))
                .min(view.statuses.len().saturating_sub(height));
            for (index, status) in view.statuses.iter().enumerate().skip(start).take(height) {
                let background = if index == selected {
                    theme.menu_selection
                } else {
                    theme.bg
                };
                let style = Style::default().fg(theme.fg).bg(background);
                let name_style = Style::default().fg(theme.menu_command).bg(background);
                let marker = if status.logged_in { "* " } else { "- " };
                let login = if status.logged_in {
                    "logged in".to_owned()
                } else if let Some(env) = &status.env_source {
                    format!("not logged in | {env} set")
                } else {
                    "not logged in".to_owned()
                };
                let visibility = if status.models_hidden {
                    "hidden"
                } else {
                    "shown"
                };
                let cache = status.fetched_at.map_or_else(
                    || " | never refreshed".to_owned(),
                    |fetched| format!(" | cached {}", cache_age(fetched)),
                );
                frame.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled(marker, style),
                        Span::styled(status.name.clone(), name_style),
                        Span::styled(
                            format!(
                                "  {login} | {} models | {visibility}{cache}",
                                status.model_count
                            ),
                            style,
                        ),
                    ]))
                    .style(style)
                    .wrap(Wrap { trim: false }),
                    Rect {
                        y: area.y + 1 + (index - start) as u16,
                        height: 1,
                        ..area
                    },
                );
            }
        }
    }

    if area.height < 3 {
        return;
    }
    let status_row = area.y + area.height.saturating_sub(2);
    if let Some(input) = &view.input {
        let value = if view.entering_base_url {
            input.clone()
        } else {
            "*".repeat(input.chars().count())
        };
        let label = if view.entering_base_url {
            "gateway URL"
        } else if view.oauth_verifier.is_some() {
            "callback URL"
        } else {
            "api key"
        };
        draw_modal_input(
            frame,
            Rect {
                y: status_row,
                height: 1,
                ..area
            },
            &format!("{label}: "),
            &value,
            Style::default().fg(theme.accent).bg(theme.bg),
            theme,
        );
    } else if let Some(message) = &view.message {
        frame.render_widget(
            Paragraph::new(message.clone()).style(Style::default().fg(theme.fg_light).bg(theme.bg)),
            Rect {
                y: status_row,
                height: 1,
                ..area
            },
        );
    }
}

fn draw_mcp(frame: &mut Frame<'_>, area: Rect, view: &mut McpView, theme: &Theme) {
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    frame.render_widget(Block::default().style(normal), area);
    if area.height < 2 {
        return;
    }
    if view.tool_edit.is_some() {
        draw_mcp_tool_edit(frame, area, view, theme);
        return;
    }
    if view.add.is_some() {
        draw_mcp_add(frame, area, view, theme);
        return;
    }
    if view.login.is_some() {
        draw_mcp_login(frame, area, view, theme);
        return;
    }
    if let Some(selection) = view.tool_selection {
        draw_mcp_tools(frame, area, view, theme, selection);
    } else if view.detail {
        let selected_name = view
            .selected()
            .map(|status| status.name.clone())
            .unwrap_or_default();
        draw_mcp_detail(frame, area, view, theme, &selected_name);
    } else {
        draw_mcp_list(frame, area, view, theme);
    }
}

fn draw_mcp_list(frame: &mut Frame<'_>, area: Rect, view: &McpView, theme: &Theme) {
    let errors = view.snapshot.errors.len();
    let title = if errors > 0 {
        format!(
            "mcp ({}, {errors} config error{})",
            view.snapshot.servers.len(),
            if errors == 1 { "" } else { "s" }
        )
    } else {
        format!("mcp ({})", view.snapshot.servers.len())
    };
    frame.render_widget(
        Paragraph::new(title).style(
            Style::default()
                .fg(theme.accent)
                .bg(theme.bg)
                .add_modifier(Modifier::BOLD),
        ),
        Rect { height: 1, ..area },
    );
    frame.render_widget(
        Paragraph::new("enter details | a add | l login | L logout | e enable | x server exposure | r reconnect | R reload | esc close")
            .style(Style::default().fg(theme.fg_light).bg(theme.bg)),
        Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1,
            ..area
        },
    );

    let height = area.height.saturating_sub(3) as usize;
    if height > 0 {
        if view.snapshot.servers.is_empty() {
            frame.render_widget(
                Paragraph::new("no MCP servers configured")
                    .style(Style::default().fg(theme.fg_light).bg(theme.bg)),
                Rect {
                    y: area.y + 1,
                    height: 1,
                    ..area
                },
            );
        } else {
            let selected = view.selected.min(view.snapshot.servers.len() - 1);
            let start = selected
                .saturating_sub(height.saturating_sub(1))
                .min(view.snapshot.servers.len().saturating_sub(height));
            for (index, status) in view
                .snapshot
                .servers
                .iter()
                .enumerate()
                .skip(start)
                .take(height)
            {
                let background = if index == selected {
                    theme.menu_selection
                } else {
                    theme.bg
                };
                let style = Style::default().fg(theme.fg).bg(background);
                let name_style = Style::default().fg(theme.menu_command).bg(background);
                let marker = match &status.state {
                    StatusState::Connected => "* ",
                    StatusState::NeedsAuth(_) | StatusState::Failed(_) => "! ",
                    StatusState::Connecting => "~ ",
                    StatusState::Disabled => "- ",
                    StatusState::Disconnected => "? ",
                };
                let state = status.state.description();
                let tools = if matches!(status.state, StatusState::Connected) {
                    format!(
                        " | {} tool{}",
                        status.tools.len(),
                        if status.tools.len() == 1 { "" } else { "s" }
                    )
                } else {
                    String::new()
                };
                let source = status.source_path.display().to_string();
                frame.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled(marker, style),
                        Span::styled(status.name.clone(), name_style),
                        Span::styled(
                            format!("  {state}{tools} | {} | {source}", status.exposure.as_str()),
                            style,
                        ),
                    ]))
                    .style(style)
                    .wrap(Wrap { trim: false }),
                    Rect {
                        y: area.y + 1 + (index - start) as u16,
                        height: 1,
                        ..area
                    },
                );
            }
        }
    }

    if area.height >= 3 {
        let status_row = area.y + area.height.saturating_sub(2);
        if let Some(message) = &view.message {
            frame.render_widget(
                Paragraph::new(message.clone())
                    .style(Style::default().fg(theme.fg_light).bg(theme.bg)),
                Rect {
                    y: status_row,
                    height: 1,
                    ..area
                },
            );
        } else if let Some(error) = view.snapshot.errors.first() {
            frame.render_widget(
                Paragraph::new(format!("config: {error}"))
                    .style(Style::default().fg(theme.fg_light).bg(theme.bg)),
                Rect {
                    y: status_row,
                    height: 1,
                    ..area
                },
            );
        }
    }
}

fn draw_mcp_add(frame: &mut Frame<'_>, area: Rect, view: &McpView, theme: &Theme) {
    let muted = Style::default().fg(theme.fg_light).bg(theme.bg);
    let accent = Style::default().fg(theme.accent).bg(theme.bg);
    let Some(form) = view.add.as_ref() else {
        return;
    };
    frame.render_widget(
        Paragraph::new("mcp / add server").style(accent.add_modifier(Modifier::BOLD)),
        Rect { height: 1, ..area },
    );
    frame.render_widget(
        Paragraph::new("up/down move | left/right toggle | enter save | esc cancel").style(muted),
        Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1,
            ..area
        },
    );
    let fields = form.fields();
    let body_height = area.height.saturating_sub(3) as usize;
    if body_height > 0 {
        let start = if form.field >= body_height {
            (form.field + 1 - body_height).min(fields.len().saturating_sub(body_height))
        } else {
            0
        };
        for (index, field) in fields.iter().enumerate().skip(start).take(body_height) {
            let selected = index == form.field;
            let background = if selected {
                theme.menu_selection
            } else {
                theme.bg
            };
            let style = Style::default().fg(theme.fg).bg(background);
            let label_style = Style::default().fg(theme.accent).bg(background);
            let value = form.value(*field);
            let row = area.y + 1 + (index - start) as u16;
            if selected && !field.is_toggle() {
                draw_modal_input(
                    frame,
                    Rect {
                        y: row,
                        height: 1,
                        ..area
                    },
                    &format!("> {:<12}", field.label()),
                    value,
                    style,
                    theme,
                );
                continue;
            }
            let placeholder = match field {
                McpAddField::Name | McpAddField::Command | McpAddField::Url => "required",
                McpAddField::Args => "e.g. -y server",
                McpAddField::Env => "KEY=VALUE, ...",
                McpAddField::Headers => "Name=Value, ...",
                McpAddField::Cwd | McpAddField::Description => "optional",
                McpAddField::Transport | McpAddField::Scope => "",
            };
            let mut spans = vec![
                Span::styled(if selected { "> " } else { "  " }, style),
                Span::styled(format!("{:<12}", field.label()), label_style),
            ];
            if value.is_empty() && !selected && !placeholder.is_empty() {
                spans.push(Span::styled(
                    placeholder.to_owned(),
                    Style::default().fg(theme.fg_light).bg(background),
                ));
            } else {
                spans.push(Span::styled(value.to_owned(), style));
            }
            frame.render_widget(
                Paragraph::new(Line::from(spans)).style(style),
                Rect {
                    y: row,
                    height: 1,
                    ..area
                },
            );
        }
    }
    if area.height >= 3 {
        let status_row = area.y + area.height.saturating_sub(2);
        if let Some(error) = &form.error {
            frame.render_widget(
                Paragraph::new(format!("error: {error}"))
                    .style(Style::default().fg(theme.fg).bg(theme.err_bg)),
                Rect {
                    y: status_row,
                    height: 1,
                    ..area
                },
            );
        }
    }
}

fn draw_mcp_tool_edit(frame: &mut Frame<'_>, area: Rect, view: &McpView, theme: &Theme) {
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    let muted = Style::default().fg(theme.fg_light).bg(theme.bg);
    let accent = Style::default().fg(theme.accent).bg(theme.bg);
    let Some(edit) = view.tool_edit.as_ref() else {
        return;
    };
    frame.render_widget(
        Paragraph::new(format!("mcp / {} / {} / edit", edit.server, edit.tool))
            .style(accent.add_modifier(Modifier::BOLD)),
        Rect { height: 1, ..area },
    );
    frame.render_widget(
        Paragraph::new("up/down | left/right toggle | enter save | esc cancel | ctrl+u")
            .style(muted),
        Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1,
            ..area
        },
    );
    let fields = [
        ("name", edit.name.as_str(), None),
        ("description", edit.description.as_str(), None),
        (
            "mcp__ prefix",
            "",
            Some(if edit.mcp_prefix { "on" } else { "off" }),
        ),
        (
            "provider__ prefix",
            "",
            Some(if edit.provider_prefix { "on" } else { "off" }),
        ),
    ];
    let body_height = area.height.saturating_sub(3) as usize;
    if body_height > 0 {
        for (index, (label, value, toggle)) in fields.iter().enumerate().take(body_height) {
            let row = area.y + 1 + index as u16;
            let selected = index == edit.field;
            let background = if selected {
                theme.menu_selection
            } else {
                theme.bg
            };
            let style = normal.bg(background);
            let label = format!("{} {:<18}", if selected { ">" } else { " " }, label);
            if selected && toggle.is_none() {
                draw_modal_input(
                    frame,
                    Rect {
                        y: row,
                        height: 1,
                        ..area
                    },
                    &label,
                    value,
                    style,
                    theme,
                );
            } else {
                let value = toggle.unwrap_or(value);
                frame.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled(label, Style::default().fg(theme.accent).bg(background)),
                        Span::styled(
                            value.to_owned(),
                            style.add_modifier(if selected {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                        ),
                    ]))
                    .style(style),
                    Rect {
                        y: row,
                        height: 1,
                        ..area
                    },
                );
            }
        }
    }
    if area.height >= 3
        && let Some(error) = &edit.error
    {
        frame.render_widget(
            Paragraph::new(format!("error: {error}"))
                .style(Style::default().fg(theme.fg).bg(theme.err_bg)),
            Rect {
                y: area.y + area.height.saturating_sub(2),
                height: 1,
                ..area
            },
        );
    }
}

fn draw_mcp_login(frame: &mut Frame<'_>, area: Rect, view: &McpView, theme: &Theme) {
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    let muted = Style::default().fg(theme.fg_light).bg(theme.bg);
    let accent = Style::default().fg(theme.accent).bg(theme.bg);
    let Some(login) = view.login.as_ref() else {
        return;
    };
    frame.render_widget(
        Paragraph::new(format!("mcp / {} — sign in", login.server))
            .style(accent.add_modifier(Modifier::BOLD)),
        Rect { height: 1, ..area },
    );
    frame.render_widget(
        Paragraph::new("enter submit redirect URL | esc cancel").style(muted),
        Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1,
            ..area
        },
    );
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(url) = &login.url {
        lines.push(Line::from(Span::styled(
            "Approve access in your browser. If it did not open, visit:",
            muted,
        )));
        let width = area.width.saturating_sub(2).max(1) as usize;
        for chunk in crate::mcp::oauth::wrap_text(url, width) {
            lines.push(Line::from(Span::styled(chunk, accent)));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "If the browser runs on another machine, paste the URL it was redirected to:",
            muted,
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "Waiting for OAuth discovery and client registration…",
            muted,
        )));
    }
    let body_height = area.height.saturating_sub(3);
    let show_input = login.url.is_some() && body_height > 0;
    frame.render_widget(
        Paragraph::new(lines).style(normal),
        Rect {
            y: area.y + 1,
            height: body_height - u16::from(show_input),
            ..area
        },
    );
    if show_input {
        draw_modal_input(
            frame,
            Rect {
                y: area.y + body_height,
                height: 1,
                ..area
            },
            "> ",
            login.input.as_deref().unwrap_or_default(),
            normal,
            theme,
        );
    }
    if area.height >= 3
        && let Some(message) = &view.message
    {
        frame.render_widget(
            Paragraph::new(message.clone()).style(muted),
            Rect {
                y: area.y + area.height.saturating_sub(2),
                height: 1,
                ..area
            },
        );
    }
}

fn draw_mcp_tools(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &McpView,
    theme: &Theme,
    selected: usize,
) {
    let Some(status) = view.selected() else {
        return;
    };
    let muted = Style::default().fg(theme.fg_light).bg(theme.bg);
    let accent = Style::default().fg(theme.accent).bg(theme.bg);
    frame.render_widget(
        Paragraph::new(format!(
            "mcp / {} / tools ({})",
            status.name,
            status.tools.len()
        ))
        .style(accent.add_modifier(Modifier::BOLD)),
        Rect { height: 1, ..area },
    );
    frame.render_widget(
        Paragraph::new("x cycle | n rename | d describe | e edit | m/p prefixes | esc back")
            .style(muted),
        Rect {
            y: area.y + area.height - 1,
            height: 1,
            ..area
        },
    );

    let body_height = area.height.saturating_sub(3) as usize;
    if body_height > 0 {
        if status.tools.is_empty() {
            frame.render_widget(
                Paragraph::new("no MCP tools reported").style(muted),
                Rect {
                    y: area.y + 1,
                    height: 1,
                    ..area
                },
            );
        } else {
            let start = selected
                .saturating_sub(body_height - 1)
                .min(status.tools.len().saturating_sub(body_height));
            for (offset, tool) in status
                .tools
                .iter()
                .skip(start)
                .take(body_height)
                .enumerate()
            {
                let is_selected = start + offset == selected;
                let background = if is_selected {
                    theme.menu_selection
                } else {
                    theme.bg
                };
                let style = Style::default().fg(theme.fg).bg(background);
                let marker = if is_selected { "> " } else { "  " };
                frame.render_widget(
                    Paragraph::new(format!(
                        "{marker}{:<6}  {}",
                        tool.exposure.as_str(),
                        tool.exposed_name
                    ))
                    .style(style),
                    Rect {
                        y: area.y + 1 + offset as u16,
                        height: 1,
                        ..area
                    },
                );
            }
        }
    }
    if area.height >= 3
        && let Some(message) = &view.message
    {
        frame.render_widget(
            Paragraph::new(message.as_str()).style(muted),
            Rect {
                y: area.y + area.height - 2,
                height: 1,
                ..area
            },
        );
    }
}

fn draw_mcp_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &mut McpView,
    theme: &Theme,
    name: &str,
) {
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    let muted = Style::default().fg(theme.fg_light).bg(theme.bg);
    let accent = Style::default().fg(theme.accent).bg(theme.bg);
    let title = if name.is_empty() {
        "mcp".to_owned()
    } else {
        format!("mcp / {name}")
    };
    frame.render_widget(
        Paragraph::new(title).style(accent.add_modifier(Modifier::BOLD)),
        Rect { height: 1, ..area },
    );
    frame.render_widget(
        Paragraph::new(
            "t tools | x server exposure | esc back | up/down scroll | enter back | a add | l login | L logout | e enable | r reconnect",
        )
        .style(muted),
        Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1,
            ..area
        },
    );
    let Some(status) = view.selected().cloned() else {
        return;
    };
    let mut lines: Vec<Line<'static>> = Vec::new();
    let label = |key: &str, value: String| {
        Line::from(vec![
            Span::styled(format!("{key}: "), accent),
            Span::styled(value, normal),
        ])
    };
    lines.push(label("state", status.state.description()));
    lines.push(label("enabled", status.enabled.to_string()));
    lines.push(label(
        "auth",
        if status.oauth {
            "OAuth (l to sign in, L to sign out)".into()
        } else {
            "configured headers/env".into()
        },
    ));
    lines.push(label("transport", status.transport.clone()));
    lines.push(label("source", status.source_path.display().to_string()));
    lines.push(label(
        "server exposure",
        format!(
            "{} (effective for tools not overridden)",
            status.exposure.as_str()
        ),
    ));
    if let Some(description) = &status.description {
        lines.push(label("description", description.clone()));
    }
    if let Some(server_info) = &status.server_info {
        lines.push(label("server", server_info.clone()));
    }
    lines.push(label(
        "capabilities",
        if status.capabilities.is_empty() {
            "none".into()
        } else {
            status.capabilities.join(", ")
        },
    ));
    if let Some(instructions) = &status.instructions {
        for line in instructions.lines() {
            lines.push(Line::from(Span::styled(format!("  {line}"), normal)));
        }
    }
    if let StatusState::Failed(error) = &status.state {
        lines.push(label("error", error.clone()));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        format!(
            "tools ({}){}",
            status.tools.len(),
            if status.tools.is_empty() {
                " — none reported"
            } else {
                ""
            }
        ),
        accent,
    )));
    for tool in &status.tools {
        let description = tool.description.lines().next().unwrap_or_default().trim();
        lines.push(Line::from(vec![
            Span::styled(format!("  {}", tool.exposed_name), normal),
            Span::styled(format!("  {}", tool.exposure.as_str()), muted),
            Span::styled(
                if description.is_empty() {
                    String::new()
                } else {
                    format!("  {description}")
                },
                muted,
            ),
        ]));
        if tool.name != tool.exposed_name {
            lines.push(Line::from(Span::styled(
                format!("    server tool: {}", tool.name),
                muted,
            )));
        }
    }
    if !view.snapshot.errors.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("config errors", accent)));
        for error in &view.snapshot.errors {
            lines.push(Line::from(Span::styled(format!("  {error}"), muted)));
        }
    }

    let body_height = area.height.saturating_sub(3) as usize;
    if body_height > 0 {
        let max_scroll = lines.len().saturating_sub(body_height);
        view.scroll = view.scroll.min(max_scroll);
        for (offset, line) in lines.iter().skip(view.scroll).take(body_height).enumerate() {
            frame.render_widget(
                Paragraph::new(line.clone()).style(normal),
                Rect {
                    y: area.y + 1 + offset as u16,
                    height: 1,
                    ..area
                },
            );
        }
    }
    if area.height >= 3 {
        let status_row = area.y + area.height.saturating_sub(2);
        if let Some(message) = &view.message {
            frame.render_widget(
                Paragraph::new(message.clone()).style(muted),
                Rect {
                    y: status_row,
                    height: 1,
                    ..area
                },
            );
        }
    }
}

fn cache_age(fetched_at: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let age = now.saturating_sub(fetched_at);
    if age < 60 {
        "just now".to_owned()
    } else if age < 3_600 {
        format!("{}m ago", age / 60)
    } else if age < 86_400 {
        format!("{}h ago", age / 3_600)
    } else {
        format!("{}d ago", age / 86_400)
    }
}

fn draw_tree(frame: &mut Frame<'_>, area: Rect, view: &mut TreeView, theme: &Theme) {
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    frame.render_widget(Block::default().style(normal), area);
    let selected = view.selected.min(view.entries.len().saturating_sub(1));
    let filter = if view.show_tools() { "" } else { " [no-tools]" };
    let position = if view.entries.is_empty() {
        0
    } else {
        selected + 1
    };
    frame.render_widget(
        Paragraph::new(format!(
            "Session Tree ({position}/{}){filter}",
            view.entries.len()
        ))
        .style(
            Style::default()
                .fg(theme.accent)
                .bg(theme.bg)
                .add_modifier(Modifier::BOLD),
        ),
        Rect { height: 1, ..area },
    );
    frame.render_widget(
        Paragraph::new(
            "up/down move | space fold | tab tools | enter jump | alt+enter fork | esc close",
        )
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
    if view.entries.is_empty() {
        frame.render_widget(
            Paragraph::new("no session entries").style(normal),
            Rect {
                y: area.y + 1,
                height: 1,
                ..area
            },
        );
        return;
    }

    if selected < view.scroll {
        view.scroll = selected;
    }
    if selected >= view.scroll + height {
        view.scroll = selected + 1 - height;
    }
    view.scroll = view.scroll.min(view.entries.len().saturating_sub(height));

    for (display, (index, entry)) in view
        .entries
        .iter()
        .enumerate()
        .skip(view.scroll)
        .take(height)
        .enumerate()
    {
        let is_selected = index == selected;
        let style = if is_selected {
            Style::default().fg(theme.fg).bg(theme.menu_selection)
        } else {
            normal
        };
        let muted = Style::default().fg(theme.fg_light);
        let text_style = if is_selected {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        };
        let mut spans = vec![
            Span::styled(
                if is_selected { "› " } else { "  " },
                Style::default()
                    .fg(theme.accent)
                    .bg(style.bg.unwrap_or(theme.bg)),
            ),
            Span::styled(tree_prefix(entry, view.multiple_roots()), muted),
        ];
        if entry.on_active_path {
            spans.push(Span::styled(
                "• ",
                Style::default()
                    .fg(theme.accent)
                    .bg(style.bg.unwrap_or(theme.bg)),
            ));
        }
        spans.extend(tree_entry_spans(entry, text_style, muted, theme));
        let line = ellipsize_line(Line::from(spans), area.width as usize, theme.fg_light);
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

fn tree_prefix(entry: &FlatTreeEntry, multiple_roots: bool) -> String {
    let display_depth = if multiple_roots {
        entry.depth.saturating_sub(1)
    } else {
        entry.depth
    };
    let connector_displayed = entry.show_connector && !entry.is_virtual_root_child;
    let connector_position = connector_displayed.then(|| display_depth.saturating_sub(1));
    let mut chars = vec![' '; display_depth * 3];
    for level in 0..display_depth {
        if let Some(gutter) = entry.gutters.iter().find(|gutter| gutter.position == level) {
            if gutter.show {
                chars[level * 3] = '│';
            }
        } else if connector_position == Some(level) {
            chars[level * 3] = if entry.is_last { '└' } else { '├' };
            chars[level * 3 + 1] = if entry.collapsed {
                '⊞'
            } else if entry.has_children {
                '⊟'
            } else {
                '─'
            };
        }
    }
    let mut prefix = chars.into_iter().collect::<String>();
    if entry.collapsed && !connector_displayed {
        prefix.push_str("⊞ ");
    }
    prefix
}

fn tree_entry_spans(
    entry: &FlatTreeEntry,
    text_style: Style,
    muted: Style,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let accent = Style::default().fg(theme.accent);
    let (label, preview, label_style) = match entry.kind {
        TreeEntryKind::User => ("user: ", entry.preview.clone(), accent),
        TreeEntryKind::Assistant => ("assistant: ", entry.preview.clone(), accent),
        TreeEntryKind::Tool => ("[", format!("{}]", entry.preview), muted),
        TreeEntryKind::System => ("[system: ", format!("{}]", entry.preview), muted),
        TreeEntryKind::Error => ("[error: ", format!("{}]", entry.preview), muted),
        TreeEntryKind::Compaction => ("[compaction: ", format!("{}]", entry.preview), accent),
        TreeEntryKind::Model => ("[model: ", format!("{}]", entry.preview), muted),
        TreeEntryKind::ThinkingLevel => ("[thinking: ", format!("{}]", entry.preview), muted),
        TreeEntryKind::SessionInfo => ("[title: ", format!("{}]", entry.preview), muted),
        TreeEntryKind::Thinking | TreeEntryKind::Other => ("", entry.preview.clone(), muted),
    };
    let mut spans = Vec::new();
    if !label.is_empty() {
        spans.push(Span::styled(label.to_owned(), label_style));
    }
    spans.push(Span::styled(preview, text_style));
    spans
}

struct ChatLine {
    line: Line<'static>,
    links: Vec<LinkSpan>,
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
    links: Option<Box<LinkProbe>>,
    owner: Option<usize>,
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

#[derive(Debug, Clone, Copy)]
struct ItemLayoutStart {
    line_index: usize,
    previous_was_model: Option<bool>,
}

#[derive(Debug, Default)]
pub(crate) struct ChatLayout {
    revision: u64,
    epoch: u64,
    item_count: usize,
    last_update_item_count: usize,
    last_was_model: Option<bool>,
    item_starts: Vec<ItemLayoutStart>,
    width: u16,
    show_thinking: bool,
    show_tool_content: bool,
    tool_expansion_revision: u64,
    theme: Option<Theme>,
    lines: Vec<CachedChatLine>,
    user_prompts: Vec<ItemRange>,
    total_height: usize,
}

impl ChatLayout {
    fn needs_rebuild(&self, app: &App, width: u16, theme: &Theme) -> bool {
        self.width != width
            || self.show_thinking != app.show_thinking
            || self.show_tool_content != app.show_tool_content
            || self.tool_expansion_revision != app.tool_expansion_revision()
            || self.theme.as_ref() != Some(theme)
    }

    fn truncate_from(&mut self, index: usize) {
        let Some(start) = self.item_starts.get(index).copied() else {
            return;
        };
        self.item_starts.truncate(index);
        self.lines.truncate(start.line_index);
        let prompts = self
            .user_prompts
            .partition_point(|range| range.owner < index);
        self.user_prompts.truncate(prompts);
        self.item_count = index;
        self.total_height = self.lines.last().map_or(0, CachedChatLine::end);
        self.last_was_model = start.previous_was_model;
    }

    fn new(app: &App, width: u16, theme: &Theme) -> Self {
        Self {
            epoch: app.chat.epoch(),
            width,
            show_thinking: app.show_thinking,
            show_tool_content: app.show_tool_content,
            tool_expansion_revision: app.tool_expansion_revision(),
            theme: Some(theme.clone()),
            ..Self::default()
        }
    }
}

fn covered_by_sticky_prompt(app: &App, row: usize) -> bool {
    row == app.chat_visible_start && sticky_user_line(&app.chat_layout.user_prompts, row).is_some()
}

pub(crate) fn tool_index_at_row(app: &App, row: usize) -> Option<usize> {
    if covered_by_sticky_prompt(app, row) {
        return None;
    }
    let lines = &app.chat_layout.lines;
    let index = lines.partition_point(|line| line.end() <= row);
    let owner = lines.get(index)?.owner?;
    app.chat
        .get(owner)
        .is_some_and(ChatItem::is_collapsible)
        .then_some(owner)
}

fn draw_chat(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    app.chat_area = area;
    if area.is_empty() {
        // A temporary resize or open menu can hide the chat. Preserve the
        // scroll position and cached layout until it can be shown again.
        return;
    }

    let dirty = app.chat.take_dirty_from();
    let rebuild = app.chat_layout.needs_rebuild(app, area.width, theme)
        || (dirty.is_none() && app.chat_layout.epoch != app.chat.epoch())
        || (dirty.is_none() && app.chat_layout.item_count > app.chat.len());
    let update = rebuild || dirty.is_some() || app.chat_layout.revision != app.chat.revision();
    if rebuild {
        app.chat_layout = ChatLayout::new(app, area.width, theme);
    } else if let Some(dirty) = dirty {
        app.chat_layout.truncate_from(dirty);
    }
    if update {
        let start = app.chat_layout.item_count;
        let expanded = (start..app.chat.len())
            .map(|index| app.tool_content_expanded(index))
            .collect::<Vec<_>>();
        extend_chat_layout(
            &mut app.chat_layout,
            &app.chat,
            app.show_thinking,
            move |index| expanded[index - start],
            area.width,
            theme,
            start,
        );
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
        let counter_width = line.counter.as_ref().map_or(0, |counter| {
            counter.width().min(target.width as usize) as u16
        });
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
    for span in line.spans {
        let mut text = String::new();
        let mut truncated = false;
        for grapheme in span.content.graphemes(true) {
            let width = grapheme.width();
            if width > remaining {
                truncated = true;
                break;
            }
            text.push_str(grapheme);
            remaining -= width;
        }
        if !text.is_empty() {
            spans.push(Span::styled(text, span.style));
        }
        if truncated || remaining == 0 {
            break;
        }
    }
    spans.push(Span::styled("...", ellipsis_fg));
    Line::from(spans)
}

fn extend_chat_layout(
    layout: &mut ChatLayout,
    chat: &ChatLog,
    show_thinking: bool,
    tool_content_expanded: impl Fn(usize) -> bool,
    width: u16,
    theme: &Theme,
    start_index: usize,
) {
    let mut lines = Vec::new();
    let mut previous_was_model = layout.last_was_model;
    for (item_index, item) in chat.iter().enumerate().skip(start_index) {
        layout.item_starts.push(ItemLayoutStart {
            line_index: layout.lines.len() + lines.len(),
            previous_was_model,
        });
        let show_tool_content = tool_content_expanded(item_index);
        if matches!(item, ChatItem::Context(_)) || item.is_replay_only() {
            continue;
        }
        if !show_thinking && matches!(item, ChatItem::Thinking(_)) {
            continue;
        }

        let block = crate::blocks::block_with_width(item, width);
        let is_model = block.is_model();
        if previous_was_model.is_some_and(|previous| previous != is_model) {
            lines.push(ChatLine {
                line: Line::default(),
                links: Vec::new(),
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

        let mut user_first_line = block.user_first_line();
        let background = block.background(theme);
        let default_insets = block.default_insets();
        let (inset, right_inset) = if width > default_insets.0 + default_insets.1 {
            default_insets
        } else {
            (0, 0)
        };
        let counter = block.counter();
        let counter_width = counter
            .as_ref()
            .map_or(0, |counter| counter.width().min(width as usize) as u16);
        // Wide lines such as tables shrink to the cells the layout has left.
        let available = width
            .saturating_sub(inset + right_inset + counter_width)
            .max(1);
        let item_lines = block.lines(theme, show_tool_content, usize::from(available));
        lines.extend(
            item_lines
                .into_iter()
                .enumerate()
                .map(|(index, rendered)| ChatLine {
                    line: rendered.line,
                    links: rendered.links,
                    background,
                    owner: Some(item_index),
                    // Attach the sticky text only once, not once per row of a paste.
                    user_first_line: user_first_line.take(),
                    inset,
                    right_inset,
                    counter: (index == 0).then(|| counter.clone()).flatten(),
                    single_line: block.single_line(index, show_tool_content),
                }),
        );
    }

    layout.lines.reserve(lines.len());
    let mut total_height = layout.total_height;
    for item in lines {
        let style = Style::default()
            .fg(theme.fg)
            .bg(item.background.unwrap_or(theme.bg));
        let (inset, right_inset) = if width > item.inset + item.right_inset {
            (item.inset, item.right_inset)
        } else {
            (0, 0)
        };
        let counter_width = item
            .counter
            .as_ref()
            .map_or(0, |counter| counter.width().min(width as usize));
        let content_width = width
            .saturating_sub(inset + right_inset + counter_width as u16)
            .max(1);
        let line = if item.single_line {
            ellipsize_line(item.line, content_width as usize, theme.fg_light)
        } else {
            item.line
        };
        let links = LinkProbe::new(&line, item.links);
        let paragraph = Paragraph::new(line).style(style).wrap(Wrap { trim: false });
        let height = if item.single_line {
            1
        } else {
            paragraph.line_count(content_width).max(1)
        };
        let start = total_height;
        total_height = total_height.saturating_add(height);
        if let (Some(owner), Some(first_line)) = (item.owner, item.user_first_line) {
            layout.user_prompts.push(ItemRange {
                owner,
                start,
                end: total_height,
                user_first_line: Some(first_line),
            });
        } else if let Some(prompt) = layout.user_prompts.last_mut()
            && item.owner == Some(prompt.owner)
        {
            prompt.end = total_height;
        }
        layout.lines.push(CachedChatLine {
            owner: item.owner,
            paragraph,
            links,
            background: item.background,
            start,
            height,
            inset,
            right_inset,
            counter: item.counter,
        });
    }

    layout.epoch = chat.epoch();
    layout.revision = chat.revision();
    layout.item_count = chat.len();
    layout.last_update_item_count = chat.len() - start_index;
    layout.last_was_model = previous_was_model;
    layout.total_height = total_height;
}

/// Use Ratatui's own wrapping for hit testing. Probe just the clicked row:
/// allocating a buffer for every row of a long paragraph, or copying a long
/// URL for each of its wrapped rows, can exhaust memory during layout.
#[derive(Debug)]
struct LinkProbe {
    paragraph: Paragraph<'static>,
    links: Vec<LinkSpan>,
}

impl LinkProbe {
    fn new(line: &Line<'static>, links: Vec<LinkSpan>) -> Option<Box<Self>> {
        if links.is_empty() {
            return None;
        }
        // Link boundaries align with spans and are sorted by display column.
        // Replace the original styles so no background can mimic a link ID.
        let mut probe = line.clone();
        let mut column = 0;
        for span in &mut probe.spans {
            let index = links.partition_point(|link| link.end <= column);
            span.style = Style::default();
            if links.get(index).is_some_and(|link| link.start <= column) && index <= 0xff_ffff {
                let [_, r, g, b] = (index as u32).to_be_bytes();
                span.style = span.style.bg(Color::Rgb(r, g, b));
            }
            column += span.content.width();
        }
        Some(Box::new(Self {
            paragraph: Paragraph::new(probe).wrap(Wrap { trim: false }),
            links,
        }))
    }

    fn url_at(&self, width: u16, row: usize, column: usize) -> Option<String> {
        let area = Rect::new(0, 0, width, 1);
        let mut buffer = Buffer::empty(area);
        self.paragraph
            .clone()
            .scroll((row.try_into().ok()?, 0))
            .render(area, &mut buffer);
        // A wide glyph stores the style only in its first cell. Hit-test
        // the entire glyph, including its last cell at the edge of a row.
        let mut x = 0;
        while x <= column {
            let cell = buffer.cell((x as u16, 0))?;
            x += cell.symbol().width().max(1);
            if x > column
                && let Color::Rgb(r, g, b) = cell.bg
            {
                let index = u32::from_be_bytes([0, r, g, b]) as usize;
                return Some(self.links.get(index)?.url.clone());
            }
        }
        None
    }
}

/// Returns the URL of the link at a chat position.
pub(crate) fn link_at(app: &App, position: ChatPosition) -> Option<String> {
    let area = app.chat_area;
    if area.is_empty() || covered_by_sticky_prompt(app, position.row) {
        return None;
    }
    let lines = &app.chat_layout.lines;
    let index = lines.partition_point(|line| line.end() <= position.row);
    let line = lines.get(index)?;
    let links = line.links.as_ref()?;
    let counter_width = line
        .counter
        .as_ref()
        .map_or(0, |counter| counter.width().min(area.width as usize) as u16);
    let column = position.column.checked_sub(usize::from(line.inset))?;
    let content_width = area
        .width
        .saturating_sub(line.inset + line.right_inset + counter_width);
    if column >= usize::from(content_width) {
        return None;
    }
    let row = position.row.checked_sub(line.start)?;
    links.url_at(content_width, row, column)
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
            .find_map(|x| {
                let symbol = buffer.cell((area.x + x, screen_y))?.symbol();
                (!symbol.trim().is_empty()).then(|| usize::from(x) + symbol.width())
            })
            .unwrap_or(0);
        let from = if row == start.row { start.column } else { 0 };
        let to = if row == end.row {
            end.column
        } else {
            area.width as usize
        };

        let end_column = to.min(text_width);
        let mut selected_row = String::new();
        // Ratatui stores a wide grapheme in its leading cell and leaves a
        // blank continuation cell. Copy the whole glyph when either half is
        // selected, without inserting a spurious space after it.
        let mut column = 0;
        while column < end_column {
            let Some(cell) = buffer.cell_mut((area.x + column as u16, screen_y)) else {
                break;
            };
            column += cell.symbol().width().max(1);
            if column > from {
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

/// The centered `query N/Tot` overlay on the last row of `area`, the queued
/// messages when any are shown and the chat area otherwise.
fn draw_query_indicator(frame: &mut Frame<'_>, area: Rect, app: &App, theme: &Theme) {
    let prompts = &app.chat_layout.user_prompts;
    if app.chat_scroll.offset() == 0 || prompts.is_empty() {
        return;
    }
    let total = prompts.len();
    let previous = prompts.partition_point(|range| range.start <= app.chat_visible_start);
    let current = previous.max(1);
    let text = format!(" query {current}/{total} ");
    let width = text.width().min(area.width as usize) as u16;
    let area = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.bottom() - 1,
        width,
        height: 1,
    };
    frame.render_widget(
        Paragraph::new(text).alignment(Alignment::Center).style(
            Style::default()
                .fg(theme.fg)
                .bg(theme.status_bg)
                .remove_modifier(Modifier::all()),
        ),
        area,
    );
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

/// The numeric field is always five characters wide, with the decimal places
/// selected from the integer magnitude (for example `0.000`, `12.34`, ` 1234`).
fn format_tps(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return "0.000TPS".to_owned();
    }
    let value = value.clamp(0.0, 99_999.0);
    let integer_digits = if value < 1.0 {
        1
    } else {
        value.log10().floor() as usize + 1
    };
    let mut decimals = 4usize.saturating_sub(integer_digits).min(3);
    let formatted = loop {
        let formatted = format!("{value:.decimals$}");
        if formatted.len() <= 5 || decimals == 0 {
            break formatted;
        }
        decimals -= 1;
    };
    format!("{formatted:>5}TPS")
}

/// Compact token counts for the counters row, matching pi's footer: `700`,
/// `12.3k`, `123k`, `1.2M`, `12M`.
fn format_tokens(count: u64) -> String {
    let count = count as f64;
    if count < 1_000.0 {
        return format!("{count:.0}");
    }
    if count < 10_000.0 {
        return format!("{:.1}k", count / 1_000.0);
    }
    if count < 1_000_000.0 {
        return format!("{:.0}k", count / 1_000.0);
    }
    if count < 10_000_000.0 {
        return format!("{:.1}M", count / 1_000_000.0);
    }
    format!("{:.0}M", count / 1_000_000.0)
}

/// Draws the metrics row and the counters row stacked above the prompt. An
/// empty `counters_area` means the terminal is too short for a second row, so
/// the counters fold into the metrics row.
fn draw_status(
    frame: &mut Frame<'_>,
    area: Rect,
    counters_area: Rect,
    status: &Status,
    spinner_frame: usize,
    theme: &Theme,
) {
    if area.is_empty() {
        return;
    }

    let normal = Style::default().fg(theme.fg).bg(theme.status_bg);
    // The counters row sits between the metrics and the prompt on the normal
    // background, so all of its text stays light.
    let counters_style = Style::default().fg(theme.fg_light).bg(theme.bg);
    // Cells keep their modifiers when styled again, so text drawn over other
    // text has to clear them explicitly.
    let overlay = normal.remove_modifier(Modifier::all());
    let counters_overlay = counters_style.remove_modifier(Modifier::all());
    // Emacs' mode-line-buffer-id uses a red underline (and overline, which
    // terminals cannot draw) around the buffer/project name.
    let mut project_style = Style::default()
        .fg(theme.fg)
        .bg(theme.status_bg)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    project_style.underline_color = Some(theme.status_highlight);
    frame.render_widget(Block::default().style(normal), area);
    if !counters_area.is_empty() {
        frame.render_widget(Block::default().style(counters_style), counters_area);
    }

    let spinner = match status.state {
        SessionState::Working
        | SessionState::Thinking
        | SessionState::Tool
        | SessionState::Compacting
        | SessionState::Evaluating => SPINNER_FRAMES[spinner_frame % SPINNER_FRAMES.len()],
        SessionState::New | SessionState::Done => " ",
    };
    // Pad to the longest state abbreviation so the project name stays put.
    let session = format!("{spinner} {:<4} ", status.state.abbreviation());
    let project = status.directory.clone();
    let modes = if status.active_modes.is_empty() {
        String::new()
    } else {
        format!("({}) ", status.active_modes.join(" "))
    };
    let estimate = if status.context_estimated { "~" } else { "" };
    let context = if status.context_limit == 0 {
        format!("{estimate}{}/? ", format_tokens(status.context_used))
    } else {
        format!(
            "{estimate}{:.2}%/{} ",
            status.context_percent(),
            status.formatted_context_limit()
        )
    };
    let speed = format!("{} ", format_tps(status.tokens_per_second));
    let cost_value = if status.cost_usd.is_finite() && status.cost_usd > 0.0 {
        status.cost_usd
    } else {
        0.0
    };
    let cost = format!("${cost_value:.3} ");
    // Prompt-cache hit rate of the latest request, like pi's `CH98.2%`. It is
    // only meaningful once a request actually reported cache reads or writes.
    let cache = match status.cache_hit_rate {
        Some(rate) if status.cache_read_tokens > 0 || status.cache_write_tokens > 0 => {
            format!("CH{rate:.1}% ")
        }
        _ => String::new(),
    };
    // Session prompt/output totals like pi's `↑12k ↓4.5k`, but with ASCII
    // arrows so the field reads the same in any terminal font.
    let tokens_in = format!("^{} ", format_tokens(status.input_tokens));
    let tokens_out = format!("v{} ", format_tokens(status.output_tokens));
    // The counters are ordered TPS, CTX, Cost, cache hit, token up/down.
    let mut counters = vec![
        Span::styled(speed, counters_style),
        Span::styled(context, counters_style),
        Span::styled(cost, counters_style),
        Span::styled(cache, counters_style),
        Span::styled(tokens_in, counters_style),
        Span::styled(tokens_out, counters_style),
    ];
    let mut spans = vec![
        Span::styled(session, normal),
        Span::styled(project, project_style),
        Span::raw(" "),
        Span::styled(modes, normal),
    ];
    if !counters_area.is_empty() {
        // The counters get their own row under the metrics, with the git
        // branch right-aligned over them.
        frame.render_widget(
            Paragraph::new(Line::from(std::mem::take(&mut counters))).style(counters_style),
            counters_area,
        );
        if let Some(branch) = status.git_branch.as_deref() {
            let branch_width = branch.width().min(counters_area.width as usize) as u16;
            if branch_width > 0 {
                frame.render_widget(
                    Paragraph::new(branch)
                        .style(counters_overlay)
                        .alignment(Alignment::Right),
                    Rect {
                        x: counters_area.x + counters_area.width - branch_width,
                        width: branch_width,
                        height: 1,
                        ..counters_area
                    },
                );
            }
        }
    } else {
        // A single row has to carry the counters too.
        spans.append(&mut counters);
    }

    let main_area = Rect { height: 1, ..area };
    // The metrics claim the whole row; the model on the right is drawn over
    // them, so it stays visible and overlaps the metrics on narrow terminals.
    frame.render_widget(Paragraph::new(Line::from(spans)).style(normal), main_area);
    let model = format!("{} ({})", status.model, status.thinking_level);
    let model_width = model.width().min(main_area.width as usize) as u16;
    if model_width > 0 {
        frame.render_widget(
            Paragraph::new(model)
                .style(overlay)
                .alignment(Alignment::Right),
            Rect {
                x: main_area.x + main_area.width - model_width,
                width: model_width,
                height: 1,
                ..main_area
            },
        );
    }
}

/// Pending mid-run messages, shown dim above the status rows.
fn draw_queued(frame: &mut Frame<'_>, area: Rect, queued: &[(&'static str, &str)], theme: &Theme) {
    let style = Style::default().fg(theme.fg_light).bg(theme.bg);
    let shown = area.height as usize;
    for (index, (label, text)) in queued.iter().take(shown).enumerate() {
        let line = if index + 1 == shown && queued.len() > shown {
            format!("{} more queued", queued.len() - shown + 1)
        } else {
            let first = text.lines().next().unwrap_or_default();
            format!("{label}: {first}")
        };
        frame.render_widget(
            Paragraph::new(line).style(style),
            Rect {
                y: area.y + index as u16,
                height: 1,
                ..area
            },
        );
    }
}

fn draw_menu(frame: &mut Frame<'_>, area: Rect, menu: &Menu, theme: &Theme) {
    if area.is_empty() {
        return;
    }
    let normal = Style::default().fg(theme.fg).bg(theme.bg);
    frame.render_widget(Block::default().style(normal), area);
    let header_height = u16::from(area.height > 1);
    if header_height > 0 {
        frame.render_widget(
            Paragraph::new(menu.header()).style(Style::default().fg(theme.fg).bg(theme.status_bg)),
            Rect { height: 1, ..area },
        );
    }
    let name_width = menu.primary_width(area.width);
    let selected = menu.selected_index();
    let visible = (area.height - header_height) as usize;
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
        let spans = vec![
            Span::styled(marker, style),
            Span::styled(menu.primary_cell(&item.label, name_width), name_style),
            Span::styled("  ", style),
            Span::styled(item.description.as_str(), style),
        ];
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(style),
            Rect {
                y: area.y + header_height + (index - start) as u16,
                height: 1,
                ..area
            },
        );
    }
}

/// Modal fields edit at the end. Keep the most recent complete graphemes
/// visible and reserve a cell for the cursor, even for very long URLs.
fn draw_modal_input(
    frame: &mut Frame<'_>,
    area: Rect,
    prefix: &str,
    value: &str,
    style: Style,
    theme: &Theme,
) {
    let width = usize::from(area.width).saturating_sub(1);
    let prefix = if prefix.width() < width { prefix } else { "" };
    let mut column = prefix.width();
    let mut start = value.len();
    for (index, grapheme) in value.grapheme_indices(true).rev() {
        let cells = grapheme.width();
        if column + cells > width {
            break;
        }
        start = index;
        column += cells;
    }
    let line = Line::from(vec![
        Span::styled(prefix, style.fg(theme.accent)),
        Span::styled(&value[start..], style),
    ]);
    frame.render_widget(Paragraph::new(line).style(style), area);
    paint_block_cursor(frame, area, column as u16, area.y, theme);
}

fn paint_block_cursor(frame: &mut Frame<'_>, area: Rect, column: u16, row: u16, theme: &Theme) {
    if area.is_empty() {
        return;
    }
    let x = area.x + column.min(area.width - 1);
    if let Some(cell) = frame.buffer_mut().cell_mut((x, row)) {
        cell.fg = theme.fg;
        cell.bg = theme.cursor;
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
    let cursor_logical = wrapped
        .row_logical
        .get(wrapped.cursor_row)
        .copied()
        .unwrap_or(0);
    let logical_multiline = wrapped.row_logical.first() != wrapped.row_logical.last();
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
            let prefix = if prompt_inset(area.width) == 0 {
                ""
            } else {
                prefix
            };
            let highlighted = logical_multiline
                && wrapped.row_logical.get(index).copied() == Some(cursor_logical);
            let text_background = if highlighted {
                theme.line_highlight
            } else {
                theme.bg
            };
            let text_span = if highlighted && text.is_empty() {
                Span::styled(
                    " ".repeat(area.width.saturating_sub(prompt_inset(area.width)) as usize),
                    Style::default().fg(theme.fg).bg(text_background),
                )
            } else {
                Span::styled(
                    text.as_str(),
                    Style::default().fg(theme.fg).bg(text_background),
                )
            };
            Line::from(vec![Span::styled(prefix, style), text_span])
        })
        .collect::<Vec<_>>();

    frame.render_widget(
        Paragraph::new(lines).style(Style::default().fg(theme.fg).bg(theme.bg)),
        area,
    );

    let cursor_y = area.y + wrapped.cursor_row.saturating_sub(first_row) as u16;
    if show_cursor {
        paint_block_cursor(
            frame,
            area,
            prompt_inset(area.width) + wrapped.cursor_column as u16,
            cursor_y,
            theme,
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::chat::Timing;

    fn run_command(app: &mut App, input: &str) {
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::ALT,
        )));
        app.handle_event(Event::Paste(input.into()));
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
    }
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::app::AppAction;
    use crate::chat::ChatPosition;
    use crate::config::Config;

    fn row(terminal: &Terminal<TestBackend>, y: u16) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer.cell((x, y)).unwrap().symbol())
            .collect()
    }

    #[test]
    fn tiny_prompt_uses_the_prefix_cells_for_text_and_cursor() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.editor.set_text("界");
        let mut terminal = Terminal::new(TestBackend::new(3, 5)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 4).starts_with('界'));
        assert_eq!(
            terminal.backend().buffer().cell((2, 4)).unwrap().bg,
            theme.cursor
        );
    }

    #[test]
    fn status_clamps_negative_and_negative_zero_cost() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let backend = TestBackend::new(60, 6);
        let mut terminal = Terminal::new(backend).unwrap();

        for value in [-0.0, -1.25] {
            app.status.cost_usd = value;
            terminal
                .draw(|frame| draw(frame, &mut app, &theme))
                .unwrap();
            let status = row(&terminal, 4);
            assert!(status.contains("$0.000"), "{status}");
            assert!(!status.contains("$-"), "{status}");
        }
    }

    #[test]
    fn status_renders_new_done_and_working_states() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let backend = TestBackend::new(40, 6);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 3).starts_with("  new"));

        app.status.state = SessionState::Done;
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 3).starts_with("  done"));

        app.status.state = SessionState::Working;
        app.advance_spinner();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 3).starts_with(SPINNER_FRAMES[1]));
        assert!(row(&terminal, 3).contains("work"));

        app.status.state = SessionState::Thinking;
        app.advance_spinner();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 3).starts_with(SPINNER_FRAMES[2]));
        assert!(row(&terminal, 3).contains("thnk"));

        app.status.state = SessionState::Tool;
        app.advance_spinner();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 3).contains("tool"));

        app.status.state = SessionState::Compacting;
        app.advance_spinner();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 3).contains("comp"));

        app.status.state = SessionState::Evaluating;
        app.advance_spinner();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 3).contains("eval"));
    }

    #[test]
    fn status_uses_two_lines_with_counters_ordered_tps_ctx_cost() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("slop/qw".into());
        app.status.context_used = 54_000;
        app.status.context_limit = 128_000;
        app.status.tokens_per_second = 42.8;
        app.status.cost_usd = 0.137;
        app.status.model = "claude-sonnet-4.5".into();
        app.status.thinking_level = "high".into();
        app.status.git_branch = None;
        let backend = TestBackend::new(100, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let status = row(&terminal, 3);
        assert!(status.starts_with("  new  slop/qw "));
        assert!(status.contains("claude-sonnet-4.5 (high)"));
        assert!(!status.contains("TPS"));
        assert_eq!(
            row(&terminal, 4).trim_end(),
            "42.80TPS 42.19%/128k $0.137 ^0 v0"
        );
        assert!(row(&terminal, 5).starts_with("> "));
        let project_cell = terminal.backend().buffer().cell((7, 3)).unwrap();
        assert_eq!(project_cell.fg, theme.fg);
        assert_eq!(project_cell.bg, theme.status_bg);
        assert!(project_cell.modifier.contains(Modifier::UNDERLINED));
        assert_eq!(project_cell.underline_color, theme.status_highlight);
        let project_padding = terminal.backend().buffer().cell((15, 3)).unwrap();
        assert_eq!(project_padding.bg, theme.status_bg);
        assert_eq!(project_padding.fg, theme.fg);
        let status_cell = terminal.backend().buffer().cell((0, 3)).unwrap();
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
            images: Vec::new(),
            id: String::new(),
            is_error: false,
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
        assert_eq!(app.chat_layout.user_prompts.len(), 2);
        assert_eq!(app.chat.len(), 4);
    }

    #[test]
    fn editing_and_removing_streamed_items_reuses_the_cached_history_prefix() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat((0..50).map(|_| ChatItem::User("earlier".into())).collect());
        app.extend_chat([
            ChatItem::Thinking("hidden".into()),
            ChatItem::Assistant("preview".into()),
            ChatItem::User("later".into()),
        ]);
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        app.chat
            .replace_at(51, ChatItem::Assistant("updated".into()));
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(app.chat_layout.last_update_item_count, 2);
        assert!((0..10).any(|y| row(&terminal, y).contains("updated")));
        assert_eq!(app.chat_layout.user_prompts.len(), 51);

        app.chat.remove(51);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(app.chat_layout.last_update_item_count, 1);
        assert_eq!(app.chat_layout.user_prompts.len(), 51);
        assert_eq!(app.chat_layout.total_height, 51);
        assert!(!(0..10).any(|y| row(&terminal, y).contains("updated")));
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
        app.set_chat(
            (0..100)
                .map(|line| ChatItem::Assistant(format!("line {line}")))
                .collect(),
        );
        app.chat_scroll.update_metrics(1_000, 6);
        app.chat_scroll.scroll_up(usize::MAX);
        let backend = TestBackend::new(40, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(app.chat_scroll.offset() > 0);
        assert_ne!(app.chat_scroll.offset(), usize::MAX);
        assert_eq!(app.chat_scroll.viewport_height(), 5);
    }

    #[test]
    fn scrolled_chat_shows_centered_query_position_above_status() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let mut items = Vec::new();
        for query in 1..=3 {
            items.push(ChatItem::User(format!("question {query}")));
            items.push(ChatItem::Assistant(
                (0..20)
                    .map(|line| format!("*answer {query} line {line}*"))
                    .collect::<Vec<_>>()
                    .join(
                        "
",
                    ),
            ));
        }
        app.set_chat(items);
        app.status.state = SessionState::Done;
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(!row(&terminal, 6).contains("query"));

        let second_query = app.chat_layout.user_prompts[1].start;
        app.chat_scroll.scroll_to(second_query);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 6).contains("query 2/3"));
        assert!(row(&terminal, 7).contains("done"));
        assert!(row(&terminal, 8).contains("TPS"));
        assert!(row(&terminal, 9).starts_with("> "));
        let indicator = terminal.backend().buffer().cell((25, 6)).unwrap();
        assert_eq!(indicator.bg, theme.status_bg);
        assert!(!indicator.modifier.contains(Modifier::ITALIC));

        app.chat_scroll.scroll_to_bottom();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(!row(&terminal, 6).contains("query"));
    }

    #[test]
    fn query_indicator_renders_over_queued_messages() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let mut items = Vec::new();
        for query in 1..=3 {
            items.push(ChatItem::User(format!("question {query}")));
            items.push(ChatItem::Assistant(
                (0..20)
                    .map(|line| format!("answer {query} line {line}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
        }
        app.set_chat(items);
        app.status.state = SessionState::Done;
        app.steer_queue
            .push_back("do this and then some more work here".into());
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let second_query = app.chat_layout.user_prompts[1].start;
        app.chat_scroll.scroll_to(second_query);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        // The indicator draws over the queued row just above the status rows,
        // covering the queued text under it and leaving the rest of the row.
        let queued = row(&terminal, 6);
        assert!(queued.contains("query 2/3"), "{queued}");
        assert!(queued.starts_with("Steering: "), "{queued}");
        assert!(queued.contains("work here"), "{queued}");
        // Columns 24..35 carry the indicator instead of the queued text.
        let indicator = terminal.backend().buffer().cell((25, 6)).unwrap();
        assert_eq!(indicator.bg, theme.status_bg);
        assert_eq!(indicator.fg, theme.fg);
        assert_eq!(indicator.modifier, Modifier::empty());
        let queued_cell = terminal.backend().buffer().cell((4, 6)).unwrap();
        assert_eq!(queued_cell.fg, theme.fg_light);
        assert_eq!(queued_cell.bg, theme.bg);
        assert!(row(&terminal, 7).contains("done"));
        assert!(row(&terminal, 8).contains("TPS"));
        assert!(row(&terminal, 9).starts_with("> "));
    }

    #[test]
    fn status_shows_the_git_branch_right_aligned_in_light_text() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.status.tokens_per_second = 42.8;
        app.status.git_branch = Some("feature/nested".into());
        let backend = TestBackend::new(60, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let counters = row(&terminal, 4);
        assert!(counters.starts_with("42.80TPS "), "{counters}");
        assert!(counters.ends_with("feature/nested"), "{counters}");
        let branch_cell = terminal.backend().buffer().cell((59, 4)).unwrap();
        assert_eq!(branch_cell.fg, theme.fg_light);
        assert_eq!(branch_cell.bg, theme.bg);
        // Every counter on that line is light on the normal background too.
        for x in [0, 9, 18, 25, 31, 36] {
            let cell = terminal.backend().buffer().cell((x, 4)).unwrap();
            assert_eq!(cell.fg, theme.fg_light, "x={x}");
            assert_eq!(cell.bg, theme.bg, "x={x}");
        }

        // A long branch overlaps the counters on a narrow terminal.
        let backend = TestBackend::new(20, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 4), "42.80Tfeature/nested");
    }

    #[test]
    fn model_overlaps_the_metrics_when_the_status_row_is_narrow() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("a/deeply/nested/project/path".into());
        app.status.model = "claude-sonnet-4.5".into();
        app.status.thinking_level = "high".into();
        let backend = TestBackend::new(30, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let status = row(&terminal, 3);
        assert!(status.starts_with("  new"));
        assert!(status.ends_with("claude-sonnet-4.5 (high)"), "{status}");
        assert!(!status.contains("project/path"), "{status}");
        // The model text keeps no modifiers from the project name it covers.
        for x in 6..30 {
            let cell = terminal.backend().buffer().cell((x, 3)).unwrap();
            assert_eq!(cell.modifier, Modifier::empty(), "x={x}");
            assert_eq!(cell.fg, theme.fg, "x={x}");
            assert_eq!(cell.bg, theme.status_bg, "x={x}");
        }

        // A model wider than the row keeps its leading characters.
        let mut app = App::new("qw".into());
        app.status.model = "claude-sonnet-4.5".into();
        app.status.thinking_level = "high".into();
        let backend = TestBackend::new(12, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 3), "claude-sonne");
        let cell = terminal.backend().buffer().cell((2, 3)).unwrap();
        assert_eq!(cell.modifier, Modifier::empty());
        assert_eq!(cell.fg, theme.fg);
    }

    #[test]
    fn context_counter_distinguishes_reported_estimated_and_unknown_windows() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.status.context_used = 136_000;
        app.status.git_branch = None;
        let mut terminal = Terminal::new(TestBackend::new(80, 6)).unwrap();
        for (limit, estimated, expected) in [
            (272_000, false, " 50.00%/272k "),
            (272_000, true, " ~50.00%/272k "),
            (0, true, " ~136k/? "),
        ] {
            app.status.context_limit = limit;
            app.status.context_estimated = estimated;
            terminal
                .draw(|frame| draw(frame, &mut app, &theme))
                .unwrap();
            let counters = row(&terminal, 4);
            assert!(counters.contains(expected), "{counters}");
        }
    }

    #[test]
    fn status_shows_cache_hit_rate_and_token_up_down_totals() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.status.context_used = 54_000;
        app.status.context_limit = 128_000;
        app.status.cost_usd = 0.137;
        app.status.git_branch = None;
        let backend = TestBackend::new(100, 6);
        let mut terminal = Terminal::new(backend).unwrap();

        // No cache activity yet: the hit rate is omitted, tokens still show.
        app.status.input_tokens = 12_300;
        app.status.output_tokens = 4_500;
        app.status.cache_hit_rate = Some(98.24);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(
            row(&terminal, 4).trim_end(),
            "0.000TPS 42.19%/128k $0.137 ^12k v4.5k"
        );

        app.status.cache_read_tokens = 98_000;
        app.status.cache_write_tokens = 1_200;
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(
            row(&terminal, 4).trim_end(),
            "0.000TPS 42.19%/128k $0.137 CH98.2% ^12k v4.5k"
        );
    }

    #[test]
    fn status_token_counts_use_compact_magnitude_suffixes() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_000), "1.0k");
        assert_eq!(format_tokens(12_345), "12k");
        assert_eq!(format_tokens(123_456), "123k");
        assert_eq!(format_tokens(1_234_567), "1.2M");
        assert_eq!(format_tokens(12_345_678), "12M");
    }

    #[test]
    fn active_modes_render_on_the_main_status_line() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.status.cost_usd = 0.137;
        app.status.active_modes = vec!["goal".to_owned(), "vthink".to_owned(), "vtools".to_owned()];
        let backend = TestBackend::new(100, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 3).contains("(goal vthink vtools) "));
        assert!(row(&terminal, 4).contains("$0.137 "));
    }

    #[test]
    fn queued_messages_render_above_the_status_bar() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.steer_queue.push_back("do this".into());
        app.follow_up_queue.push_back("then that".into());
        let backend = TestBackend::new(100, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let rows = (0..8).map(|y| row(&terminal, y)).collect::<Vec<_>>();
        let screen = rows.join("\n");
        assert!(screen.contains("Steering: do this"));
        assert!(screen.contains("Follow-up: then that"));
        // The counters line sits just above the prompt, under the queued rows.
        assert!(rows[6].contains("0.000TPS"));
        assert!(rows[7].starts_with("> "));
    }

    #[test]
    fn tps_numeric_field_is_always_five_characters() {
        assert_eq!(format_tps(-0.0), "0.000TPS");
        assert_eq!(format_tps(0.0), "0.000TPS");
        assert_eq!(format_tps(123.0), "123.0TPS");
        assert_eq!(format_tps(1_234.0), " 1234TPS");
        assert_eq!(format_tps(12.34), "12.34TPS");
        assert_eq!(format_tps(42.8), "42.80TPS");
        assert_eq!(format_tps(1_234.56), " 1235TPS");
        assert_eq!(format_tps(0.123_456), "0.123TPS");
        assert_eq!(format_tps(12_345.6), "12346TPS");
        assert_eq!(format_tps(9_999.9), "10000TPS");
        assert_eq!(format_tps(-5.0), "0.000TPS");
        assert_eq!(format_tps(f64::INFINITY), "0.000TPS");
        assert_eq!(format_tps(1_000_000.0), "99999TPS");

        for value in [0.0, 123.0, 1_234.0, 12.34, 42.8, 9_999.9, 99_999.0] {
            let meter = format_tps(value);
            let numeric = meter.strip_suffix("TPS").unwrap();
            assert_eq!(numeric.len(), 5, "{meter}");
        }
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
    fn selection_copies_wide_characters_without_padding() {
        let theme = Theme::from(&Config::default());
        let area = Rect::new(0, 0, 10, 1);
        for (start, end, expected) in [(0, 5, "界a界"), (1, 3, "界a"), (4, 5, "界")] {
            let mut buffer = Buffer::empty(area);
            buffer.set_string(0, 0, "界a界", Style::default());
            let mut selection = ChatSelection::new(ChatPosition {
                row: 0,
                column: start,
            });
            selection.update_focus(ChatPosition {
                row: 0,
                column: end,
            });
            assert_eq!(
                apply_chat_selection(&mut buffer, area, 0, &selection, &theme).as_deref(),
                Some(expected)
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
                images: Vec::new(),
                id: String::new(),
                is_error: false,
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
        assert!(row(&terminal, 4).ends_with("0.1s"));
        assert!(!row(&terminal, 4).contains("0.1s/"));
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
    fn zero_system_timers_are_hidden() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::System {
            name: "session".into(),
            params: "branch".into(),
            body: "Branched at: prompt".into(),
            timing: Timing::new(0, 0),
        }]);
        let backend = TestBackend::new(50, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).contains("session branch"));
        assert!(row(&terminal, 1).contains("Branched at: prompt"));
        assert!(!row(&terminal, 0).contains("0.1s"));
        assert!(!row(&terminal, 1).contains("0.1s"));
    }

    #[test]
    fn tool_and_system_counters_have_right_render_priority() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::ToolCall {
                images: Vec::new(),
                id: String::new(),
                is_error: false,
                name: "bash".into(),
                arguments: r#"{"command":"sleep 1","timeout":5}"#.into(),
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

        assert!(row(&terminal, 0).ends_with("0.1s/5s"));
        assert!(!row(&terminal, 0).contains("(timeout"));
        assert!(row(&terminal, 1).ends_with("1.0s/10.0s"));
    }

    #[test]
    fn queued_tool_calls_render_a_pending_counter() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_0".into(),
            is_error: false,
            name: "bash".into(),
            arguments: r#"{"command":"sleep 1"}"#.into(),
            result: String::new(),
            timing: Timing::new(0, 0),
        }]);
        let backend = TestBackend::new(40, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let line = row(&terminal, 0);
        assert!(line.contains("sleep 1"));
        assert!(line.ends_with("pending"), "{line}");
    }

    #[test]
    fn tool_counter_shows_only_elapsed_without_a_timeout() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: String::new(),
            is_error: false,
            name: "bash".into(),
            arguments: r#"{"command":"pwd"}"#.into(),
            result: "done".into(),
            timing: Timing::new(1_200, 1_200),
        }]);
        let backend = TestBackend::new(30, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 0).ends_with("1.2s"));
        assert!(!row(&terminal, 0).contains("(timeout"));
    }

    #[test]
    fn narrow_chat_drops_both_user_insets_to_keep_text_visible() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::User("ab".into())]);
        let mut terminal = Terminal::new(TestBackend::new(2, 6)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 0), "ab");
    }

    #[test]
    fn narrow_chat_clamps_counters_without_panicking() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: String::new(),
            name: "read".into(),
            arguments: "src/main.rs".into(),
            result: "done".into(),
            is_error: false,
            timing: Timing::new(100, 100),
        }]);
        let backend = TestBackend::new(4, 6);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(app.chat_layout.lines[0].height, 1);
        assert_eq!(row(&terminal, 0).chars().count(), 4);
    }

    #[test]
    fn duration_format_is_always_in_tenths_of_seconds() {
        assert_eq!(
            crate::blocks::format_duration(std::time::Duration::ZERO),
            "0.1s"
        );
        assert_eq!(
            crate::blocks::format_duration(std::time::Duration::from_millis(1_234)),
            "1.2s"
        );
        assert_eq!(
            crate::blocks::format_duration(std::time::Duration::from_secs(61)),
            "61.0s"
        );
        assert_eq!(
            crate::blocks::format_duration(std::time::Duration::from_secs(3_600)),
            "3600.0s"
        );
        assert_eq!(
            crate::blocks::format_duration(std::time::Duration::from_secs(7_380)),
            "7380.0s"
        );
    }

    #[test]
    fn cache_miss_summary_fits_in_one_header_line() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::System {
            name: "cache".into(),
            params: "miss | 2k prompt tokens re-billed (~$0.004)".into(),
            body: String::new(),
            timing: Timing::new(0, 0),
        }]);
        let backend = TestBackend::new(70, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).contains("cache miss | 2k prompt tokens re-billed (~$0.004)"));
        assert_eq!(app.chat_layout.total_height, 1);
    }

    #[test]
    fn collapsed_headers_ellipsize_and_expanded_tools_wrap_fully() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: String::new(),
            is_error: false,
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
        let all = (0..8)
            .map(|y| row(&terminal, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("many"));
        assert!(all.contains("arguments"));
        assert!(all.contains("expanded result"));
    }

    #[test]
    fn view_image_heading_is_a_bold_star_and_expansion_renders_ascii_art() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let mut png = Vec::new();
        let image = image::RgbImage::from_fn(16, 8, |x, y| {
            if (x + y) % 2 == 0 {
                image::Rgb([255, 0, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        });
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
        app.set_chat(vec![ChatItem::ToolCall {
            images: vec![crate::images::ImageBlock::new("image/png", encoded)],
            id: "call_1".into(),
            is_error: false,
            name: "view_image".into(),
            arguments: r#"{"path":"screens/shot.png"}"#.into(),
            result: "Image: 16x8".into(),
            timing: Timing::new(1, 1),
        }]);
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 0).trim_end(), "* screens/shot.png");
        assert!(
            terminal
                .backend()
                .buffer()
                .cell((0, 0))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            !terminal
                .backend()
                .buffer()
                .cell((2, 0))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(app.chat_layout.total_height, 1);

        app.show_tool_content = true;
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(
            app.chat_layout.total_height > 1,
            "expanded image should occupy ascii rows"
        );
        let all = (0..10)
            .map(|y| row(&terminal, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!all.contains("[image 1:"), "{all}");
        assert!(
            (1..10).any(|y| !row(&terminal, y).trim().is_empty()),
            "no ascii art rendered: {all}"
        );
        let buffer = terminal.backend().buffer();
        let mut shaded = false;
        let mut colored = false;
        for y in 0..10 {
            for x in 0..40 {
                let cell = buffer.cell((x, y)).unwrap();
                if "█▓▒░".contains(cell.symbol()) {
                    shaded = true;
                }
                if cell.fg != theme.fg && cell.symbol().trim() != "" {
                    colored = true;
                }
            }
        }
        assert!(shaded, "expected unicode shade blocks: {all}");
        assert!(colored, "expected colored image spans: {all}");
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

    /// Screen row of a chat row.
    fn area_row(app: &App, row: usize) -> u16 {
        app.chat_area.y + (row - app.chat_visible_start) as u16
    }

    /// Cells of the visible chat, in reading order, paired with the chat
    /// position that points at them.
    fn chat_cells(
        terminal: &Terminal<TestBackend>,
        app: &App,
        area: Rect,
    ) -> (String, Vec<ChatPosition>) {
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        let mut positions = Vec::new();
        for offset in 0..area.height {
            let y = area.y + offset;
            let cells = (area.x..area.x + area.width)
                .map(|x| buffer.cell((x, y)).unwrap().symbol().to_owned())
                .collect::<Vec<_>>();
            let length = cells
                .iter()
                .rposition(|symbol| !symbol.trim().is_empty())
                .map_or(0, |index| index + 1);
            for (column, symbol) in cells.into_iter().enumerate().take(length) {
                text.push_str(&symbol);
                positions.push(ChatPosition {
                    row: app.chat_visible_start + offset as usize,
                    column,
                });
            }
        }
        (text, positions)
    }

    /// Checks that every on-screen cell of `url` is an underlined link that
    /// resolves to `url`, and that the cells around it are not links.
    fn assert_url_cells(
        terminal: &Terminal<TestBackend>,
        app: &App,
        theme: &Theme,
        text: &str,
        positions: &[ChatPosition],
        url: &str,
    ) {
        let start = text.find(url).expect("the url is on screen");
        let buffer = terminal.backend().buffer();
        for (index, position) in positions[start..start + url.len()].iter().enumerate() {
            assert_eq!(
                link_at(app, *position).as_deref(),
                Some(url),
                "cell {} of {text:?}",
                start + index
            );
            let cell = buffer
                .cell((
                    app.chat_area.x + position.column as u16,
                    area_row(app, position.row),
                ))
                .unwrap();
            assert!(cell.modifier.contains(Modifier::UNDERLINED));
            assert_eq!(cell.fg, theme.accent);
        }
        let before = start.checked_sub(1).map(|index| positions[index]);
        assert!(before.is_none_or(|position| link_at(app, position).is_none()));
        let after = positions.get(start + url.len()).copied();
        assert!(after.is_none_or(|position| link_at(app, position).is_none()));
    }

    #[test]
    fn links_under_the_pointer_follow_wrapped_urls() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let url = "https://example.com/docs/guide";
        app.set_chat(vec![ChatItem::Assistant(format!("read {url} for details"))]);
        let mut terminal = Terminal::new(TestBackend::new(22, 10)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let (text, positions) = chat_cells(&terminal, &app, app.chat_area);
        assert_eq!(text.matches("https").count(), 1, "url drawn once: {text}");
        let start = text.find(url).expect("the url is on screen");
        // The url is wider than the chat, so it wraps onto another row.
        assert!(
            positions[start..start + url.len()]
                .iter()
                .any(|position| position.row > positions[start].row)
        );
        assert_url_cells(&terminal, &app, &theme, &text, &positions, url);
    }

    #[test]
    fn both_cells_of_a_wide_link_are_clickable_but_not_the_following_space() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let url = "https://example.com";
        app.set_chat(vec![ChatItem::Assistant(format!("[界]({url}) next"))]);
        let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        for column in 0..2 {
            assert_eq!(
                link_at(&app, ChatPosition { row: 0, column }).as_deref(),
                Some(url)
            );
        }
        assert_eq!(link_at(&app, ChatPosition { row: 0, column: 2 }), None);
    }

    #[test]
    fn links_after_the_first_255_keep_their_own_destinations() {
        let theme = Theme::from(&Config::default());
        let text = (0..256)
            .map(|i| format!("[x](https://example.com/{i})"))
            .collect::<String>();
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Assistant(text)]);
        let mut terminal = Terminal::new(TestBackend::new(256, 5)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(
            link_at(
                &app,
                ChatPosition {
                    row: 0,
                    column: 255
                }
            )
            .as_deref(),
            Some("https://example.com/255")
        );
    }

    #[test]
    fn sticky_prompt_does_not_activate_the_tool_or_link_it_covers() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.show_tool_content = true;
        app.set_chat(vec![
            ChatItem::User("prompt\ncontinued".into()),
            ChatItem::System {
                name: "aside".into(),
                params: "question".into(),
                body: "[answer](https://example.com)".into(),
                timing: Timing::new(0, 0),
            },
        ]);
        let mut terminal = Terminal::new(TestBackend::new(30, 4)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(app.chat_layout.user_prompts[0].end, 2);
        assert!(row(&terminal, 0).contains("> prompt"));
        assert_eq!(tool_index_at_row(&app, app.chat_visible_start), None);
        assert_eq!(
            link_at(
                &app,
                ChatPosition {
                    row: app.chat_visible_start,
                    column: 1
                }
            ),
            None
        );
    }

    #[test]
    fn ctrl_click_opens_the_url_under_the_pointer() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let url = "https://example.com/docs";
        app.set_chat(vec![ChatItem::Assistant(format!("read {url}"))]);
        let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let (text, positions) = chat_cells(&terminal, &app, app.chat_area);
        let position = positions[text.find(url).expect("the url is on screen")];
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: position.column as u16,
            row: area_row(&app, position.row),
            modifiers: KeyModifiers::CONTROL,
        }));
        assert_eq!(app.take_action(), Some(AppAction::OpenUrl(url.into())));
        assert!(app.chat_selection.is_none());
        assert_eq!(app.take_action(), None);
    }

    #[test]
    fn relative_links_stay_inert() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Assistant("[guide](docs/guide.md)".into())]);
        let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let (text, positions) = chat_cells(&terminal, &app, app.chat_area);
        let position = positions[text.find("guide").expect("the link is on screen")];
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: position.column as u16,
            row: area_row(&app, position.row),
            modifiers: KeyModifiers::CONTROL,
        }));
        assert_eq!(app.take_action(), None);
        assert!(app.chat_selection.is_some());
    }

    #[test]
    fn links_under_the_pointer_use_the_user_block_inset() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        let url = "https://example.com";
        app.set_chat(vec![ChatItem::User(format!("open {url}"))]);
        let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let (text, positions) = chat_cells(&terminal, &app, app.chat_area);
        assert_url_cells(&terminal, &app, &theme, &text, &positions, url);
    }

    #[test]
    fn wide_tables_shrink_to_the_chat_width() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Assistant(
            "| Name | Notes |\n| --- | --- |\n| alpha | a long description that overflows |".into(),
        )]);
        let mut terminal = Terminal::new(TestBackend::new(30, 12)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let area = app.chat_area;
        let rows = (0..area.height)
            .map(|offset| row(&terminal, area.y + offset))
            .filter(|line| line.trim_start().starts_with('|'))
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3, "{rows:?}");
        for line in &rows {
            let line = line.trim_end();
            assert!(line.ends_with('|'), "{line:?}");
            assert!(line.width() <= area.width as usize, "{line:?}");
        }
        assert!(rows[2].contains('…'), "{rows:?}");
    }

    #[test]
    fn links_under_the_pointer_ignore_plain_text() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Assistant("no links here".into())]);
        let mut terminal = Terminal::new(TestBackend::new(30, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let (_, positions) = chat_cells(&terminal, &app, app.chat_area);
        assert!(
            positions
                .iter()
                .all(|position| link_at(&app, *position).is_none())
        );
    }

    #[test]
    fn ctrl_click_on_plain_text_still_selects() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Assistant("no links here".into())]);
        let mut terminal = Terminal::new(TestBackend::new(30, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 0,
            modifiers: KeyModifiers::CONTROL,
        }));
        assert!(app.chat_selection.is_some());
        assert_eq!(app.take_action(), None);
    }

    #[test]
    fn clicking_below_chat_does_not_toggle_a_tool_on_the_bottom_row() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: "tool".into(),
            is_error: false,
            name: "bash".into(),
            arguments: "arguments".into(),
            result: "result".into(),
            timing: Timing::new(0, 0),
        }]);
        let mut terminal = Terminal::new(TestBackend::new(40, 3)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_event(Event::Mouse(MouseEvent {
                kind,
                column: 2,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }));
        }
        assert!(!app.tool_content_expanded(0));
    }

    #[test]
    fn tool_results_are_collapsed_by_default_and_expand_with_ctrl_o() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: String::new(),
            is_error: false,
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
        assert!(row(&terminal, 0).starts_with("$ cargo test"));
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
    fn clicking_one_tool_toggles_only_it_and_ctrl_o_applies_globally() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "first".into(),
                is_error: false,
                name: "bash".into(),
                arguments: "first".into(),
                result: "first output".into(),
                timing: Timing::new(100, 100),
            },
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "second".into(),
                is_error: false,
                name: "bash".into(),
                arguments: "second".into(),
                result: "second output".into(),
                timing: Timing::new(100, 100),
            },
        ]);
        let backend = TestBackend::new(50, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_event(Event::Mouse(MouseEvent {
                kind,
                column: 2,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }));
        }
        assert!(app.tool_content_expanded(0));
        assert!(!app.tool_content_expanded(1));
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 1).trim(), "first output");
        assert!(row(&terminal, 2).starts_with("$ second"));
        assert!(!row(&terminal, 3).contains("second output"));

        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        )));
        assert!(app.tool_content_expanded(0));
        assert!(app.tool_content_expanded(1));

        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_event(Event::Mouse(MouseEvent {
                kind,
                column: 2,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }));
        }
        assert!(!app.tool_content_expanded(0));
        assert!(app.tool_content_expanded(1));
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(!row(&terminal, 1).contains("first output"));
        assert!(row(&terminal, 1).starts_with("$ second"));
        assert_eq!(row(&terminal, 2).trim(), "second output");

        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        )));
        assert!(!app.tool_content_expanded(0));
        assert!(!app.tool_content_expanded(1));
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
                images: Vec::new(),
                id: String::new(),
                is_error: false,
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
    fn user_prompt_preserves_explicit_newlines() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::User(
            "first
second
third"
                .into(),
        )]);
        let backend = TestBackend::new(40, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 0).trim(), "first");
        assert_eq!(row(&terminal, 1).trim(), "second");
        assert_eq!(row(&terminal, 2).trim(), "third");
        for y in 0..3 {
            assert_eq!(
                terminal.backend().buffer().cell((0, y)).unwrap().bg,
                theme.user_bg
            );
        }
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
            ChatItem::Thinking(crate::chat::Thinking::new("reasoning")),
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
    fn image_attachments_render_markers() {
        let theme = Theme::from(&Config::default());
        let image = crate::images::ImageBlock::new("image/png", "QUJD");
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::UserWithImages {
                text: "what is this?".into(),
                images: vec![image.clone()],
            },
            ChatItem::ToolCall {
                id: "call_1".into(),
                name: "mcp__screen__capture".into(),
                arguments: "{}".into(),
                result: "captured".into(),
                images: vec![image],
                is_error: false,
                timing: Timing::new(1, 1),
            },
        ]);
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let screen = (0..10)
            .map(|y| row(&terminal, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("[image 1: image/png"));
        assert!(screen.contains("what is this?"));
    }

    #[test]
    fn hidden_thinking_traces_are_not_rendered() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Thinking(crate::chat::Thinking::new(
            "secret reasoning",
        ))]);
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
    fn branch_view_lists_user_prompts() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut session = crate::session::SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("first prompt".into()))
            .unwrap();
        session
            .append_message(ChatItem::Assistant("reply".into()))
            .unwrap();
        session
            .append_message(ChatItem::User("second prompt".into()))
            .unwrap();

        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.install_session(session);
        run_command(&mut app, "branch");
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).contains("branch at prompt"));
        assert!(row(&terminal, 1).contains("first prompt"));
        assert!(row(&terminal, 2).contains("second prompt"));
        assert!(row(&terminal, 6).contains("enter branch"));
        assert!(row(&terminal, 8).contains("TPS"));
        assert!(row(&terminal, 9).starts_with("> "));
    }

    #[test]
    fn session_view_lists_saved_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut saved = crate::session::SessionManager::new(&cwd, Some(&sessions), true);
        saved
            .append_message(ChatItem::User("saved prompt".into()))
            .unwrap();
        saved.set_name("saved session").unwrap();

        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.session = crate::session::SessionManager::new(&cwd, Some(&sessions), true);
        app.open_session_picker(false);
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).contains("resume session (current folder)"));
        assert!(row(&terminal, 1).contains("saved session"));
        assert!(row(&terminal, 1).contains("1 msgs"));
        assert!(row(&terminal, 6).contains("enter resume"));
        assert!(row(&terminal, 8).contains("TPS"));
        assert!(row(&terminal, 9).starts_with("> "));
    }

    #[test]
    fn modal_text_inputs_use_block_cursor() {
        let theme = Theme::from(&Config::default());
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        run_command(&mut app, "providers");
        let selected = app
            .provider_view
            .as_ref()
            .unwrap()
            .statuses
            .iter()
            .position(|provider| provider.id == "opencode-go")
            .unwrap();
        app.provider_view.as_mut().unwrap().selected = selected;
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        app.handle_event(Event::Paste("abc".into()));
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let y = (0..10)
            .find(|y| row(&terminal, *y).contains("api key: ***"))
            .unwrap();
        let x = "api key: ***".len() as u16;
        assert_eq!(
            terminal.backend().buffer().cell((x, y)).unwrap().bg,
            theme.cursor
        );

        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        app.install_session(crate::session::SessionManager::in_memory(directory.path()));
        run_command(&mut app, "mcp");
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
        )));
        app.handle_event(Event::Paste("demo".into()));
        let backend = TestBackend::new(70, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer().cell((18, 1)).unwrap().bg,
            theme.cursor
        );
    }

    #[test]
    fn long_login_fields_show_the_end_and_keep_validation_feedback_visible() {
        let directory = tempfile::tempdir().unwrap();
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        run_command(&mut app, "providers");
        let view = app.provider_view.as_mut().unwrap();
        view.entering_base_url = true;
        view.input = Some(format!("{}終/last", "a".repeat(65_536)));
        view.message = Some("Invalid Bifrost URL".into());
        let mut terminal = Terminal::new(TestBackend::new(36, 10)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 1).contains("Invalid Bifrost URL"));
        assert!(row(&terminal, 5).contains("/last"));
        assert_eq!(
            terminal.backend().buffer().cell((35, 5)).unwrap().bg,
            theme.cursor
        );
    }

    #[test]
    fn providers_view_lists_status_and_login_input() {
        let directory = tempfile::tempdir().unwrap();
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        run_command(&mut app, "providers");

        let backend = TestBackend::new(60, 11);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 0).trim(), "providers (7)");
        assert!(row(&terminal, 1).contains("Abliteration"));
        assert!(row(&terminal, 2).contains("Bifrost"));
        assert!(row(&terminal, 3).contains("OpenAI"));
        assert!(row(&terminal, 4).contains("OpenAI Plan"));
        assert!(row(&terminal, 5).contains("OpenCode Go"));
        assert!(row(&terminal, 7).contains("refresh"));
        assert!(row(&terminal, 9).contains("TPS"));
        assert!(row(&terminal, 10).starts_with("> "));

        // The list scrolls to keep the selected local provider visible.
        app.provider_view.as_mut().unwrap().selected = 6;
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 5).contains("llama.cpp"));

        app.provider_view.as_mut().unwrap().selected = 2;
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        app.handle_event(Event::Paste("secret".into()));
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(row(&terminal, 6).contains("api key: ******"));
        assert!(row(&terminal, 7).contains("enter save"));
    }

    #[test]
    fn mcp_view_lists_servers_and_details() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("mcp.json"),
            r#"{
  "mcpServers": {
    "docs": {
      "url": "https://example.com/mcp",
      "description": "Product docs",
      "enabled": false
    }
  }
}"#,
        )
        .unwrap();
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        app.install_session(crate::session::SessionManager::in_memory(directory.path()));
        run_command(&mut app, "mcp");

        let backend = TestBackend::new(70, 13);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let screen_rows = |terminal: &Terminal<TestBackend>| {
            (0..13)
                .map(|y| row(terminal, y))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(row(&terminal, 0).trim(), "mcp (1)");
        assert!(row(&terminal, 1).contains("docs"));
        assert!(row(&terminal, 1).contains("disabled"));
        assert!(screen_rows(&terminal).contains("login"));

        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 0).trim(), "mcp / docs");
        let screen = screen_rows(&terminal);
        assert!(screen.contains("disabled"));
        assert!(screen.contains("https://example.com/mcp"));
        assert!(screen.contains("exposure"));
        assert!(screen.contains("Product docs"));
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)));
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert!(screen_rows(&terminal).contains("tools (0)"));

        for code in [KeyCode::Char('t'), KeyCode::End, KeyCode::Char('x')] {
            app.handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        }
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 0).trim(), "mcp / docs / tools (0)");
        let picker_screen = screen_rows(&terminal);
        assert!(picker_screen.contains("no MCP tools reported"));
        assert!(picker_screen.contains("esc back"));
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 0).trim(), "mcp / docs");

        app.mcp_view.as_mut().unwrap().detail = false;
        app.mcp_view.as_mut().unwrap().login = Some(crate::app::McpLogin {
            server: "docs".into(),
            url: Some("https://example.com/authorize?state=abc".into()),
            input: Some("http://127.0.0.1:9999/callback?code=x".into()),
        });
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let login_screen = screen_rows(&terminal);
        assert!(login_screen.contains("mcp / docs — sign in"));
        assert!(login_screen.contains("https://example.com/authorize?state=abc"));
        assert!(login_screen.contains("submit redirect URL"));
        assert!(login_screen.contains("code=x"));

        let view = app.mcp_view.as_mut().unwrap();
        view.login = None;
        view.add = Some(crate::app::McpAddForm {
            name: "demo".into(),
            ..Default::default()
        });
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let add_screen = screen_rows(&terminal);
        assert!(add_screen.contains("mcp / add server"));
        assert!(add_screen.contains("name *"));
        assert!(add_screen.contains("demo"));
        assert!(add_screen.contains("command *"));
        assert!(add_screen.contains("up/down move"));
    }

    #[test]
    fn tree_view_shows_session_entries_and_uses_menu_selection() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut session = crate::session::SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("first prompt".into()))
            .unwrap();
        session
            .append_message(ChatItem::Assistant("answer".into()))
            .unwrap();
        session
            .append_message(ChatItem::User("second prompt".into()))
            .unwrap();

        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.install_session(session);
        run_command(&mut app, "tree");
        let backend = TestBackend::new(60, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).contains("Session Tree (3/3)"));
        assert!(row(&terminal, 1).contains("user: first prompt"));
        assert!(row(&terminal, 2).contains("assistant: answer"));
        assert!(row(&terminal, 3).contains("user: second prompt"));
        assert_eq!(
            terminal.backend().buffer().cell((0, 3)).unwrap().bg,
            theme.menu_selection
        );
        assert!(
            terminal
                .backend()
                .buffer()
                .cell((10, 3))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            !terminal
                .backend()
                .buffer()
                .cell((10, 2))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD)
        );
        assert!(row(&terminal, 6).contains("TPS"));
        assert!(row(&terminal, 7).starts_with("> "));
    }

    #[test]
    fn tree_view_draws_connectors_and_the_active_path() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut session = crate::session::SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("root".into()))
            .unwrap();
        session
            .append_message(ChatItem::Assistant("root answer".into()))
            .unwrap();
        let root = session.tree().remove(0).entry.id;
        session.branch_at(&root).unwrap();
        session
            .append_message(ChatItem::User("fork".into()))
            .unwrap();
        session
            .append_message(ChatItem::Assistant("fork answer".into()))
            .unwrap();

        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.install_session(session);
        run_command(&mut app, "tree");
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).contains("Session Tree (3/4)"));
        assert!(row(&terminal, 1).contains("user: root"));
        assert!(row(&terminal, 2).contains("├⊟"));
        assert!(row(&terminal, 2).contains("• user: fork"));
        assert!(row(&terminal, 3).contains("│"));
        assert!(row(&terminal, 3).contains("• assistant: fork answer"));
        assert!(row(&terminal, 4).contains("└─"));
        assert!(row(&terminal, 4).contains("assistant: root answer"));
    }

    #[test]
    fn command_menu_appears_and_disappears_with_filter() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::ALT,
        )));
        app.handle_event(Event::Paste("tr".into()));
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 7).trim(), "commands");
        let commands_header = terminal.backend().buffer().cell((0, 7)).unwrap();
        assert_eq!(commands_header.fg, theme.fg);
        assert_eq!(commands_header.bg, theme.status_bg);
        assert!(row(&terminal, 8).contains("tree"));
        assert!(row(&terminal, 8).contains("Browse the session tree"));
        assert_eq!(
            terminal.backend().buffer().cell((0, 8)).unwrap().bg,
            theme.menu_selection
        );
        assert_eq!(
            terminal.backend().buffer().cell((2, 8)).unwrap().fg,
            theme.menu_command
        );
        assert_eq!(
            terminal.backend().buffer().cell((9, 8)).unwrap().fg,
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
        assert!(row(&terminal, 8).contains("No matching commands"));
    }

    #[test]
    fn command_menu_aligns_names_and_descriptions_in_two_columns() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::ALT,
        )));
        let backend = TestBackend::new(50, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let branch = row(&terminal, 4);
        let clear = row(&terminal, 5);
        assert!(branch.contains("branch"));
        assert!(clear.contains("clear"));
        assert_eq!(
            branch.find("Branch at an earlier prompt"),
            clear.find("Start a new root in this session")
        );
    }

    #[test]
    fn ellipsis_does_not_skip_wide_text_to_fit_a_later_span() {
        let line = Line::from(vec![Span::raw("a界"), Span::raw("tail")]);
        let shortened = ellipsize_line(line, 5, Color::Gray);
        assert_eq!(shortened.to_string(), "a...");
    }

    #[test]
    fn short_terminal_keeps_menu_selection_status_and_prompt_visible() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('/'),
            KeyModifiers::NONE,
        )));
        let mut terminal = Terminal::new(TestBackend::new(40, 3)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).contains("aside"));
        assert!(row(&terminal, 1).contains("TPS"));
        assert!(row(&terminal, 2).starts_with("> /"));
    }

    #[test]
    fn hiding_the_chat_does_not_reset_its_scroll_position() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::User("prompt".into()),
            ChatItem::Assistant("line\n\n".repeat(20)),
        ]);
        let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        app.chat_scroll.scroll_to(2);
        terminal.backend_mut().resize(40, 2);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        terminal.backend_mut().resize(40, 8);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(app.chat_scroll.top(), 2);
        assert_eq!(app.chat_layout.user_prompts.len(), 1);
    }

    #[test]
    fn command_menu_shows_up_to_ten_items() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::ALT,
        )));
        let backend = TestBackend::new(40, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 2).trim(), "commands");
        assert!(row(&terminal, 3).contains("aside"));
        assert!(row(&terminal, 9).contains("mcp"));
        assert!(row(&terminal, 12).contains("new"));
        assert!(!row(&terminal, 14).contains("resume"));
    }

    #[test]
    fn argument_menu_renders_subcommands_with_descriptions() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/goal ".into()));
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let screen = (0..12)
            .map(|y| row(&terminal, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("arguments"));
        assert!(screen.contains("status"));
        assert!(screen.contains("Pause the goal evaluation loop"));
        assert!(screen.contains("<goal>"));
    }

    #[test]
    fn at_mention_opens_the_file_menu() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("src")).unwrap();
        std::fs::write(directory.path().join("src/main.rs"), "").unwrap();

        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.install_session(crate::session::SessionManager::in_memory(directory.path()));
        app.handle_event(Event::Paste("@src/ma".into()));
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 7).trim(), "files");
        assert!(row(&terminal, 8).contains("main.rs  src/main.rs"));
        let label = terminal.backend().buffer().cell((2, 8)).unwrap();
        assert_eq!(label.fg, theme.menu_command);
        assert_eq!(label.bg, theme.menu_selection);
    }

    #[test]
    fn hidden_context_items_are_not_rendered() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::User("visible prompt".into()),
            ChatItem::Context("synthetic goal prompt".into()),
            ChatItem::Assistant("answer".into()),
        ]);
        let backend = TestBackend::new(60, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        let screen = (0..8)
            .map(|y| row(&terminal, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("visible prompt"));
        assert!(screen.contains("answer"));
        assert!(!screen.contains("synthetic goal prompt"));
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
    fn prompt_line_highlight_breaks_at_newlines_not_visual_wraps() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("abcdefghi\njk".into()));
        let backend = TestBackend::new(10, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let rows = (0..10).map(|y| row(&terminal, y)).collect::<Vec<_>>();
        let first = rows
            .iter()
            .position(|line| line.starts_with("> "))
            .expect("prompt row");
        assert!(rows[first].starts_with("> abcdefgh"));
        assert!(rows[first + 1].starts_with("  i"));
        assert!(rows[first + 2].starts_with("  jk"));

        // Cursor is on the second typed line: only that row is highlighted.
        assert_eq!(
            terminal
                .backend()
                .buffer()
                .cell((2, first as u16))
                .unwrap()
                .bg,
            theme.bg
        );
        assert_eq!(
            terminal
                .backend()
                .buffer()
                .cell((2, first as u16 + 1))
                .unwrap()
                .bg,
            theme.bg
        );
        for x in 2..4 {
            assert_eq!(
                terminal
                    .backend()
                    .buffer()
                    .cell((x, first as u16 + 2))
                    .unwrap()
                    .bg,
                theme.line_highlight
            );
        }

        // Moving to the first typed line highlights both of its wrapped rows.
        app.editor.set_cursor(0);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        for x in 3..10 {
            assert_eq!(
                terminal
                    .backend()
                    .buffer()
                    .cell((x, first as u16))
                    .unwrap()
                    .bg,
                theme.line_highlight
            );
        }
        assert_eq!(
            terminal
                .backend()
                .buffer()
                .cell((2, first as u16 + 1))
                .unwrap()
                .bg,
            theme.line_highlight
        );
        for x in 2..4 {
            assert_eq!(
                terminal
                    .backend()
                    .buffer()
                    .cell((x, first as u16 + 2))
                    .unwrap()
                    .bg,
                theme.bg
            );
        }
    }

    #[test]
    fn multiline_prompt_highlights_the_whole_empty_cursor_line() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("first line\n".into()));
        let backend = TestBackend::new(20, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 6).starts_with("> first"));
        assert!(row(&terminal, 7).starts_with("  "));
        for x in 0..2 {
            assert_eq!(
                terminal.backend().buffer().cell((x, 7)).unwrap().bg,
                theme.bg
            );
        }
        assert_eq!(
            terminal.backend().buffer().cell((2, 7)).unwrap().bg,
            theme.cursor
        );
        for x in 3..20 {
            assert_eq!(
                terminal.backend().buffer().cell((x, 7)).unwrap().bg,
                theme.line_highlight
            );
        }
    }

    #[test]
    fn prompt_cursor_stays_solid_inside_a_line() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_cursor_blink(false);
        app.editor.set_text("abc");
        app.editor.set_cursor(1);
        let backend = TestBackend::new(20, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer().cell((3, 5)).unwrap().bg,
            theme.cursor
        );

        app.editor.set_cursor(3);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_ne!(
            terminal.backend().buffer().cell((5, 5)).unwrap().bg,
            theme.cursor
        );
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
    fn errors_without_timing_do_not_render_a_counter() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Error {
            source: "provider".into(),
            body: "failed without timing".into(),
            timing: Timing::new(0, 0),
        }]);
        let backend = TestBackend::new(60, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).starts_with("error provider"));
        assert!(row(&terminal, 1).contains("failed without timing"));
        assert!(!row(&terminal, 0).contains("0.1s"));
        assert!(!row(&terminal, 1).contains("0.1s"));
    }

    #[test]
    fn provider_http_error_has_status_header_and_json_body() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::Error {
            source: "provider returned 429".into(),
            body: "{\"error\":{\"message\":\"Rate limited\"}}".into(),
            timing: Timing::new(0, 0),
        }]);
        let backend = TestBackend::new(70, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).starts_with("error provider returned 429"));
        assert!(row(&terminal, 1).contains("{\"error\":{\"message\":\"Rate limited\"}}"));
    }

    #[test]
    fn expanded_bash_output_renders_newlines_as_rows() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.show_tool_content = true;
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"printf 'one\ntwo'"}"#.into(),
            result: "one\ntwo\n".into(),
            is_error: false,
            timing: Timing::new(10, 10),
        }]);
        let backend = TestBackend::new(40, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).starts_with("$ printf 'one"));
        assert_eq!(row(&terminal, 1).trim_end(), "  two'");
        assert_eq!(row(&terminal, 2).trim_end(), "one");
        assert_eq!(row(&terminal, 3).trim_end(), "two");
        assert!(row(&terminal, 4).trim().is_empty());
    }

    #[test]
    fn expanded_tool_output_shows_only_the_last_fifteen_lines() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.show_tool_content = true;
        let result = (0..20)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"print lines"}"#.into(),
            result,
            is_error: false,
            timing: Timing::new(10, 10),
        }]);
        let backend = TestBackend::new(40, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).starts_with("$ print lines"));
        assert_eq!(row(&terminal, 1).trim(), "... (5 earlier lines)");
        assert_eq!(row(&terminal, 2).trim(), "line 5");
        assert_eq!(row(&terminal, 16).trim(), "line 19");
        assert!(row(&terminal, 17).starts_with("  new"));
        assert!(row(&terminal, 18).contains("TPS"));
        assert!(row(&terminal, 19).starts_with("> "));
    }

    #[test]
    fn bash_tool_uses_command_heading_and_error_background() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_1".into(),
                name: "bash".into(),
                arguments: r#"{"command":"printf hi"}"#.into(),
                result: "hi".into(),
                is_error: false,
                timing: Timing::new(10, 10),
            },
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_2".into(),
                name: "bash".into(),
                arguments: r#"{"command":"exit 2"}"#.into(),
                result: "Command exited with code 2".into(),
                is_error: true,
                timing: Timing::new(10, 10),
            },
        ]);
        let backend = TestBackend::new(50, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).starts_with("$ printf hi"));
        assert!(row(&terminal, 1).starts_with("$ exit 2"));
        assert_eq!(
            terminal.backend().buffer().cell((0, 0)).unwrap().bg,
            theme.tool_bg
        );
        assert_eq!(
            terminal.backend().buffer().cell((0, 1)).unwrap().bg,
            theme.err_bg
        );
    }

    #[test]
    fn tool_backgrounds_distinguish_pending_running_and_finished_calls() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.show_tool_content = true;
        app.set_chat(vec![
            // Queued behind the provider response: orange.
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_0".into(),
                name: "bash".into(),
                arguments: r#"{"command":"sleep 1"}"#.into(),
                result: String::new(),
                is_error: false,
                timing: Timing::new(0, 0),
            },
            // Running with streamed output: yellow.
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_1".into(),
                name: "bash".into(),
                arguments: r#"{"command":"tail -f log"}"#.into(),
                result: "partial streamed output".into(),
                is_error: false,
                timing: Timing::new(500, 0),
            },
            // Finished without output: green.
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_2".into(),
                name: "bash".into(),
                arguments: r#"{"command":"true"}"#.into(),
                result: String::new(),
                is_error: false,
                timing: Timing::new(500, 500),
            },
            // Failed: red.
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_3".into(),
                name: "bash".into(),
                arguments: r#"{"command":"exit 1"}"#.into(),
                result: "Command exited with code 1".into(),
                is_error: true,
                timing: Timing::new(500, 500),
            },
        ]);
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).ends_with("pending"));
        assert!(row(&terminal, 2).contains("partial streamed output"));
        let expected = [
            theme.tool_pending_bg,
            theme.tool_running_bg,
            theme.tool_running_bg,
            theme.tool_bg,
            theme.err_bg,
            theme.err_bg,
        ];
        for (y, background) in expected.into_iter().enumerate() {
            let y = y as u16;
            assert_eq!(
                terminal.backend().buffer().cell((0, y)).unwrap().bg,
                background,
                "row {y}: {}",
                row(&terminal, y)
            );
        }
    }

    #[test]
    fn streamed_tool_arguments_render_with_the_pending_background_and_streaming_counter() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.show_tool_content = true;
        app.set_chat(vec![ChatItem::ToolCallStream {
            index: 0,
            id: "call_1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"cargo te"#.into(),
        }]);
        let backend = TestBackend::new(40, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(row(&terminal, 0).contains("$ cargo te"));
        assert!(row(&terminal, 0).ends_with("streaming"));
        assert_eq!(
            terminal.backend().buffer().cell((0, 0)).unwrap().bg,
            theme.tool_pending_bg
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

    #[test]
    fn agent_dispatch_renders_action_target_message_and_no_timer() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_1".into(),
            name: "agent".into(),
            arguments:
                r#"{"action":"message","target":"worker","message":"Check the failing tests"}"#
                    .into(),
            result: r#"{"target":"worker","status":"running","delivered":true}"#.into(),
            is_error: false,
            timing: Timing::new(1_200, 1_200),
        }]);
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 0).trim_end(), "> message worker");
        assert!(
            terminal
                .backend()
                .buffer()
                .cell((0, 0))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD)
        );
        assert!(!row(&terminal, 0).contains("1.2s"));
        assert!(
            row(&terminal, 1).trim().is_empty(),
            "message starts collapsed"
        );

        app.show_tool_content = true;
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 1).trim_end(), "Check the failing tests");
        assert_eq!(
            terminal.backend().buffer().cell((0, 1)).unwrap().fg,
            theme.fg_light
        );
        let all = (0..8)
            .map(|row_index| row(&terminal, row_index))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !all.contains("delivered"),
            "successful agent result JSON is hidden"
        );
    }

    #[test]
    fn agent_spawn_shows_task_name_and_multiline_message_without_timer() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_1".into(),
            name: "agent".into(),
            arguments: r#"{"action":"spawn","task_name":"worker","message":"Investigate auth\nReport findings"}"#.into(),
            result: r#"{"task_name":"worker","status":"running"}"#.into(),
            is_error: false,
            timing: Timing::new(1_200, 1_200),
        }]);
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 0).trim_end(), "> spawn worker");
        assert!(!row(&terminal, 0).contains("1.2s"));
        assert!(
            row(&terminal, 1).trim().is_empty(),
            "message starts collapsed"
        );

        app.show_tool_content = true;
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 1).trim_end(), "Investigate auth");
        assert_eq!(row(&terminal, 2).trim_end(), "Report findings");
        let all = (0..8)
            .map(|row_index| row(&terminal, row_index))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !all.contains("\"status\""),
            "successful agent result JSON is hidden"
        );
    }

    #[test]
    fn agent_list_details_are_shown_when_expanded() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_1".into(),
            name: "agent".into(),
            arguments: r#"{"action":"list"}"#.into(),
            result: r#"{"agents":[{"agent_name":"worker","agent_status":"running"}]}"#.into(),
            is_error: false,
            timing: Timing::new(300, 300),
        }]);
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 0).trim_end(), "> list");
        assert!(row(&terminal, 1).trim().is_empty(), "list starts collapsed");

        app.show_tool_content = true;
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        let expanded = (0..8)
            .map(|row_index| row(&terminal, row_index))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded.contains("worker"), "{expanded}");
        assert!(expanded.contains("running"), "{expanded}");
    }

    #[test]
    fn agent_instant_actions_hide_timers_but_wait_keeps_its_timer() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_1".into(),
                name: "agent".into(),
                arguments: r#"{"action":"stop","target":"worker"}"#.into(),
                result: r#"{"previous_status":"running"}"#.into(),
                is_error: false,
                timing: Timing::new(1_200, 1_200),
            },
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_2".into(),
                name: "agent".into(),
                arguments: r#"{"action":"list"}"#.into(),
                result: r#"{"agents":[]}"#.into(),
                is_error: false,
                timing: Timing::new(1_200, 1_200),
            },
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "call_3".into(),
                name: "agent".into(),
                arguments: r#"{"action":"wait","timeout_ms":10000}"#.into(),
                result: r#"{"timed_out":true}"#.into(),
                is_error: false,
                timing: Timing::new(1_200, 1_200),
            },
        ]);
        let mut terminal = Terminal::new(TestBackend::new(50, 10)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 0).trim_end(), "> stop worker");
        assert!(!row(&terminal, 0).contains("1.2s"));
        assert_eq!(row(&terminal, 1).trim_end(), "> list");
        assert!(!row(&terminal, 1).contains("1.2s"));
        assert!(row(&terminal, 2).starts_with("> wait"));
        assert!(row(&terminal, 2).trim_end().ends_with("1.2s/10s"));
    }

    #[test]
    fn fast_tool_calls_hide_timing_unless_a_budget_is_set() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "fast".into(),
                name: "bash".into(),
                arguments: r#"{"command":"fast"}"#.into(),
                result: "done".into(),
                is_error: false,
                timing: Timing::new(100, 100),
            },
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "budget".into(),
                name: "bash".into(),
                arguments: r#"{"command":"budget","timeout":5}"#.into(),
                result: "done".into(),
                is_error: false,
                timing: Timing::new(100, 100),
            },
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "await".into(),
                name: "bash_background".into(),
                arguments: r#"{"action":"await","handle":"job","timeout":600,"timeout_ms":10000}"#
                    .into(),
                result: r#"{"status":"exited"}"#.into(),
                is_error: false,
                timing: Timing::new(100, 100),
            },
            ChatItem::ToolCall {
                images: Vec::new(),
                id: "slow".into(),
                name: "bash".into(),
                arguments: r#"{"command":"slow"}"#.into(),
                result: "done".into(),
                is_error: false,
                timing: Timing::new(300, 300),
            },
        ]);
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert!(!row(&terminal, 0).contains("0.1s"), "{}", row(&terminal, 0));
        assert!(
            row(&terminal, 1).ends_with("0.1s/5s"),
            "{}",
            row(&terminal, 1)
        );
        assert!(
            row(&terminal, 2).ends_with("0.1s/10s"),
            "{}",
            row(&terminal, 2)
        );
        assert!(row(&terminal, 3).ends_with("0.3s"), "{}", row(&terminal, 3));
    }

    #[test]
    fn background_tool_and_status_use_ampersand_heading() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_1".into(),
            name: "bash_background".into(),
            arguments: r#"{"action":"run","handle":"build","command":"cargo test\necho done"}"#
                .into(),
            result: r#"{"handle":"build","status":"running"}"#.into(),
            is_error: false,
            timing: Timing::new(1_200, 1_200),
        }]);
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 0).trim_end(), "& run build");
        assert!(!row(&terminal, 0).contains("1.2s"));
        assert!(row(&terminal, 1).trim().is_empty());

        app.show_tool_content = true;
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 1).trim_end(), "cargo test");
        assert_eq!(row(&terminal, 2).trim_end(), "echo done");
        let all = (0..8)
            .map(|row_index| row(&terminal, row_index))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !all.contains("\"status\""),
            "successful result JSON is hidden"
        );

        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_2".into(),
            name: "bash_background".into(),
            arguments: r#"{"action":"rerun","handle":"build"}"#.into(),
            result: r#"{"handle":"build","status":"running"}"#.into(),
            is_error: false,
            timing: Timing::new(1_200, 1_200),
        }]);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 0).trim_end(), "& rerun build");
        assert!(row(&terminal, 1).trim().is_empty());

        app.show_tool_content = false;
        app.set_chat(vec![ChatItem::System {
            name: "process list".into(),
            params: "$2 &1 >2".into(),
            body: "&build running 1.2s/5.0s\n\n& (1/64) 1 running\n> (2/4) 2 running".into(),
            timing: Timing::new(0, 0),
        }]);
        let mut terminal = Terminal::new(TestBackend::new(70, 8)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 0).trim_end(), "process list $2 &1 >2");
        assert!(
            terminal
                .backend()
                .buffer()
                .cell((0, 0))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            !terminal
                .backend()
                .buffer()
                .cell((13, 0))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(row(&terminal, 1).trim_end(), "&build running 1.2s/5.0s");

        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: String::new(),
            name: "bash_background".into(),
            arguments: "build exited".into(),
            result: "cargo test passed".into(),
            is_error: false,
            timing: Timing::new(0, 0),
        }]);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 0).trim_end(), "& build exited");
        assert!(row(&terminal, 1).trim().is_empty());
        app.show_tool_content = true;
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 1).trim_end(), "cargo test passed");
    }

    #[test]
    fn agent_status_tool_notice_is_collapsible_while_other_system_messages_are_not() {
        let theme = Theme::from(&Config::default());
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: String::new(),
            name: "agent".into(),
            arguments: "worker completed".into(),
            result: "answer text".into(),
            is_error: false,
            timing: Timing::new(0, 0),
        }]);
        let mut terminal = Terminal::new(TestBackend::new(50, 6)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();

        assert_eq!(row(&terminal, 0).trim_end(), "> worker completed");
        assert!(
            terminal
                .backend()
                .buffer()
                .cell((0, 0))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            row(&terminal, 1).trim().is_empty(),
            "result starts collapsed"
        );

        let click = |app: &mut App| {
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                app.handle_event(Event::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }));
            }
        };
        click(&mut app);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 1).trim_end(), "answer text");

        app.set_chat(vec![ChatItem::System {
            name: "goal".into(),
            params: "status".into(),
            body: "objective text".into(),
            timing: Timing::new(0, 0),
        }]);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 0).trim_end(), "goal status");
        assert_eq!(row(&terminal, 1).trim_end(), "objective text");
        click(&mut app);
        terminal
            .draw(|frame| draw(frame, &mut app, &theme))
            .unwrap();
        assert_eq!(row(&terminal, 1).trim_end(), "objective text");
    }
}
