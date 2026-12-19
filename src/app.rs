use crate::{human_readable_folder_size, Message, PathItem, PathState};

use crossterm::{
    event::{self, Event, KeyCode, KeyModifiers},
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
    ExecutableCommand,
};
use ratatui::{
    backend::{Backend, CrosstermBackend},
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph, Row, Table, TableState},
    Frame, Terminal,
};
use remove_dir_all::remove_dir_all;
use std::{
    io::{self, stdout},
    path::PathBuf,
    sync::mpsc::{Receiver, Sender},
    time::{Duration, Instant},
};
use threadpool::ThreadPool;

/// num of chars to preserve in path ellison
const PATH_PRESERVE_WIDTH: usize = 12;
/// interval to refresh ui
const TICK_INTERVAL: u64 = 100;
/// spinner dots
const SPINNER_DOTS: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Debug, Default)]
struct App {
    table_state: TableState,
    items: Vec<PathItem>,
    spinner_index: usize,
    total_size: u64,
    total_saved_size: u64,
    error: Option<String>,
    app_state: AppState,
    pool: ThreadPool,
}

#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
enum AppState {
    #[default]
    Searching,
    SearchingDone,
    Exit,
}

pub fn run(rx: Receiver<Message>, tx: Sender<Message>) -> io::Result<()> {
    let mut terminal = init_terminal()?;
    // result is evaluated after restoring terminal to ensure that it does not get printed on the
    // alternate screen in raw mode
    let res = App::default().run(&mut terminal, tx, rx);
    restore_terminal(terminal)?;
    res
}

fn init_terminal() -> io::Result<Terminal<impl Backend<Error = io::Error>>> {
    enable_raw_mode()?;
    if let Err(err) = stdout().execute(EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(err);
    }
    match Terminal::new(CrosstermBackend::new(stdout())) {
        Ok(terminal) => Ok(terminal),
        Err(err) => {
            let _ = stdout().execute(LeaveAlternateScreen);
            let _ = disable_raw_mode();
            Err(err)
        }
    }
}

fn restore_terminal(mut terminal: Terminal<impl Backend>) -> io::Result<()> {
    let raw_mode_result = disable_raw_mode();
    let mut stdout = stdout();
    let screen_result = stdout.execute(LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    raw_mode_result?;
    screen_result?;
    Ok(())
}

impl App {
    fn run(
        mut self,
        terminal: &mut Terminal<impl Backend<Error = io::Error>>,
        tx: Sender<Message>,
        rx: Receiver<Message>,
    ) -> io::Result<()> {
        let tick_rate = Duration::from_millis(TICK_INTERVAL);
        let mut last_tick = Instant::now();
        while self.app_state != AppState::Exit {
            terminal.draw(|frame| self.draw(frame))?;

            self.handle_next_message(&rx);

            let timeout = tick_rate
                .checked_sub(last_tick.elapsed())
                .unwrap_or_else(|| Duration::from_secs(0));

            self.handle_events(timeout, &tx)?;

            if last_tick.elapsed() >= tick_rate {
                self.on_tick();
                last_tick = Instant::now();
            }
        }
        Ok(())
    }

    fn handle_next_message(&mut self, rx: &Receiver<Message>) {
        while let Ok(item) = rx.try_recv() {
            match item {
                Message::AddPath(item) => {
                    self.total_size += item.size.unwrap_or_default();
                    self.add_item(item);
                }
                Message::DoneSearch => {
                    self.app_state = AppState::SearchingDone;
                }
                Message::SetPathDeleted(path) => {
                    let size = self.set_item_deleted(path);
                    self.total_saved_size += size.unwrap_or_default();
                }
                Message::PutError(path, message) => {
                    for item in self.items.iter_mut().filter(|item| item.path == path) {
                        if item.state == PathState::StartDeleting {
                            item.state = PathState::Normal;
                        }
                    }
                    self.error = Some(message);
                }
            }
        }
    }

    fn handle_events(&mut self, timeout: Duration, tx: &Sender<Message>) -> Result<(), io::Error> {
        if crossterm::event::poll(timeout)? {
            if let Event::Key(key) = event::read()? {
                self.handle_key_event(key, tx)?;
            }
        }
        Ok(())
    }

    fn handle_key_event(&mut self, key: event::KeyEvent, tx: &Sender<Message>) -> io::Result<()> {
        // ignore key release event
        if key.kind != event::KeyEventKind::Press {
            return Ok(());
        }
        self.clear_tmp_state();
        match key.code {
            KeyCode::Down => self.next(),
            KeyCode::Up => self.previous(),
            KeyCode::Char(' ') => {
                self.delete_item(tx.clone());
            }
            KeyCode::Home => self.begin(),
            KeyCode::End => self.end(),
            KeyCode::F(4) => self.delete_all_items(tx.clone()),
            KeyCode::F(7) => self.order_by_path(),
            KeyCode::F(8) => self.order_by_lastmod(),
            KeyCode::F(9) => self.order_by_size(),
            KeyCode::Esc => {
                self.app_state = AppState::Exit;
            }
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                self.app_state = AppState::Exit;
            }
            _ => {}
        }
        Ok(())
    }

    fn draw(&mut self, frame: &mut Frame) {
        let mut constraints = vec![Constraint::Min(0), Constraint::Length(1)];
        if self.error.is_some() {
            constraints.push(Constraint::Length(1));
        };

        let areas = Layout::default()
            .constraints(constraints)
            .split(frame.area());

        self.draw_table_view(frame, areas[0]);
        self.draw_status_bar(frame, areas[1]);
        if let Some(error) = self.error.as_ref() {
            Self::draw_error_line(frame, error, areas[2])
        }
    }

    fn draw_table_view(&mut self, frame: &mut Frame, area: Rect) {
        let path_width = area.width.saturating_sub(17); // 2(border) + 1(padding) + 3(gap) + 1(indicator) + 5(day) + 5(size)
        let widths = [
            Constraint::Length(1),
            Constraint::Length(path_width),
            Constraint::Length(5),
            Constraint::Length(5),
        ];
        let rows = self.items.iter().enumerate().map(|(index, item)| {
            let is_selected = self.table_state.selected() == Some(index);
            let mut style = Style::default();
            if is_selected {
                style = style.fg(Color::Cyan);
            }
            let indicator = match item.state {
                PathState::Deleted => {
                    style = style.add_modifier(Modifier::DIM);
                    "✘".to_string()
                }
                PathState::StartDeleting => self.spinner().to_string(),
                _ => String::new(),
            };
            let path_str = item.relative_path.display().to_string();
            let path_cell = if let Some(project_type) = &item.project_type {
                let tag = format!(" [{}]", project_type);
                let path_only_width = path_width.saturating_sub(tag.chars().count() as u16);
                let truncated = truncate_path(&path_str, path_only_width);
                let full = format!("{truncated}{tag}");
                let (path_part, tag_part) = full.split_at(full.len() - tag.len());
                Line::from(vec![
                    Span::styled(path_part.to_string(), style),
                    Span::styled(tag_part.to_string(), style.fg(Color::DarkGray)),
                ])
                .alignment(Alignment::Left)
            } else {
                Line::from(vec![Span::styled(
                    truncate_path(&path_str, path_width),
                    style,
                )])
                .alignment(Alignment::Left)
            };
            let row_cells = [
                Line::from(vec![Span::styled(indicator, style)]).alignment(Alignment::Left),
                path_cell,
                Line::from(vec![Span::styled(item.time_text.clone(), style)])
                    .alignment(Alignment::Right),
                Line::from(vec![Span::styled(item.size_text.clone(), style)])
                    .alignment(Alignment::Right),
            ];
            Row::new(row_cells)
        });
        let table = Table::new(rows, widths).column_spacing(1).block(
            Block::default()
                .borders(Borders::ALL)
                .padding(Padding::new(0, 1, 0, 0))
                .title(Self::title_line()),
        );

        frame.render_stateful_widget(table, area, &mut self.table_state);
    }

    fn draw_status_bar(&mut self, frame: &mut Frame, area: Rect) {
        let search_indicator = match self.app_state {
            AppState::Searching => format!(" {} ", self.spinner()),
            AppState::SearchingDone => " ✔ ".to_string(),
            AppState::Exit => " ✘ ".to_string(),
        };

        let status_line = Line::from(vec![
            search_indicator.into(),
            "total space: ".dark_gray(),
            human_readable_folder_size(self.total_size).into(),
            " released space:".dark_gray(),
            human_readable_folder_size(self.total_saved_size).into(),
            " ".into(),
        ]);

        frame.render_widget(Paragraph::new(status_line), area);
    }

    fn draw_error_line(frame: &mut Frame, error: &str, area: Rect) {
        let error_line = error.to_string().red();
        frame.render_widget(Paragraph::new(error_line), area);
    }

    fn title_line() -> Line<'static> {
        let hotkeys = vec![
            ("↑↓", "Move"),
            ("SPACE", "Delete"),
            ("F4", "Delete All"),
            ("F7/F8/F9", "Sort by Path/LastMod/Size"),
            ("ESC", "Exit"),
        ];
        let colors = [
            Style::default().fg(Color::Yellow),
            Style::default().fg(Color::DarkGray),
            Style::default(),
        ];
        let spans: Vec<Span<'static>> = hotkeys
            .into_iter()
            .map(|(k, v)| {
                vec![
                    Span::styled(format!(" {k} "), colors[0]),
                    Span::styled(format!("{v} "), colors[1]),
                ]
            })
            .collect::<Vec<Vec<_>>>()
            .join(&Span::styled("|", colors[2]));
        Line::from(spans)
    }
}

impl App {
    /// move selection to next item (with wrap around to the top)
    fn next(&mut self) {
        if self.items.is_empty() {
            self.table_state.select(None);
            return;
        }
        let next = self
            .table_state
            .selected()
            .map(|i| (i + 1) % self.items.len())
            .or(Some(0));
        self.table_state.select(next);
    }

    /// select the previous item (with wrap around to the bottom)
    fn previous(&mut self) {
        if self.items.is_empty() {
            self.table_state.select(None);
            return;
        }
        let next = self
            .table_state
            .selected()
            .map(|i| (i + self.items.len().saturating_sub(1)) % self.items.len())
            .or(Some(0));
        self.table_state.select(next);
    }

    /// move selection to the top
    fn begin(&mut self) {
        if self.items.is_empty() {
            self.table_state.select(None);
        } else {
            self.table_state.select(Some(0));
        }
    }

    fn end(&mut self) {
        if self.items.is_empty() {
            self.table_state.select(None);
        } else {
            self.table_state.select(Some(self.items.len() - 1));
        }
    }

    fn order_by_path(&mut self) {
        let selected = self.selected_item_key();
        self.items
            .sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        self.restore_selection(selected);
    }

    fn order_by_lastmod(&mut self) {
        let selected = self.selected_item_key();
        self.items.sort_by_key(|a| std::cmp::Reverse(a.time));
        self.restore_selection(selected);
    }

    fn order_by_size(&mut self) {
        let selected = self.selected_item_key();
        self.items
            .sort_by_key(|a| std::cmp::Reverse(a.size.unwrap_or_default()));
        self.restore_selection(selected);
    }

    fn selected_item_key(&self) -> Option<(PathBuf, String)> {
        self.table_state
            .selected()
            .and_then(|i| self.items.get(i))
            .map(|item| (item.path.clone(), item.rule_id.clone()))
    }

    fn restore_selection(&mut self, key: Option<(PathBuf, String)>) {
        let index = key.and_then(|(path, rule_id)| {
            self.items
                .iter()
                .position(|item| item.path == path && item.rule_id == rule_id)
        });
        self.table_state.select(index);
    }

    fn add_item(&mut self, item: PathItem) {
        self.items.push(item);
    }

    fn delete_item(&mut self, sender: Sender<Message>) {
        if let Some(path) = self.start_deleting_item() {
            spawn_delete_path(self.pool.clone(), path, sender);
        }
    }

    fn delete_all_items(&mut self, sender: Sender<Message>) {
        for item in self.items.iter_mut() {
            if item.state == PathState::Normal {
                item.state = PathState::StartDeleting;
                spawn_delete_path(self.pool.clone(), item.path.clone(), sender.clone());
            }
        }
    }

    fn start_deleting_item(&mut self) -> Option<PathBuf> {
        let index = self.table_state.selected()?;
        let item = self.items.get_mut(index)?;
        if item.state == PathState::Normal {
            item.state = PathState::StartDeleting;
            Some(item.path.clone())
        } else {
            None
        }
    }

    fn set_item_deleted(&mut self, path: PathBuf) -> Option<u64> {
        let mut size = None;
        for item in self.items.iter_mut().filter(|item| item.path == path) {
            item.state = PathState::Deleted;
            size = item.size.or(size);
        }
        size
    }

    fn spinner(&self) -> &'static str {
        SPINNER_DOTS[self.spinner_index]
    }

    fn clear_tmp_state(&mut self) {
        if self.error.is_some() {
            self.error = None;
        }
    }

    fn on_tick(&mut self) {
        self.spinner_index = (self.spinner_index + 1) % SPINNER_DOTS.len()
    }
}

fn truncate_path(path: &str, width: u16) -> String {
    let preserve_len: usize = PATH_PRESERVE_WIDTH;
    let width = width as usize;
    let count = path.chars().count();
    if count <= width {
        return path.to_string();
    }
    if width <= 3 {
        return ".".repeat(width);
    }
    if width < 2 * preserve_len + 3 {
        let prefix: String = path.chars().take(width - 3).collect();
        return format!("{prefix}...");
    }
    let tail_len = width - preserve_len - 3;
    let prefix: String = path.chars().take(preserve_len).collect();
    let suffix: String = path.chars().skip(count - tail_len).collect();
    format!("{prefix}...{suffix}")
}

fn spawn_delete_path(pool: ThreadPool, path: PathBuf, sender: Sender<Message>) {
    pool.execute(move || delete_path(path, sender));
}

fn delete_path(path: PathBuf, sender: Sender<Message>) {
    match remove_dir_all(&path) {
        Ok(_) => {
            let _ = sender.send(Message::SetPathDeleted(path));
        }
        Err(err) => {
            let msg = Message::PutError(
                path.clone(),
                format!("Cannot delete '{}', {}", path.display(), err),
            );
            let _ = sender.send(msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_next_previous_with_empty_items() {
        let mut app = App::default();
        app.next();
        app.next();
        app.previous();
        app.previous();
        assert_eq!(app.table_state.selected(), None);
    }

    #[test]
    fn test_sort_keeps_selected_item() {
        let mut app = App::default();
        for (name, size) in [("a", 1), ("b", 3), ("c", 2)] {
            let path = PathBuf::from(name);
            app.items.push(PathItem::new(
                path.clone(),
                path,
                "node_modules",
                None,
                None,
                Some(size),
            ));
        }
        app.table_state.select(Some(0));
        app.order_by_size();
        assert_eq!(app.items[0].path, PathBuf::from("b"));
        assert_eq!(app.table_state.selected(), Some(2));
    }

    #[test]
    fn test_put_error_resets_deleting_item() {
        let path = PathBuf::from("node_modules");
        let item = PathItem::new(path.clone(), path.clone(), "node_modules", None, None, None);
        let mut app = App::default();
        app.items.push(item);
        app.table_state.select(Some(0));
        assert_eq!(app.start_deleting_item(), Some(path.clone()));
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Message::PutError(path, "failed".into())).unwrap();
        app.handle_next_message(&rx);
        assert_eq!(app.items[0].state, PathState::Normal);
        assert_eq!(app.error.as_deref(), Some("failed"));
    }

    #[test]
    fn test_handle_all_pending_messages() {
        let (tx, rx) = std::sync::mpsc::channel();
        for name in ["a", "b"] {
            let path = PathBuf::from(name);
            let item = PathItem::new(path.clone(), path, "node_modules", None, None, Some(1));
            tx.send(Message::AddPath(item)).unwrap();
        }
        tx.send(Message::DoneSearch).unwrap();
        let mut app = App::default();
        app.handle_next_message(&rx);
        assert_eq!(app.items.len(), 2);
        assert_eq!(app.app_state, AppState::SearchingDone);
    }

    #[test]
    fn test_delete_path_with_closed_channel() {
        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx);
        delete_path(PathBuf::from("/nonexistent/projclean-test-path"), tx);
    }

    #[test]
    fn test_truncate_path_with_multibyte_chars() {
        let path = "项目/目录/中文路径/测试/这是一个非常非常长的路径名称/子目录";
        let truncated = truncate_path(path, 27);
        assert_eq!(truncated.chars().count(), 27);
        assert!(truncated.contains("..."));
    }

    #[test]
    fn test_truncate_path_with_small_width() {
        let path = "abcdefghijklmnopqrst";
        assert_eq!(truncate_path(path, 0), "");
        assert_eq!(truncate_path(path, 2), "..");
        assert_eq!(truncate_path(path, 4), "a...");
        assert_eq!(truncate_path(path, 10), "abcdefg...");
        assert_eq!(truncate_path("abc", 10), "abc");
    }
}
