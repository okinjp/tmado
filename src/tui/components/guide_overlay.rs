use ratatui::{
    widgets::{Block, Borders, Paragraph, Clear},
    layout::Rect,
    style::{Color, Style},
    Frame,
};
use crossterm::event::{Event, KeyCode};
use anyhow::Result;
use crate::tui::app::{App, Focus, ViewMode};
use crate::tui::components::{Component, Message};
use crate::tui::utils::centered_rect;

pub struct GuideOverlayComponent;

impl GuideOverlayComponent {
    pub fn new() -> Self {
        Self
    }
}

impl Component for GuideOverlayComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if !app.show_guide_overlay { return; }

        let area = centered_rect(80, 80, f.area());
        f.render_widget(Clear, area);
        
        let guide_text = match app.view_mode {
            ViewMode::Explorer => {
                if app.focus == Focus::Preview {
                    if app.preview_image.is_some() {
                        "\n [ Image Preview Mode ]\n\n +/- or z/x : Zoom In/Out\n Arrow Keys : Pan Image\n n / p      : Next / Prev Image\n s          : Toggle Slideshow\n Tab        : Back to Explorer\n Esc        : Back to Explorer\n h          : Close this guide"
                    } else {
                        "\n [ Text Preview Mode ]\n\n Arrow Keys : Scroll Text\n e          : Edit File\n Tab        : Back to Explorer\n Esc        : Back to Explorer\n h          : Close this guide"
                    }
                } else {
                    "\n [ Explorer Mode ]\n\n q          : Quit\n Up / Down  : Move Selection\n Left       : Parent Directory\n Right      : Open Dir or File\n Space      : Mark/Select File\n s          : Keyword Search\n d          : Duplicate Search\n a          : Actions Menu\n e          : Edit with EDITOR\n g          : Go to Path\n t          : Task History\n n / z / D  : Sort by Name / Size / Date\n Tab        : Focus Preview\n h          : Close this guide"
                }
            },
            ViewMode::Duplicates => {
                 "\n [ Duplicates Mode ]\n\n Up / Down  : Move Selection\n Space      : Mark individual file\n A          : Mark ALL in group\n I          : Invert marks in group\n N / O      : Smart mark (Keep Newest / Oldest)\n x          : Delete all marked\n Tab        : Focus Preview\n Esc        : Back to Explorer\n h          : Close this guide"
            },
            ViewMode::Search => {
                 "\n [ Search Mode ]\n\n Up / Down  : Move Selection\n Right      : Open File location\n Tab        : Focus Preview\n Esc        : Back to Explorer\n h          : Close this guide"
            },
            ViewMode::Tasks => {
                 "\n [ Task History Mode ]\n\n Up / Down  : Move Selection\n Enter      : Jump to Results / Open Terminal\n x          : Cancel Task\n Esc        : Back to Explorer\n h          : Close this guide"
            }
        };

        f.render_widget(
            Paragraph::new(guide_text)
                .block(Block::default().title(" Guide ").borders(Borders::ALL).border_style(Style::default().fg(Color::Cyan))), 
            area
        );
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Char('?') | KeyCode::Char('h') | KeyCode::Esc | KeyCode::Char('q') => {
                    app.show_guide_overlay = false;
                    return Ok(Message::Consume);
                }
                _ => {}
            }
        }
        Ok(Message::None)
    }
}
