use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use std::num::NonZeroU16;
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::ui::{
    centered_rect_in, popup_bounds, popup_title_budget, rect_contains, render_popup_close_button,
    truncate_end_width,
};

pub enum AuthInput {
    Bytes(Vec<u8>),
    Cancel,
    None,
}

pub struct AuthDisplay {
    parser: vt100::Parser,
    close_rect: Option<Rect>,
    destination: String,
}

pub struct AuthSession {
    pub id: u64,
    pub display: AuthDisplay,
    input: mpsc::Sender<Vec<u8>>,
    cancel: CancellationToken,
}

impl AuthSession {
    pub fn new(
        id: u64,
        destination: &str,
        output: &[u8],
        input: mpsc::Sender<Vec<u8>>,
        cancel: CancellationToken,
    ) -> Self {
        let mut display = AuthDisplay::new();
        display.destination = destination.chars().filter(|ch| !ch.is_control()).collect();
        display.process(output);
        Self {
            id,
            display,
            input,
            cancel,
        }
    }

    pub fn handle_input(&mut self, event: &Event) {
        match self.display.input(event) {
            AuthInput::Bytes(mut bytes) => {
                for chunk in bytes.chunks(4096) {
                    if let Err(error) = self.input.try_send(chunk.to_vec()) {
                        error.into_inner().fill(0);
                        self.cancel.cancel();
                        break;
                    }
                }
                bytes.fill(0);
            }
            AuthInput::Cancel => self.cancel.cancel(),
            AuthInput::None => {}
        }
    }
}

impl AuthDisplay {
    pub fn new() -> Self {
        Self {
            parser: vt100::Parser::new(
                NonZeroU16::new(12).expect("rows"),
                NonZeroU16::new(78).expect("cols"),
                1000,
            ),
            close_rect: None,
            destination: String::new(),
        }
    }

    pub fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    pub fn input(&mut self, event: &Event) -> AuthInput {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.code == KeyCode::Esc
                    || (key.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(key.code, KeyCode::Char('c' | ']')))
                {
                    AuthInput::Cancel
                } else if key.code == KeyCode::PageUp {
                    let rows = usize::from(self.parser.screen().size().0.get());
                    let next = self.parser.screen().scrollback() + rows;
                    self.parser.screen_mut().set_scrollback(next);
                    AuthInput::None
                } else if key.code == KeyCode::PageDown {
                    let rows = usize::from(self.parser.screen().size().0.get());
                    let next = self
                        .parser
                        .screen()
                        .scrollback()
                        .saturating_sub(rows);
                    self.parser.screen_mut().set_scrollback(next);
                    AuthInput::None
                } else {
                    super::key_to_bytes(*key)
                        .map(AuthInput::Bytes)
                        .unwrap_or(AuthInput::None)
                }
            }
            Event::Paste(text) => AuthInput::Bytes(text.as_bytes().to_vec()),
            Event::Mouse(mouse)
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && self
                        .close_rect
                        .is_some_and(|rect| rect_contains(rect, mouse.column, mouse.row)) =>
            {
                AuthInput::Cancel
            }
            _ => AuthInput::None,
        }
    }

    pub fn draw(&mut self, f: &mut Frame) {
        let bounds = popup_bounds(f.area());
        let width = bounds.width.min(82);
        let height = bounds.height.min(16);
        let area = centered_rect_in(bounds, width, height);
        f.render_widget(Clear, area);
        let title = if self.destination.is_empty() {
            " SSH authentication ".to_string()
        } else {
            format!(" SSH authentication: {} ", self.destination)
        };
        let block = Block::default()
            .title(truncate_end_width(&title, popup_title_budget(area)))
            .title_bottom(" PgUp/PgDn: scroll  Esc: cancel ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(area);
        f.render_widget(block, area);
        self.close_rect = render_popup_close_button(f, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        self.parser.set_size(
            NonZeroU16::new(inner.height.max(1)).expect("height"),
            NonZeroU16::new(inner.width.max(1)).expect("width"),
        );
        f.render_widget(Paragraph::new(self.parser.screen().contents()), inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, MouseEvent};
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn auth_input_forwards_text_and_cancels_without_logging() {
        let key = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));
        let mut display = AuthDisplay::new();
        assert!(matches!(
            display.input(&key(KeyCode::Char('a'), KeyModifiers::NONE)),
            AuthInput::Bytes(bytes) if bytes == b"a"
        ));
        assert!(matches!(
            display.input(&key(KeyCode::Enter, KeyModifiers::NONE)),
            AuthInput::Bytes(bytes) if bytes == b"\r"
        ));
        assert!(matches!(
            display.input(&key(KeyCode::Esc, KeyModifiers::NONE)),
            AuthInput::Cancel
        ));
        assert!(matches!(
            display.input(&Event::Paste("input".into())),
            AuthInput::Bytes(bytes) if bytes == b"input"
        ));
    }

    #[test]
    fn auth_display_handles_terminal_output_and_narrow_screens() {
        let mut display = AuthDisplay::new();
        display.process(b"Password: \x1b[31m");
        assert_eq!(display.parser.screen().contents(), "Password: ");
        display.process(b"retry\r\nConfirm: ");
        assert!(display.parser.screen().contents().contains("Confirm:"));
        let mut terminal = Terminal::new(TestBackend::new(12, 5)).unwrap();
        terminal.draw(|frame| display.draw(frame)).unwrap();
        let close = display.close_rect.unwrap();
        assert!(matches!(
            display.input(&Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: close.x,
                row: close.y,
                modifiers: KeyModifiers::NONE,
            })),
            AuthInput::Cancel
        ));
    }

    #[test]
    fn auth_display_scrolls_earlier_prompt_lines() {
        let mut display = AuthDisplay::new();
        for line in 0..30 {
            display.process(format!("line {line}\r\n").as_bytes());
        }
        display.input(&Event::Key(KeyEvent::new(
            KeyCode::PageUp,
            KeyModifiers::NONE,
        )));
        assert!(display.parser.screen().scrollback() > 0);
        display.input(&Event::Key(KeyEvent::new(
            KeyCode::PageDown,
            KeyModifiers::NONE,
        )));
        assert_eq!(display.parser.screen().scrollback(), 0);
    }

    #[tokio::test]
    async fn auth_session_chunks_paste_and_can_cancel() {
        let (input, mut received) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let mut session = AuthSession::new(1, "example", b"Password: ", input, cancel.clone());
        session.handle_input(&Event::Paste("x".repeat(5000)));
        assert_eq!(received.recv().await.unwrap().len(), 4096);
        assert_eq!(received.recv().await.unwrap().len(), 904);
        session.handle_input(&Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(cancel.is_cancelled());
    }
}
