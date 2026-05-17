use ratatui::{
    widgets::{Block, Borders, List, ListItem, Clear},
    layout::Rect,
    style::{Color, Style},
    Frame,
};
use crossterm::event::{Event, KeyCode, MouseEventKind, MouseButton};
use anyhow::Result;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;
use crate::tui::app::{App, InputMode, TaskStatus, TaskRecord};
use crate::core::{ActionRunner, TaskData};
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
                let selected: Vec<PathBuf> = if app.selected_paths.is_empty() {
                    app.entries.get(app.table_state.selected().unwrap_or(0)).map(|e| vec![e.path.clone()]).unwrap_or_default()
                } else { app.selected_paths.iter().cloned().collect() };
                
                let commands = ActionRunner::format_command(&a.command, &selected, &[], a.bulk, &a.separator);
                
                if commands.len() == 1 {
                    let cmd_str = &commands[0];
                    let target = app.current_dir.join("__action__");
                    if let Err(e) = app.start_terminal(target.clone(), cmd_str, 20, 60) {
                        return Ok(Message::Error(e.to_string()));
                    } else {
                        let task_id = app.tasks.len();
                        let token = CancellationToken::new();
                        app.tasks.push(TaskRecord {
                            id: task_id, description: format!("Action: {}", a.name), status: TaskStatus::Running,
                            data: Some(TaskData::Editor(target)), timestamp: chrono::Local::now(),
                            cwd: app.current_dir.clone(), cancel_token: Some(token),
                        });
                    }
                } else if !commands.is_empty() {
                    app.pending_action = Some(a.clone());
                    app.action_placeholders = Vec::new();
                    app.action_inputs = Vec::new();
                    if let Err(e) = app.execute_pending_action() {
                        return Ok(Message::Error(e.to_string()));
                    }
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
                    KeyCode::Up | KeyCode::Char('k') => { app.move_selection(-1); return Ok(Message::Consume); }
                    KeyCode::Down | KeyCode::Char('j') => { app.move_selection(1); return Ok(Message::Consume); }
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
