use crate::tui::app::App;
use anyhow::Result;
use crossterm::event::Event;
use ratatui::layout::Rect;
use ratatui::Frame;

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

pub mod action_form;
pub mod action_menu;
pub mod delete_confirm;
pub mod duplicate;
pub mod explorer;
pub mod file_info;
pub mod guide_overlay;
pub mod input_box;
pub mod loading_popup;
pub mod preview;
pub mod quit_confirm;
pub mod search;
pub mod status_bar;
pub mod task;
pub mod transfer_conflicts;
