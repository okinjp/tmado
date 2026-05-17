use ratatui::{
    widgets::{Block, Borders, Paragraph, Clear},
    layout::{Rect, Layout, Direction, Constraint},
    style::{Color, Style, Stylize},
    Frame,
};
use crossterm::event::{Event, KeyCode, MouseEventKind, MouseButton};
use anyhow::Result;
use std::path::PathBuf;
use crate::tui::app::{App, InputMode};
use crate::tui::components::{Component, Message};
use crate::tui::utils::centered_rect;
use crate::core::ActionRunner;

pub struct ActionFormComponent {
    input_areas: Vec<Rect>,
    run_area: Option<Rect>,
    cancel_area: Option<Rect>,
    last_full_area: Option<Rect>,
}

impl ActionFormComponent {
    pub fn new() -> Self {
        Self {
            input_areas: Vec::new(),
            run_area: None,
            cancel_area: None,
            last_full_area: None,
        }
    }
}

impl Component for ActionFormComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if app.input_mode != InputMode::Action || app.pending_action.is_none() { 
            self.last_full_area = None;
            return; 
        }

        let action = app.pending_action.as_ref().unwrap();
        let area = centered_rect(70, 60, f.area());
        self.last_full_area = Some(area);
        f.render_widget(Clear, area);
        
        let block = Block::default()
            .title(format!(" Action: {} ", action.name))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(area);
        f.render_widget(block, area);

        let field_count = app.action_placeholders.len();
        let mut constraints = vec![Constraint::Length(3); field_count];
        constraints.push(Constraint::Min(3)); // For preview and buttons
        
        let field_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(inner);

        self.input_areas.clear();
        for (i, (_, hint)) in app.action_placeholders.iter().enumerate() {
            let style = if app.action_focus_idx == i { Style::default().fg(Color::Yellow) } else { Style::default() };
            let input = app.action_inputs.get(i).map(|s| s.as_str()).unwrap_or("");
            f.render_widget(
                Paragraph::new(input)
                    .block(Block::default().title(format!(" {} ", hint)).borders(Borders::ALL).border_style(style)), 
                field_chunks[i]
            );
            self.input_areas.push(field_chunks[i]);
        }

        let bottom_area = *field_chunks.last().unwrap();
        let bottom_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(3)])
            .split(bottom_area);
        
        let selected_paths: Vec<PathBuf> = if app.selected_paths.is_empty() {
            app.entries.get(app.table_state.selected().unwrap_or(0)).map(|e| vec![e.path.clone()]).unwrap_or_default()
        } else { 
            app.selected_paths.iter().cloned().collect() 
        };
        
        let commands = ActionRunner::format_command(&action.command, &selected_paths, &app.action_inputs, action.bulk, &action.separator);
        let cmd_preview = if commands.len() > 5 {
            format!("{} commands generated (e.g. {})", commands.len(), commands[0])
        } else {
            commands.join("\n")
        };

        f.render_widget(
            Paragraph::new(format!("Command:\n{}", cmd_preview))
                .block(Block::default().title(" Preview ").borders(Borders::ALL).border_style(Style::default().dim()))
                .wrap(ratatui::widgets::Wrap { trim: false }), 
            bottom_chunks[0]
        );

        let btn_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(bottom_chunks[1]);
            
        let run_style = if app.action_focus_idx == field_count { 
            Style::default().bg(Color::Green).fg(Color::Black) 
        } else { 
            Style::default().fg(Color::Green) 
        };
        let cancel_style = if app.action_focus_idx == field_count + 1 { 
            Style::default().bg(Color::Red).fg(Color::Black) 
        } else { 
            Style::default().fg(Color::Red) 
        };

        f.render_widget(
            Paragraph::new(" [ Run ] ")
                .block(Block::default().borders(Borders::ALL).border_style(run_style))
                .alignment(ratatui::layout::Alignment::Center), 
            btn_chunks[0]
        );
        f.render_widget(
            Paragraph::new(" [ Cancel ] ")
                .block(Block::default().borders(Borders::ALL).border_style(cancel_style))
                .alignment(ratatui::layout::Alignment::Center), 
            btn_chunks[1]
        );
        self.run_area = Some(btn_chunks[0]);
        self.cancel_area = Some(btn_chunks[1]);
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => {
                let field_count = app.action_placeholders.len();
                match key.code {
                    KeyCode::Tab | KeyCode::Down => { 
                        app.action_focus_idx = (app.action_focus_idx + 1) % (field_count + 2); 
                        return Ok(Message::Consume);
                    }
                    KeyCode::BackTab | KeyCode::Up => { 
                        app.action_focus_idx = if app.action_focus_idx == 0 { field_count + 1 } else { app.action_focus_idx - 1 }; 
                        return Ok(Message::Consume);
                    }
                    KeyCode::Enter => {
                        if app.action_focus_idx < field_count { 
                            app.action_focus_idx += 1; 
                        } else if app.action_focus_idx == field_count { 
                            if let Err(e) = app.execute_pending_action() { 
                                return Ok(Message::Error(e.to_string())); 
                            } 
                        } else { 
                            app.input_mode = InputMode::Normal; 
                            app.pending_action = None; 
                        }
                        return Ok(Message::Consume);
                    }
                    KeyCode::Esc => { 
                        app.input_mode = InputMode::Normal; 
                        app.pending_action = None; 
                        return Ok(Message::Consume);
                    }
                    KeyCode::Char(c) if app.action_focus_idx < field_count => { 
                        app.action_inputs[app.action_focus_idx].push(c); 
                        return Ok(Message::Consume);
                    }
                    KeyCode::Backspace if app.action_focus_idx < field_count => { 
                        app.action_inputs[app.action_focus_idx].pop(); 
                        return Ok(Message::Consume);
                    }
                    _ => {}
                }
            }
            Event::Mouse(mouse) => {
                let (x, y) = (mouse.column, mouse.row);
                
                // Check input fields
                for (i, area) in self.input_areas.iter().enumerate() {
                    if x >= area.x && x < area.x + area.width && y >= area.y && y < area.y + area.height {
                        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                            app.action_focus_idx = i;
                        }
                        return Ok(Message::Consume);
                    }
                }

                // Check Run button
                if let Some(area) = self.run_area {
                    if x >= area.x && x < area.x + area.width && y >= area.y && y < area.y + area.height {
                        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                            app.action_focus_idx = app.action_placeholders.len();
                            if let Err(e) = app.execute_pending_action() { 
                                return Ok(Message::Error(e.to_string())); 
                            }
                        }
                        return Ok(Message::Consume);
                    }
                }

                // Check Cancel button
                if let Some(area) = self.cancel_area {
                    if x >= area.x && x < area.x + area.width && y >= area.y && y < area.y + area.height {
                        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                            app.input_mode = InputMode::Normal; 
                            app.pending_action = None; 
                        }
                        return Ok(Message::Consume);
                    }
                }

                // Consume all other clicks within the form area
                if let Some(area) = self.last_full_area {
                    if x >= area.x && x < area.x + area.width && y >= area.y && y < area.y + area.height {
                        return Ok(Message::Consume);
                    }
                }
            }
            _ => {}
        }
        Ok(Message::None)
    }
}
