//! The full-screen picker.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table, TableState};

use crate::library::{self, InstalledApp};
use crate::presence::Presence;

const TOAST_TIME: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Info,
    Ok,
    Warn,
    Err,
}

struct Toast {
    text: String,
    kind: Kind,
    until: Instant,
}

pub struct App {
    steam_root: PathBuf,
    apps: Vec<InstalledApp>,
    visible: Vec<usize>,
    filter: String,
    filter_mode: bool,
    cursor: usize,
    table_state: TableState,
    playing: Option<(u32, String)>,
    include_tools: bool,
    dry_run: bool,
    presence: Presence,
    toast: Option<Toast>,
    page_size: isize,
    pub should_quit: bool,
}

impl App {
    pub fn new(
        apps: Vec<InstalledApp>,
        steam_root: PathBuf,
        include_tools: bool,
        dry_run: bool,
        presence: Presence,
    ) -> Self {
        let mut app = App {
            steam_root,
            apps: Vec::new(),
            visible: Vec::new(),
            filter: String::new(),
            filter_mode: false,
            cursor: 0,
            table_state: TableState::default(),
            playing: None,
            include_tools,
            dry_run,
            presence,
            toast: None,
            page_size: 10,
            should_quit: false,
        };
        app.apps = apps;
        app.refilter();
        app
    }

    pub fn playing_name(&self) -> Option<&str> {
        self.playing.as_ref().map(|(_, name)| name.as_str())
    }

    // ── list handling ────────────────────────────────────────────────────────

    fn refilter(&mut self) {
        let words: Vec<String> = self
            .filter
            .to_lowercase()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        self.visible = self
            .apps
            .iter()
            .enumerate()
            .filter(|(_, app)| {
                if words.is_empty() {
                    return true;
                }
                let haystack = format!("{} {}", app.appid, app.name).to_lowercase();
                words.iter().all(|word| haystack.contains(word))
            })
            .map(|(index, _)| index)
            .collect();

        self.cursor = self.cursor.min(self.visible.len().saturating_sub(1));
        self.sync_selection();
    }

    fn sync_selection(&mut self) {
        if self.visible.is_empty() {
            self.table_state.select(None);
        } else {
            self.table_state.select(Some(self.cursor));
        }
    }

    fn selected_app(&self) -> Option<&InstalledApp> {
        self.visible
            .get(self.cursor)
            .and_then(|index| self.apps.get(*index))
    }

    fn move_cursor(&mut self, delta: isize) {
        if self.visible.is_empty() {
            self.cursor = 0;
            return;
        }
        let last = self.visible.len() as isize - 1;
        self.cursor = (self.cursor as isize + delta).clamp(0, last) as usize;
        self.sync_selection();
    }

    fn reload(&mut self) {
        self.apps = library::installed_apps(&self.steam_root, self.include_tools);
        self.refilter();
        let message = format!("Reloaded: {} game(s) installed", self.apps.len());
        self.toast(message, Kind::Ok, Duration::from_millis(2500));
    }

    // ── actions ──────────────────────────────────────────────────────────────

    fn toast(&mut self, text: impl Into<String>, kind: Kind, ttl: Duration) {
        self.toast = Some(Toast {
            text: text.into(),
            kind,
            until: Instant::now() + ttl,
        });
    }

    fn play_selected(&mut self) {
        let Some(app) = self.selected_app().cloned() else {
            return;
        };

        match self.presence.play(app.appid) {
            Ok(()) => {
                self.playing = Some((app.appid, app.name.clone()));
                self.toast(
                    format!("{} is shown as in-game to your friends", app.name),
                    Kind::Ok,
                    TOAST_TIME,
                );
            }
            Err(err) => {
                self.playing = None;
                self.toast(
                    format!("Couldn't mark {} as played: {err}", app.name),
                    Kind::Err,
                    Duration::from_secs(10),
                );
            }
        }
    }

    fn stop_playing(&mut self) {
        let Some((_, name)) = self.playing.clone() else {
            self.toast("Not playing anything right now", Kind::Info, TOAST_TIME);
            return;
        };
        self.presence.stop();
        self.playing = None;
        self.toast(format!("Stopped showing {name}"), Kind::Ok, TOAST_TIME);
    }

    // ── input ────────────────────────────────────────────────────────────────

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') | KeyCode::Char('d') => self.should_quit = true,
                KeyCode::Char('u') => {
                    self.filter.clear();
                    self.cursor = 0;
                    self.refilter();
                }
                KeyCode::Char('n') => self.move_cursor(1),
                KeyCode::Char('p') => self.move_cursor(-1),
                _ => {}
            }
            return;
        }

        if self.filter_mode {
            match key.code {
                KeyCode::Enter => {
                    self.filter_mode = false;
                    self.cursor = 0;
                    self.refilter();
                }
                KeyCode::Esc => {
                    self.filter.clear();
                    self.filter_mode = false;
                    self.cursor = 0;
                    self.refilter();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.cursor = 0;
                    self.refilter();
                }
                KeyCode::Up => self.move_cursor(-1),
                KeyCode::Down => self.move_cursor(1),
                KeyCode::PageUp => self.move_cursor(-self.page_size),
                KeyCode::PageDown => self.move_cursor(self.page_size),
                KeyCode::Char(c) => {
                    self.filter.push(c);
                    self.cursor = 0;
                    self.refilter();
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                if key.code == KeyCode::Esc && !self.filter.is_empty() {
                    self.filter.clear();
                    self.cursor = 0;
                    self.refilter();
                } else {
                    self.should_quit = true;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_cursor(1),
            KeyCode::PageUp => self.move_cursor(-self.page_size),
            KeyCode::PageDown => self.move_cursor(self.page_size),
            KeyCode::Home | KeyCode::Char('g') => {
                self.cursor = 0;
                self.sync_selection();
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.cursor = self.visible.len().saturating_sub(1);
                self.sync_selection();
            }
            KeyCode::Enter => self.play_selected(),
            KeyCode::Char('s') => self.stop_playing(),
            KeyCode::Char('r') => self.reload(),
            KeyCode::Char('/') => self.filter_mode = true,
            _ => {}
        }
    }

    // ── periodic work ────────────────────────────────────────────────────────

    pub fn tick(&mut self) {
        if let Some(toast) = &self.toast
            && toast.until <= Instant::now()
        {
            self.toast = None;
        }

        // Keep our copy of the state honest (e.g. after a failed switch).
        if self.playing.is_some() && self.presence.playing().is_none() {
            self.playing = None;
        }

        // The Steam client can close the app (its "stop" button, a crash, ...).
        if let Some((appid, note)) = self.presence.poll()
            && let Some((playing_appid, name)) = self.playing.clone()
            && playing_appid == appid
        {
            self.playing = None;
            let text = if note.is_empty() {
                format!("Steam stopped {name}")
            } else {
                format!("Stopped {name}: {note}")
            };
            self.toast(text, Kind::Warn, Duration::from_secs(6));
        }
    }

    // ── drawing ──────────────────────────────────────────────────────────────

    pub fn draw(&mut self, frame: &mut Frame) {
        let [header_area, table_area, status_area, help_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        self.draw_header(frame, header_area);
        self.draw_table(frame, table_area);
        self.draw_status(frame, status_area);
        self.draw_help(frame, help_area);
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let dim = Style::new().fg(Color::DarkGray);
        let mut spans = vec![
            Span::styled(
                " steamdle",
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", dim),
            Span::raw(format!("{}/{} games", self.visible.len(), self.apps.len())),
        ];

        if self.include_tools {
            spans.push(Span::styled(" · tools included", dim));
        }
        if self.dry_run {
            spans.push(Span::styled(" · ", dim));
            spans.push(Span::styled("dry run", Style::new().fg(Color::Magenta)));
        }
        spans.push(Span::styled(" · ", dim));
        match &self.playing {
            Some((_, name)) => spans.push(Span::styled(
                format!("playing: {name}"),
                Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
            )),
            None => spans.push(Span::styled("not playing anything", dim)),
        }

        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn draw_table(&mut self, frame: &mut Frame, area: Rect) {
        // One row is the header.
        self.page_size = (area.height as isize - 1).max(1);
        let dim = Style::new().fg(Color::DarkGray);
        let header = Row::new(vec![
            Cell::from("  "),
            Cell::from(format!("{:>7}", "APPID")),
            Cell::from("GAME"),
            Cell::from(format!("{:>9}", "SIZE")),
            Cell::from(format!("{:>11}", "LAST PLAYED")),
        ])
        .style(dim);

        let playing_id = self.playing.as_ref().map(|(appid, _)| *appid);

        let rows: Vec<Row> = self
            .visible
            .iter()
            .map(|index| {
                let app = &self.apps[*index];
                let is_playing = playing_id == Some(app.appid);

                let (marker, style) = if is_playing {
                    (
                        "▶ ",
                        Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
                    )
                } else {
                    ("  ", Style::new())
                };

                Row::new(vec![
                    Cell::from(marker),
                    Cell::from(format!("{:>7}", app.appid)),
                    Cell::from(app.name.clone()),
                    Cell::from(format!("{:>9}", library::format_size(app.size_bytes))),
                    Cell::from(format!(
                        "{:>11}",
                        library::format_date(app.last_played.unwrap_or(0))
                    )),
                ])
                .style(style)
            })
            .collect();

        let table = Table::new(
            rows,
            [
                Constraint::Length(2),
                Constraint::Length(7),
                Constraint::Fill(1),
                Constraint::Length(9),
                Constraint::Length(11),
            ],
        )
        .header(header)
        .column_spacing(2)
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD));

        frame.render_stateful_widget(table, area, &mut self.table_state);
    }

    fn draw_status(&self, frame: &mut Frame, area: Rect) {
        let line = if self.filter_mode {
            Line::from(vec![
                Span::styled(" filter: ", Style::new().fg(Color::Cyan)),
                Span::raw(self.filter.clone()),
                Span::styled("█", Style::new().fg(Color::Cyan)),
            ])
        } else if let Some(toast) = &self.toast {
            let color = match toast.kind {
                Kind::Ok => Color::Green,
                Kind::Warn => Color::Yellow,
                Kind::Err => Color::Red,
                Kind::Info => Color::Cyan,
            };
            Line::from(Span::styled(
                format!(" {}", toast.text),
                Style::new().fg(color).add_modifier(Modifier::BOLD),
            ))
        } else if !self.filter.is_empty() {
            Line::from(vec![
                Span::styled(" filter: ", Style::new().fg(Color::Cyan)),
                Span::raw(self.filter.clone()),
                Span::styled("  (esc clears)", Style::new().fg(Color::DarkGray)),
            ])
        } else if self.visible.is_empty() {
            Line::from(Span::styled(
                " no games match",
                Style::new().fg(Color::DarkGray),
            ))
        } else if let Some((_, name)) = &self.playing {
            Line::from(Span::styled(
                format!(" {name} is shown as in-game to your friends. Press s to stop."),
                Style::new().fg(Color::DarkGray),
            ))
        } else {
            Line::from(Span::styled(
                " pick a game and press enter to appear in-game",
                Style::new().fg(Color::DarkGray),
            ))
        };

        frame.render_widget(Paragraph::new(line), area);
    }

    fn draw_help(&self, frame: &mut Frame, area: Rect) {
        let help = if self.filter_mode {
            " type to filter · enter accept · esc cancel"
        } else {
            " ↑↓/jk move · enter play · s stop · / filter · r reload · q quit"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                help,
                Style::new().fg(Color::DarkGray),
            ))),
            area,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEventKind;

    fn app(id: u32, name: &str) -> InstalledApp {
        InstalledApp {
            appid: id,
            name: name.to_string(),
            size_bytes: 1024,
            last_played: None,
            library: PathBuf::from("/tmp"),
            is_tool: false,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        let mut event = KeyEvent::new(code, KeyModifiers::NONE);
        event.kind = KeyEventKind::Press;
        event
    }

    fn test_app() -> App {
        let presence = Presence::new(PathBuf::from("/tmp"), None, true /* dry run */);
        let apps = vec![
            app(440, "Team Fortress 2"),
            app(730, "Counter-Strike 2"),
            app(2379780, "Balatro"),
        ];
        App::new(apps, PathBuf::from("/tmp"), false, true, presence)
    }

    #[test]
    fn cursor_moves_and_clamps() {
        let mut app = test_app();
        assert_eq!(app.cursor, 0);
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.cursor, 2);
        app.on_key(key(KeyCode::Down)); // already at the end
        assert_eq!(app.cursor, 2);
        app.on_key(key(KeyCode::Char('k')));
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.cursor, 0);
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.cursor, 0);
    }

    #[test]
    fn enter_marks_the_selected_game_as_played_and_s_stops_it() {
        let mut app = test_app();
        app.on_key(key(KeyCode::Down)); // Counter-Strike 2
        app.on_key(key(KeyCode::Enter));

        assert_eq!(app.playing_name(), Some("Counter-Strike 2"));
        assert_eq!(app.presence.playing(), Some(730));

        app.on_key(key(KeyCode::Char('s')));
        assert_eq!(app.playing_name(), None);
        assert_eq!(app.presence.playing(), None);
    }

    #[test]
    fn filter_narrows_the_list_and_esc_clears_it() {
        let mut app = test_app();
        app.on_key(key(KeyCode::Char('/')));
        assert!(app.filter_mode);
        for c in "counter".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        assert_eq!(app.visible.len(), 1);
        assert_eq!(app.selected_app().unwrap().appid, 730);

        app.on_key(key(KeyCode::Enter)); // accept the filter
        assert!(!app.filter_mode);
        assert_eq!(app.visible.len(), 1);

        app.on_key(key(KeyCode::Esc)); // first esc clears the filter
        assert_eq!(app.filter, "");
        assert_eq!(app.visible.len(), 3);
        assert!(!app.should_quit);

        app.on_key(key(KeyCode::Esc)); // second esc quits
        assert!(app.should_quit);
    }

    #[test]
    fn filter_matches_appid_too_and_can_match_nothing() {
        let mut app = test_app();
        app.on_key(key(KeyCode::Char('/')));
        for c in "730".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        assert_eq!(app.visible.len(), 1);

        for _ in 0..3 {
            app.on_key(key(KeyCode::Backspace));
        }
        for c in "zzzz".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        assert!(app.visible.is_empty());
        assert!(app.selected_app().is_none());
        app.on_key(key(KeyCode::Enter)); // playing nothing is fine
        assert_eq!(app.playing_name(), None);
    }

    #[test]
    fn ctrl_c_quits() {
        let mut app = test_app();
        let mut event = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        event.kind = KeyEventKind::Press;
        app.on_key(event);
        assert!(app.should_quit);
    }
}
