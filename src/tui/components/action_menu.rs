use ratatui::{
    widgets::{Block, Borders, List, ListItem, Clear},
    layout::Rect,
    style::{Color, Style},
    Frame,
};
use crossterm::event::{Event, KeyCode, MouseEventKind, MouseButton};
use anyhow::Result;
use crate::tui::app::{App, InputMode};
use crate::core::ActionRunner;
use crate::tui::components::{Component, Message};
use crate::tui::utils::centered_rect;

pub struct ActionMenuComponent {
    last_area: Option<Rect>,
}

impl ActionMenuComponent {
    pub fn new() -> Self {
        Self { last_area: None }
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
                app.input_mode = InputMode::Action;
            }
        }
        Ok(Message::Consume)
    }
}

impl Component for ActionMenuComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if !app.action_menu_open { 
            self.last_area = None;
            return; 
        }

        let items: Vec<ListItem> = app.config.actions.iter().map(|a| {
            let shortcut = a.shortcut.map(|c| format!("({}) ", c)).unwrap_or_default();
            ListItem::new(format!("{}{}", shortcut, a.name))
        }).collect();
        
        let menu_area = if let Some((x, y)) = app.menu_position {
            let w = 25;
            let h = (app.config.actions.len() as u16 + 2).min(15);
            let x = x.min(f.area().width.saturating_sub(w));
            let y = y.min(f.area().height.saturating_sub(h));
            Rect::new(x, y, w, h)
        } else {
            centered_rect(30, 40, f.area())
        };
        self.last_area = Some(menu_area);

        f.render_widget(Clear, menu_area);
        f.render_stateful_widget(
            List::new(items)
                .highlight_style(Style::default().bg(Color::Cyan).fg(Color::Black))
                .block(Block::default().title(" Actions ").borders(Borders::ALL)), 
            menu_area, 
            &mut app.action_menu_state
        );
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => { 
                        app.action_menu_open = false; 
                        app.menu_position = None; 
                        return Ok(Message::Consume); 
                    }
                    KeyCode::Up => { app.move_selection(-1); return Ok(Message::Consume); }
                    KeyCode::Down => { app.move_selection(1); return Ok(Message::Consume); }
                    KeyCode::Enter => {
                        return self.execute_selected(app).await;
                    }
                    _ => {}
                }
            }
            Event::Mouse(mouse) => {
                if let Some(area) = self.last_area {
                    let (x, y) = (mouse.column, mouse.row);
                    if x >= area.x && x < area.x + area.width &&
                       y >= area.y && y < area.y + area.height {
                        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                            let top_offset = area.y + 1; // 1 for border
                            let clicked_row = y.saturating_sub(top_offset) as usize;
                            if clicked_row < app.config.actions.len() {
                                app.action_menu_state.select(Some(clicked_row));
                                return self.execute_selected(app).await;
                            }
                        }
                        return Ok(Message::Consume);
                    } else if let MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Down(MouseButton::Right) = mouse.kind {
                        app.action_menu_open = false;
                        app.menu_position = None;
                    }
                }
            }
            _ => {}
        }
        Ok(Message::None)
    }
}
