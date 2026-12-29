use crate::tui::app::{App, InputMode};
use crate::tui::components::{Component, Message};
use crate::tui::path_input::truncate_to_width;
use crate::tui::ui::{
    centered_rect_in, popup_bounds, popup_title_budget, rect_contains, render_popup_close_button,
    tail_for_width, truncate_end_width,
};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

pub struct InputBoxComponent {
    last_area: Option<Rect>,
    close_rect: Option<Rect>,
    suggestion_rects: Vec<(usize, Rect)>,
}

impl InputBoxComponent {
    pub fn new() -> Self {
        Self {
            last_area: None,
            close_rect: None,
            suggestion_rects: Vec::new(),
        }
    }

    pub fn last_area(&self) -> Option<Rect> {
        self.last_area
    }

    #[cfg(test)]
    pub fn close_rect(&self) -> Option<Rect> {
        self.close_rect
    }

    #[cfg(test)]
    pub fn suggestion_rect(&self, index: usize) -> Option<Rect> {
        self.suggestion_rects
            .iter()
            .find(|(idx, _)| *idx == index)
            .map(|(_, rect)| *rect)
    }

    async fn cancel_input(&mut self, app: &mut App) {
        if app.input_mode == InputMode::Path {
            app.cancel_path_input();
            return;
        }
        let was_filter = app.input_mode == InputMode::Filter;
        let was_duplicate_filter = app.input_mode == InputMode::DuplicateFilter;
        app.input_mode = InputMode::Normal;
        app.input_value.clear();
        if was_filter {
            let restore = app.filter_original.take().unwrap_or_default();
            app.set_name_filter(restore);
            let _ = app.update_preview().await;
        } else if was_duplicate_filter {
            let restore = app.filter_original.take().unwrap_or_default();
            app.set_duplicate_group_filter(restore);
            let _ = app.update_preview().await;
        }
    }

    fn draw_standard(&mut self, f: &mut Frame, app: &mut App) {
        let title = match app.input_mode {
            InputMode::Search => " Search Keyword ".to_string(),
            InputMode::Filter => " Filter Filename ".to_string(),
            InputMode::DuplicateFilter => " Filter Groups ".to_string(),
            _ => " Input ".to_string(),
        };

        let bounds = popup_bounds(f.area());
        let width = ((bounds.width as u32 * 50 / 100) as u16)
            .max(1)
            .min(bounds.width);
        let height = 3u16.min(bounds.height).max(1);
        let input_area = centered_rect_in(bounds, width, height);
        self.last_area = Some(input_area);
        f.render_widget(Clear, input_area);
        let inner_width = input_area.width.saturating_sub(2) as usize;
        let display = if inner_width == 0 {
            String::new()
        } else {
            tail_for_width(&app.input_value, inner_width)
        };
        let title = truncate_end_width(&title, popup_title_budget(input_area));
        f.render_widget(
            Paragraph::new(display).block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan)),
            ),
            input_area,
        );
        self.close_rect = render_popup_close_button(f, input_area);
        self.suggestion_rects.clear();
    }

    fn draw_path(&mut self, f: &mut Frame, app: &mut App) {
        let bounds = popup_bounds(f.area());
        let width = ((bounds.width as u32 * 70 / 100) as u16)
            .max(1)
            .min(bounds.width)
            .min(100);
        let max_list_rows = 8usize;
        let list_rows = if app.path_suggestions_loading {
            1
        } else if app.path_suggestions.is_empty() {
            0
        } else {
            app.path_suggestions.len().min(max_list_rows)
        };
        let error_rows = usize::from(app.path_error.is_some());
        let desired_height = (2 + 1 + error_rows + list_rows + 1).min(u16::MAX as usize) as u16;
        let height = desired_height.max(3).min(bounds.height);
        let input_area = centered_rect_in(bounds, width, height);
        self.last_area = Some(input_area);
        self.suggestion_rects.clear();
        f.render_widget(Clear, input_area);

        let title = truncate_end_width(" Navigate to Path ", popup_title_budget(input_area));
        let border_color = if app.path_error.is_some() {
            Color::Red
        } else {
            Color::Cyan
        };
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color));
        let inner = block.inner(input_area);
        f.render_widget(block, input_area);
        self.close_rect = render_popup_close_button(f, input_area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let (before, cursor, after) = app.path_input_cursor_layout(inner.width as usize);
        let input_line = Line::from(vec![
            Span::raw(before),
            Span::styled(cursor, Style::default().add_modifier(Modifier::REVERSED)),
            Span::raw(after),
        ]);
        f.render_widget(
            Paragraph::new(input_line),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        let mut row = inner.y.saturating_add(1);
        let remaining = inner.height.saturating_sub(1) as usize;
        let footer_height = usize::from(remaining >= 1);
        let mut content_rows = remaining.saturating_sub(footer_height);

        if content_rows > 0 {
            if let Some(error) = &app.path_error {
                let text = truncate_to_width(error, inner.width as usize);
                f.render_widget(
                    Paragraph::new(text).style(Style::default().fg(Color::Red)),
                    Rect::new(inner.x, row, inner.width, 1),
                );
                row = row.saturating_add(1);
                content_rows = content_rows.saturating_sub(1);
            }
        }

        if content_rows > 0 {
            if app.path_suggestions_loading {
                let text = truncate_to_width(" Loading...", inner.width as usize);
                f.render_widget(
                    Paragraph::new(text).style(Style::default().fg(Color::DarkGray)),
                    Rect::new(inner.x, row, inner.width, 1),
                );
            } else if !app.path_suggestions.is_empty() {
                let total = app.path_suggestions.len();
                let visible = total.min(content_rows);
                let start = match app.path_suggestion_index {
                    Some(index) if index >= visible => index + 1 - visible,
                    _ => 0,
                };
                for offset in 0..visible {
                    let index = start + offset;
                    let Some(suggestion) = app.path_suggestions.get(index) else {
                        continue;
                    };
                    let icon = if suggestion.is_dir { "📁" } else { "📄" };
                    let text = truncate_to_width(
                        &format!("{} {}", icon, suggestion.value),
                        inner.width as usize,
                    );
                    let style = if app.path_suggestion_index == Some(index) {
                        Style::default().bg(Color::Blue).fg(Color::White)
                    } else if suggestion.is_dir {
                        Style::default().fg(Color::Cyan)
                    } else {
                        Style::default()
                    };
                    let rect = Rect::new(inner.x, row, inner.width, 1);
                    f.render_widget(Paragraph::new(text).style(style), rect);
                    self.suggestion_rects.push((index, rect));
                    row = row.saturating_add(1);
                }
            }
        }

        if footer_height > 0 {
            let footer_y = inner.y + inner.height.saturating_sub(1);
            let hint = if app.input_value.is_empty() {
                "[Tab] Complete  [↑↓] Select  [Enter] Jump  [Esc] Cancel"
            } else {
                "[Tab] Complete  [↑↓] Select  [Enter] Jump  [Ctrl+U] Clear  [Esc] Cancel"
            };
            let hint = truncate_to_width(hint, inner.width as usize);
            f.render_widget(
                Paragraph::new(hint).style(Style::default().fg(Color::DarkGray)),
                Rect::new(inner.x, footer_y, inner.width, 1),
            );
        }
    }

    async fn handle_path_key(&mut self, key: KeyEvent, app: &mut App) -> Result<Message> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                self.cancel_input(app).await;
            }
            KeyCode::Enter => {
                let target = app.selected_path_target();
                if target.is_empty() {
                    app.path_error = Some("Path is empty".to_string());
                } else {
                    let _ = app.submit_path_input(target).await;
                }
            }
            KeyCode::Tab => app.complete_path(),
            KeyCode::BackTab => app.move_path_suggestion(-1),
            KeyCode::Up => app.move_path_suggestion(-1),
            KeyCode::Down => app.move_path_suggestion(1),
            KeyCode::Left => app.path_cursor_left(),
            KeyCode::Right => app.path_cursor_right(),
            KeyCode::Home => app.path_cursor_home(),
            KeyCode::End => app.path_cursor_end(),
            KeyCode::Delete => app.path_delete(),
            KeyCode::Backspace => app.path_backspace(),
            KeyCode::Char(ch) if control => match ch.to_ascii_lowercase() {
                'a' => app.path_cursor_home(),
                'e' => app.path_cursor_end(),
                'u' => app.path_clear(),
                'w' => app.path_delete_word(),
                _ => {}
            },
            KeyCode::Char(ch) if !alt => {
                app.path_insert_text(&ch.to_string());
            }
            _ => {}
        }
        Ok(Message::Consume)
    }
}

impl Component for InputBoxComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if app.input_mode == InputMode::Normal || app.input_mode == InputMode::Action {
            self.last_area = None;
            self.close_rect = None;
            self.suggestion_rects.clear();
            return;
        }

        if app.input_mode == InputMode::Path {
            self.draw_path(f, app);
            return;
        }
        self.draw_standard(f, app);
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        if app.input_mode == InputMode::Path {
            if let Event::Key(key) = event {
                return self.handle_path_key(*key, app).await;
            }
            if let Event::Paste(text) = event {
                let cleaned: String = text
                    .chars()
                    .filter(|ch| *ch != '\r' && *ch != '\n')
                    .collect();
                app.path_insert_text(&cleaned);
                return Ok(Message::Consume);
            }
            if let Event::Mouse(mouse) = event {
                if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                    if let Some(rect) = self.close_rect {
                        if rect_contains(rect, mouse.column, mouse.row) {
                            self.cancel_input(app).await;
                            return Ok(Message::Consume);
                        }
                    }
                    for (index, rect) in self.suggestion_rects.iter().copied() {
                        if rect_contains(rect, mouse.column, mouse.row) {
                            if let Some(suggestion) = app.path_suggestions.get(index).cloned() {
                                let _ = app.submit_path_input(suggestion.value).await;
                            }
                            return Ok(Message::Consume);
                        }
                    }
                } else if let Some(area) = self.last_area {
                    if rect_contains(area, mouse.column, mouse.row) {
                        match mouse.kind {
                            MouseEventKind::ScrollUp => app.move_path_suggestion(-1),
                            MouseEventKind::ScrollDown => app.move_path_suggestion(1),
                            _ => {}
                        }
                    }
                }
                return Ok(Message::Consume);
            }
            return Ok(Message::Consume);
        }

        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Enter => {
                    let mode = app.input_mode;
                    app.input_mode = InputMode::Normal;
                    if mode == InputMode::Filter {
                        app.filter_original = None;
                        app.set_name_filter(app.input_value.clone());
                        let _ = app.update_preview().await;
                    } else if mode == InputMode::DuplicateFilter {
                        app.filter_original = None;
                        app.set_duplicate_group_filter(app.input_value.clone());
                        let _ = app.update_preview().await;
                    } else if mode == InputMode::Search {
                        if let Err(e) = app.run_keyword_search().await {
                            return Ok(Message::Error(e.to_string()));
                        }
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Esc => {
                    self.cancel_input(app).await;
                    return Ok(Message::Consume);
                }
                KeyCode::Char(c) => {
                    app.input_value.push(c);
                    if app.input_mode == InputMode::Filter {
                        app.set_name_filter(app.input_value.clone());
                        let _ = app.update_preview().await;
                    } else if app.input_mode == InputMode::DuplicateFilter {
                        app.set_duplicate_group_filter(app.input_value.clone());
                        let _ = app.update_preview().await;
                    }
                    return Ok(Message::Consume);
                }
                KeyCode::Backspace => {
                    app.input_value.pop();
                    if app.input_mode == InputMode::Filter {
                        app.set_name_filter(app.input_value.clone());
                        let _ = app.update_preview().await;
                    } else if app.input_mode == InputMode::DuplicateFilter {
                        app.set_duplicate_group_filter(app.input_value.clone());
                        let _ = app.update_preview().await;
                    }
                    return Ok(Message::Consume);
                }
                _ => {}
            }
        } else if let Event::Paste(text) = event {
            let cleaned: String = text
                .chars()
                .filter(|ch| *ch != '\r' && *ch != '\n')
                .collect();
            app.input_value.push_str(&cleaned);
            if app.input_mode == InputMode::Filter {
                app.set_name_filter(app.input_value.clone());
                let _ = app.update_preview().await;
            } else if app.input_mode == InputMode::DuplicateFilter {
                app.set_duplicate_group_filter(app.input_value.clone());
                let _ = app.update_preview().await;
            }
            return Ok(Message::Consume);
        } else if let Event::Mouse(mouse) = event {
            if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                if let Some(rect) = self.close_rect {
                    if rect_contains(rect, mouse.column, mouse.row) {
                        self.cancel_input(app).await;
                    }
                }
            }
        }
        Ok(Message::Consume)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ssh::{parse_ssh_destination, SshCliOptions, SshConnectionSpec};
    use crate::tui::path_input::ssh_host_suggestions;
    use crossterm::event::MouseEvent;
    use ratatui::backend::TestBackend;

    #[tokio::test]
    async fn ssh_host_completion_controls_and_history() -> Result<()> {
        let dir = tempfile::tempdir_in(".")?;
        let home = std::fs::canonicalize(dir.path())?;
        let mut app = App::new(home.clone(), home.join("cache.db"), None, false).await?;
        let spec = SshConnectionSpec::from_destination(
            parse_ssh_destination("example")?,
            &SshCliOptions::default(),
            &app.config.storage.ssh,
        )?;
        // Use the local backend as a stand-in for an already-connected server.
        app.ssh_connection = Some(spec);
        app.ssh_home = Some(home.clone());
        let suggestions = ssh_host_suggestions("ssh://ex", Some("Host example\n"));
        let mut input = InputBoxComponent::new();
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));

        app.start_path_input();
        app.input_value = "ssh://ex".into();
        app.path_cursor = app.input_value.len();
        app.path_suggestions = suggestions.clone();
        input.handle_event(&key(KeyCode::Tab), &mut app).await?;
        assert_eq!(app.input_value, "ssh://example");
        assert_eq!(app.path_cursor, app.input_value.len());
        input.handle_event(&key(KeyCode::Enter), &mut app).await?;
        assert_eq!(app.current_dir, home);
        assert_eq!(app.input_mode, InputMode::Normal);
        let recent_home = app.current_path_for_input();
        assert_eq!(app.recent_paths.first(), Some(&recent_home));

        app.start_path_input();
        app.input_value = "ssh://ex".into();
        app.path_suggestions = suggestions.clone();
        input.handle_event(&key(KeyCode::Down), &mut app).await?;
        assert_eq!(app.selected_path_target(), "ssh://example");
        input.handle_event(&key(KeyCode::Enter), &mut app).await?;
        assert_eq!(app.current_dir, home);

        app.start_path_input();
        app.input_value = "ssh://ex".into();
        app.path_suggestions = suggestions.clone();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 25))?;
        terminal.draw(|f| input.draw(f, f.area(), &mut app))?;
        let row = input.suggestion_rect(0).expect("suggestion row");
        input
            .handle_event(
                &Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: row.x,
                    row: row.y,
                    modifiers: KeyModifiers::NONE,
                }),
                &mut app,
            )
            .await?;
        assert_eq!(app.current_dir, home);
        assert_eq!(app.input_mode, InputMode::Normal);

        app.start_path_input();
        app.input_value = "ssh://ex".into();
        app.path_suggestions = suggestions;
        input.handle_event(&key(KeyCode::Tab), &mut app).await?;
        input
            .handle_event(&key(KeyCode::Char('/')), &mut app)
            .await?;
        assert_eq!(app.input_value, "ssh://example/");
        input.handle_event(&key(KeyCode::Enter), &mut app).await?;
        assert_eq!(app.current_dir, std::path::Path::new("/"));
        assert!(app.recent_paths.contains(&recent_home));
        app.start_path_input();
        app.path_clear();
        assert!(app.path_suggestions.iter().any(|s| s.value == recent_home));
        Ok(())
    }
}
