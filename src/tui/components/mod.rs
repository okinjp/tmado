use ratatui::Frame;
use ratatui::layout::Rect;
use crossterm::event::Event;
use anyhow::Result;
use crate::tui::app::App;

#[derive(Debug)]
pub enum Message {
    None,
    Consume,
    Quit,
    Error(String),
}

pub trait Component {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App);
    
    async fn handle_event(&mut self, _event: &Event, _app: &mut App) -> Result<Message> {
        Ok(Message::None)
    }
}

pub mod explorer;
pub mod preview;
pub mod status_bar;
pub mod file_info;
pub mod action_menu;
pub mod guide_overlay;
pub mod input_box;
pub mod action_form;
pub mod duplicate;
pub mod quit_confirm;
pub mod search;
pub mod task;
pub mod loading_popup;
pub mod delete_confirm;
