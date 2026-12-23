use ratatui::{
    widgets::{Block, Borders, List, ListItem, Clear},
    layout::Rect,
    style::{Color, Style},
    Frame,
};
use crossterm::event::{Event, KeyCode, MouseEventKind, MouseButton};
use anyhow::Result;
use crate::tui::app::App;
use crate::core::ActionRunner;
use crate::tui::components::{Component, Message};
use crate::tui::ui::{page_step, rect_contains, render_scroll_indicator, scroll_window_for_selection, ScrollWindow};

pub struct ActionMenuComponent {
    last_area: Option<Rect>,
    last_window: Option<ScrollWindow>,
}

impl ActionMenuComponent {
    pub fn new() -> Self {
        Self {
            last_area: None,
            last_window: None,
        }
    }

    fn move_selection(&mut self, app: &mut App, delta: i32) {
        let total = app.config.actions.len();
        if total == 0 {
            return;
        }
        let current = app.action_menu_state.selected().unwrap_or(0) as i32;
        let next = (current + delta).clamp(0, total as i32 - 1) as usize;
        app.action_menu_state.select(Some(next));
    }

    async fn execute_selected(&mut self, app: &mut App) -> Result<Message> {
        let idx = app.action_menu_state.selected().unwrap_or(0);
        let action = app.config.actions.get(idx).cloned();
        app.action_menu_open = false;
        app.menu_position = None;
        if let Some(a) = action {
            let placeholders = ActionRunner::get_placeholders(&a.command);
            if !a.confirm && placeholders.is_empty() {
                if let Err(e) = app.execute_action_task(&a, &[]) {
                    return Ok(Message::Error(e.to_string()));
                }
            } else {
                app.pending_action = Some(a);
                app.action_placeholders = placeholders;
                app.action_inputs = vec!["".to_string(); app.action_placeholders.len()];
                app.action_focus_idx = 0;
                app.input_mode = crate::tui::app::InputMode::Action;
            }
        }
        Ok(Message::Consume)
    }
}

impl Component for ActionMenuComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if !app.action_menu_open {
            self.last_area = None;
            self.last_window = None;
            return;
        }

        let frame_area = f.area();
        let item_count = app.config.actions.len();
        let max_items = 12usize;
        let max_height = frame_area.height.max(3);
        let desired_items = item_count.min(max_items).min(max_height.saturating_sub(2) as usize);
        let h = (desired_items as u16 + 2).min(max_height);
        let w = 25u16.min(frame_area.width.max(1));
        let menu_area = if let Some((x, y)) = app.menu_position {
            let x = x.min(frame_area.width.saturating_sub(w));
            let y = y.min(frame_area.height.saturating_sub(h));
            Rect::new(x, y, w, h)
        } else {
            crate::tui::utils::centered_rect(30, 40, frame_area)
        };
        self.last_area = Some(menu_area);
        let inner = Rect::new(
            menu_area.x.saturating_add(1),
            menu_area.y.saturating_add(1),
            menu_area.width.saturating_sub(2),
            menu_area.height.saturating_sub(2),
        );
        let visible = inner.height as usize;
        let selected = app.action_menu_state.selected().unwrap_or(0);
        let window = scroll_window_for_selection(
            selected,
            app.action_menu_state.offset(),
            item_count,
            visible,
        );
        self.last_window = Some(window);

        let start = window.offset;
        let end = window.end();
        let items: Vec<ListItem> = app
            .config
            .actions
            .iter()
            .skip(start)
            .take(end.saturating_sub(start))
            .map(|a| {
                let shortcut = a.shortcut.map(|c| format!("({}) ", c)).unwrap_or_default();
                ListItem::new(format!("{}{}", shortcut, a.name))
            })
            .collect();
        let title = if window.can_scroll() {
            format!(" Actions ({}-{}/{}) ", start + 1, end.max(start + 1), item_count)
        } else {
            " Actions ".to_string()
        };
        f.render_widget(Clear, menu_area);
        let mut render_state = ratatui::widgets::ListState::default();
        render_state.select(if end > start && selected >= start {
            Some((selected - start).min(end - start - 1))
        } else {
            None
        });
        f.render_stateful_widget(
            List::new(items)
                .highlight_style(Style::default().bg(Color::Cyan).fg(Color::Black))
                .block(Block::default().title(title).borders(Borders::ALL)),
            menu_area,
            &mut render_state,
        );
        *app.action_menu_state.offset_mut() = window.offset;
        if window.can_scroll() {
            render_scroll_indicator(f, inner, window);
        }
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        app.action_menu_open = false;
                        app.menu_position = None;
                    }
                    KeyCode::Up => self.move_selection(app, -1),
                    KeyCode::Down => self.move_selection(app, 1),
                    KeyCode::PageUp => {
                        let step = self
                            .last_window
                            .map(|w| page_step(w.visible) as i32)
                            .unwrap_or(5);
                        self.move_selection(app, -step);
                    }
                    KeyCode::PageDown => {
                        let step = self
                            .last_window
                            .map(|w| page_step(w.visible) as i32)
                            .unwrap_or(5);
                        self.move_selection(app, step);
                    }
                    KeyCode::Enter => {
                        return self.execute_selected(app).await;
                    }
                    _ => {}
                }
            }
            Event::Mouse(mouse) => {
                if let Some(area) = self.last_area {
                    let (x, y) = (mouse.column, mouse.row);
                    if rect_contains(area, x, y) {
                        match mouse.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                let offset = self.last_window.map(|w| w.offset).unwrap_or(0);
                                let top_offset = area.y.saturating_add(1);
                                if y >= top_offset {
                                    let clicked_row = offset + y.saturating_sub(top_offset) as usize;
                                    if clicked_row < app.config.actions.len() {
                                        app.action_menu_state.select(Some(clicked_row));
                                        return self.execute_selected(app).await;
                                    }
                                }
                            }
                            MouseEventKind::ScrollUp => self.move_selection(app, -1),
                            MouseEventKind::ScrollDown => self.move_selection(app, 1),
                            _ => {}
                        }
                    }
                    // Outside clicks and all other mouse events are consumed as no-ops.
                }
                return Ok(Message::Consume);
            }
            _ => return Ok(Message::Consume),
        }
        Ok(Message::Consume)
    }
}
