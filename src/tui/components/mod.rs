use ratatui::Frame;
use ratatui::layout::Rect;
use crate::tui::app::App;

pub trait Component {
    fn draw(&mut self, f: &mut Frame, area: Rect, app: &mut App);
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
