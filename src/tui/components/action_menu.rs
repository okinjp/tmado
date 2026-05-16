use ratatui::{
    widgets::{Block, Borders, List, ListItem, Clear},
    layout::Rect,
    style::{Color, Style},
    Frame,
};
use crate::tui::app::App;
use crate::tui::components::Component;
use crate::tui::utils::centered_rect;

pub struct ActionMenuComponent;

impl ActionMenuComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for ActionMenuComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if !app.action_menu_open { return; }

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

        f.render_widget(Clear, menu_area);
        f.render_stateful_widget(
            List::new(items)
                .highlight_style(Style::default().bg(Color::Cyan).fg(Color::Black))
                .block(Block::default().title(" Actions ").borders(Borders::ALL)), 
            menu_area, 
            &mut app.action_menu_state
        );
    }
}
