use ratatui::{
    widgets::{Block, Borders, Paragraph, Clear},
    layout::{Rect, Layout, Direction, Constraint},
    style::{Color, Style, Stylize},
    Frame,
};
use std::path::PathBuf;
use crate::tui::app::{App, InputMode};
use crate::tui::components::Component;
use crate::tui::utils::centered_rect;
use crate::core::ActionRunner;

pub struct ActionFormComponent;

impl ActionFormComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for ActionFormComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if app.input_mode != InputMode::Action || app.pending_action.is_none() { return; }

        let action = app.pending_action.as_ref().unwrap();
        let area = centered_rect(70, 60, f.area());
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

        for (i, (_, hint)) in app.action_placeholders.iter().enumerate() {
            let style = if app.action_focus_idx == i { Style::default().fg(Color::Yellow) } else { Style::default() };
            let input = app.action_inputs.get(i).map(|s| s.as_str()).unwrap_or("");
            f.render_widget(
                Paragraph::new(input)
                    .block(Block::default().title(format!(" {} ", hint)).borders(Borders::ALL).border_style(style)), 
                field_chunks[i]
            );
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
        
        let cmd_preview = ActionRunner::format_command(&action.command, &selected_paths, &app.action_inputs);
        f.render_widget(
            Paragraph::new(format!("Command: {}", cmd_preview))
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
    }
}
