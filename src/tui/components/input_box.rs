use ratatui::{
    widgets::{Block, Borders, Paragraph, Clear},
    layout::Rect,
    style::{Color, Style},
    Frame,
};
use crate::tui::app::{App, InputMode};
use crate::tui::components::Component;
use crate::tui::utils::centered_rect;

pub struct InputBoxComponent;

impl InputBoxComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for InputBoxComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if app.input_mode == InputMode::Normal || app.input_mode == InputMode::Action { return; }

        let title = match app.input_mode {
            InputMode::Search => " Search Keyword ".to_string(),
            InputMode::Path => " Navigate to Path ".to_string(),
            _ => " Input ".to_string(),
        };

        let input_area = centered_rect(50, 3, f.area());
        f.render_widget(Clear, input_area);
        f.render_widget(
            Paragraph::new(app.input_value.as_str())
                .block(Block::default().title(title).borders(Borders::ALL).border_style(Style::default().fg(Color::Cyan))), 
            input_area
        );
    }
}
