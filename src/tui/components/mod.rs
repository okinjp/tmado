use ratatui::Frame;
use ratatui::layout::Rect;
use crossterm::event::Event;
use anyhow::Result;
use std::path::PathBuf;
use crate::tui::app::{App, Focus};

#[derive(Debug)]
pub enum Message {
    None,
    Consume,
    Refresh,
    Navigate(PathBuf),
    Quit,
    Focus(Focus),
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
pub mod action_menu;
pub mod guide_overlay;
pub mod input_box;
pub mod action_form;
pub mod duplicate;
pub mod search;
