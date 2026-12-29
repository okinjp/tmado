use crate::tui::app::{App, Focus, PreviewPaneMode, ViewMode};
use crate::tui::components::{Component, Message};
use crate::tui::ui::{
    centered_rect_in, page_step, popup_bounds, popup_title_budget, rect_contains,
    render_popup_close_button, render_scroll_indicator, truncate_end_width, wrapped_line_count,
};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
    Frame,
};
use ratatui_image::picker::ProtocolType;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuideSection {
    Files,
    PreviewEdit,
    Duplicates,
    Information,
}

impl GuideSection {
    const ALL: [GuideSection; 4] = [
        GuideSection::Files,
        GuideSection::PreviewEdit,
        GuideSection::Duplicates,
        GuideSection::Information,
    ];

    fn index(self) -> usize {
        match self {
            GuideSection::Files => 0,
            GuideSection::PreviewEdit => 1,
            GuideSection::Duplicates => 2,
            GuideSection::Information => 3,
        }
    }
}

pub struct GuideOverlayComponent {
    section: GuideSection,
    scroll: [u16; 4],
    max_scroll: u16,
    was_open: bool,
    tab_rects: Vec<(GuideSection, Rect)>,
    content_rect: Option<Rect>,
    chip_rects: Vec<(ProtocolType, Rect)>,
    reset_rect: Option<Rect>,
    close_rect: Option<Rect>,
    last_area: Option<Rect>,
}

impl GuideOverlayComponent {
    pub fn new() -> Self {
        Self {
            section: GuideSection::Files,
            scroll: [0; 4],
            max_scroll: 0,
            was_open: false,
            tab_rects: Vec::new(),
            content_rect: None,
            chip_rects: Vec::new(),
            reset_rect: None,
            close_rect: None,
            last_area: None,
        }
    }

    fn default_section(app: &App) -> GuideSection {
        if app.view_mode == ViewMode::Duplicates {
            GuideSection::Duplicates
        } else if app.view_mode == ViewMode::Tasks {
            GuideSection::Files
        } else if matches!(app.focus, Focus::Preview | Focus::Terminal) {
            GuideSection::PreviewEdit
        } else {
            GuideSection::Files
        }
    }

    fn switch_section(&mut self, section: GuideSection) {
        self.section = section;
        self.max_scroll = 0;
    }

    fn adjust_scroll(&mut self, delta: i32) {
        let idx = self.section.index();
        let current = self.scroll[idx] as i32;
        let next = (current + delta).clamp(0, self.max_scroll as i32) as u16;
        self.scroll[idx] = next;
    }

    fn files_text(app: &App) -> String {
        let alt = app
            .refresh_alt_key
            .as_ref()
            .map(|k| k.label())
            .unwrap_or_default();
        let refresh = if alt.is_empty() {
            "R".to_string()
        } else {
            format!("R / {}", alt)
        };
        match app.view_mode {
            ViewMode::Explorer => format!(
                "\n [ Files: Explorer ]\n\n Up / Down  : Move Selection\n Shift+Up/Down : Move 10 items\n PageUp/PageDown : Move 25 items\n Left       : Parent Directory\n Right / Enter : Open Dir or File\n Space      : Mark/Select File\n s          : Keyword Search\n d          : Duplicate Search\n /          : Filter Filename (cached entries)\n a          : Actions Menu\n e          : Edit with EDITOR (on '.' opens shell on Local/SSH)\n g          : Go to Path (Tab complete, file jump)\n i          : File Info\n t          : Task History\n n / z / D  : Sort Name / Size / Date (same key toggles order)\n .          : Toggle hidden files (currently {})\n {}         : Refresh directory and preview\n h / ?      : Close this guide\n\n [ Mouse ]\n Left click      : Select row / click header to sort\n Double click    : Open directory (or Edit text preview)\n Right click     : Actions menu\n Wheel           : Scroll list\n",
                if app.show_hidden { "shown" } else { "hidden" },
                refresh
            ),
            ViewMode::Duplicates => {
                "\n [ Files ]\n\n Duplicate view operations are listed in the [3 Duplicates] section.\n".to_string()
            }
            ViewMode::Search => format!(
                "\n [ Files: Search Results ]\n\n Up / Down  : Move Selection\n Shift+Up/Down : Move 10 items\n PageUp/PageDown : Move 25 items\n Enter / Right : Open file location\n e          : Edit selected result\n i          : File Info\n t          : Task History\n Tab        : Focus Preview / Back to Results\n Esc        : Preview -> Results -> Back (Tasks / Explorer)\n {}         : Refresh directory and preview\n h / ?      : Close this guide\n\n [ Mouse ]\n Click result    : Select\n Double click    : Open location\n Click preview   : Focus Preview (double-click edits text)\n Wheel           : Scroll hovered pane (list 1 row / preview 3 lines)\n Right click     : Ignored\n",
                refresh
            ),
            ViewMode::Tasks => format!(
                "\n [ Files: Task History ]\n\n Up / Down  : Move Selection\n Shift+Up/Down : Move 10 items\n PageUp/PageDown : Move 25 items\n Enter / Right : Jump to Result / Open Terminal\n x / c      : Cancel selected task\n Tab        : Focus Details / Back to Tasks\n Esc        : Details -> Tasks -> Back (Search / Duplicates / Explorer)\n t          : Task History (from Files/Search/Duplicates)\n {}         : Refresh task details\n h / ?      : Close this guide\n\n [ Mouse ]\n Click task      : Select\n Double click    : Open / jump\n Click details   : Focus Details\n Wheel           : Scroll hovered pane (list 1 row / details 3 lines)\n Right click     : Ignored\n\n [ Details ]\n Up/Down : Scroll 1 line\n PageUp/PageDown : Scroll page\n Home/End : Top / Bottom\n Ctrl+C   : Cancel selected task\n",
                refresh
            ),
        }
    }

    fn duplicates_text(app: &App) -> String {
        let alt = app
            .refresh_alt_key
            .as_ref()
            .map(|k| k.label())
            .unwrap_or_default();
        let refresh = if alt.is_empty() {
            "R".to_string()
        } else {
            format!("R / {}", alt)
        };
        format!(
            "\n [ Files: Duplicates ]\n\n Up / Down   : Select group / path (current focus)\n Tab         : Focus Groups -> Paths -> Preview\n Space       : Toggle mark on selected path (Paths)\n Enter/Right : Jump to selected file (Paths)\n /           : Filter groups (path / hash)\n z / c / n   : Sort groups by reclaim size / count / hash\n C           : Clear all marks\n A / I       : Mark ALL / Invert marks in selected group\n N / O       : Smart mark (keep newest / oldest)\n L / S       : Smart mark (keep longest / shortest path)\n x           : Delete ALL marked files (confirm required)\n i           : File Info on selected path\n t           : Task History\n {}          : Refresh directory and preview\n Esc         : Back to Explorer\n h / ?       : Close this guide\n\n [ SmartMark ]\n - Groups: all groups / Paths: selected group only.\n - Keeps 1 file per group and marks the others.\n - Replaces target marks; files stay marked until x.\n - Delete revalidates changed files first.\n [ Mouse ]\n Left click        : Select group / path\n Click [ ] column  : Toggle mark\n Double click path : Jump to file location\n Click preview     : Focus Preview\n Wheel             : Scroll hovered pane (Groups / Paths / Preview)\n",
            refresh
        )
    }

    fn preview_edit_text(app: &App) -> String {
        let alt = app
            .refresh_alt_key
            .as_ref()
            .map(|k| k.label())
            .unwrap_or_default();
        let refresh = if alt.is_empty() {
            "R".to_string()
        } else {
            format!("R / {}", alt)
        };
        if app.preview_pane_mode() == PreviewPaneMode::Edit {
            return "\n [ Preview/Edit: Edit (Terminal/Editor) ]\n\n Esc              : Forward Esc to editor/terminal\n Esc Esc (500ms)  : Detach (task keeps running in background)\n Ctrl+]           : Detach (task keeps running in background)\n Ctrl+A etc.      : Forwarded to child process\n R / F5           : Forwarded to child process\n Mouse            : Forwarded when child enables mouse reporting\n Tab              : Forwarded to child process\n Interactive      : Type directly at sudo/password or command prompts\n\n Note: Esc does not clear status banners in Edit mode.\n       Use Ctrl+] or detach first.\n".to_string();
        }
        let back = if app.view_mode == ViewMode::Search {
            "Back to Results"
        } else {
            "Back to Explorer"
        };
        let ssh_note = if app.ssh_connection.is_some() {
            "\n Note: SSH remote preview uses [preview.remote] settings.\n       R/F5 refreshes and reconnects as needed.\n"
        } else {
            ""
        };
        if app.is_image_preview_active() {
            return format!(
                "\n [ Preview/Edit: Preview (Image) ]\n\n + / = / z / x / - : Zoom In / Out\n Arrow Keys        : Pan Image\n n / p             : Next / Prev Image in current list\n s                 : Toggle Slideshow\n m                 : Scale Mode\n b                 : Background\n i                 : File Info\n {}               : Refresh preview\n Tab / Esc         : {}\n h / ?             : Close this guide\n\n [ Mouse ]\n Wheel : Pan image\n Click : Focus Preview\n Double-click / e : Edit is disabled while viewing an image\n{}",
                refresh, back, ssh_note
            );
        }
        format!(
            "\n [ Preview/Edit: Preview (Text/File) ]\n\n Arrow Keys   : Scroll Text\n e            : Edit File ('.' opens shell on Local/SSH)\n i            : File Info\n {}       : Refresh preview\n Tab / Esc    : {}\n h / ?        : Close this guide\n\n [ Mouse ]\n Wheel             : Scroll text\n Click             : Focus Preview\n Double-click/edit : Enter Edit mode (text preview only)\n{}",
            refresh, back, ssh_note
        )
    }

    fn information_lines(app: &App, frame_area: Rect) -> Vec<String> {
        let info = &app.terminal_info;
        let current = app.current_protocol_for_display();
        let current_label = App::protocol_label(current).to_string();
        let temporary = info.detected_protocol != Some(current);
        let proto_text = if temporary {
            let detected = info
                .detected_protocol
                .map(|p| {
                    format!(
                        "{} [{}]",
                        App::protocol_label(p),
                        info.detected_source.label()
                    )
                })
                .unwrap_or_else(|| "-".to_string());
            format!(
                "{} (temporary; detected: {}) (may not display on this terminal)",
                current_label, detected
            )
        } else {
            format!("{} ({})", current_label, info.detected_source.label())
        };
        let mut lines = vec![
            " [ Information ]".to_string(),
            format!(" TERM            : {}", info.term.as_deref().unwrap_or("-")),
            format!(
                " Program         : {}",
                info.term_program.as_deref().unwrap_or("-")
            ),
            format!(
                " Multiplexer     : {}",
                info.multiplexer.as_deref().unwrap_or("-")
            ),
            format!(
                " Size            : {} x {}",
                frame_area.width, frame_area.height
            ),
            format!(
                " Cell            : {} x {} px",
                info.font_size.0, info.font_size.1
            ),
            format!(" Image protocol  : {}", proto_text),
            "                   [Halfblocks] [Sixel] [Kitty*] [iTerm2] [Reset]".to_string(),
            "                   [p] Next  [Shift-p] Prev  [Backspace] Reset".to_string(),
            format!(" Backend         : {}", info.backend),
            format!(" tmado            : {}", info.app_version),
            format!(
                " Terminal version: {}",
                info.terminal_version.as_deref().unwrap_or("-")
            ),
        ];
        // Mark the currently active protocol chip with '*'.
        let order = ["Halfblocks", "Sixel", "Kitty", "iTerm2"];
        let tokens: Vec<String> = order
            .iter()
            .map(|name| {
                if *name == current_label {
                    format!("[{}*]", name)
                } else {
                    format!("[{}]", name)
                }
            })
            .collect();
        lines[7] = format!("                   {} [Reset]", tokens.join(" "));
        lines
    }

    fn protocol_from_chip(label: &str) -> Option<ProtocolType> {
        match label {
            "Halfblocks" => Some(ProtocolType::Halfblocks),
            "Sixel" => Some(ProtocolType::Sixel),
            "Kitty" => Some(ProtocolType::Kitty),
            "iTerm2" => Some(ProtocolType::Iterm2),
            _ => None,
        }
    }
}

impl GuideOverlayComponent {
    pub fn last_area(&self) -> Option<Rect> {
        self.last_area
    }

    #[cfg(test)]
    pub fn current_section(&self) -> GuideSection {
        self.section
    }

    #[cfg(test)]
    pub fn tab_rects(&self) -> &[(GuideSection, Rect)] {
        &self.tab_rects
    }

    #[cfg(test)]
    pub fn chip_rects(&self) -> &[(ProtocolType, Rect)] {
        &self.chip_rects
    }

    #[cfg(test)]
    pub fn reset_rect(&self) -> Option<Rect> {
        self.reset_rect
    }

    #[cfg(test)]
    pub fn close_rect(&self) -> Option<Rect> {
        self.close_rect
    }

    #[cfg(test)]
    pub fn scroll_offset(&self) -> u16 {
        self.scroll[self.section.index()]
    }
}

impl Component for GuideOverlayComponent {
    fn draw(&mut self, f: &mut Frame, _area: Rect, app: &mut App) {
        if !app.show_guide_overlay {
            self.was_open = false;
            self.last_area = None;
            self.content_rect = None;
            self.tab_rects.clear();
            self.chip_rects.clear();
            self.reset_rect = None;
            self.close_rect = None;
            self.max_scroll = 0;
            return;
        }
        if !self.was_open {
            self.section = Self::default_section(app);
            self.scroll = [0; 4];
            self.was_open = true;
        }

        let bounds = popup_bounds(f.area());
        let width = ((bounds.width as u32 * 80 / 100) as u16)
            .max(1)
            .min(bounds.width);
        let height = ((bounds.height as u32 * 80 / 100) as u16)
            .max(1)
            .min(bounds.height);
        let area = centered_rect_in(bounds, width, height);
        self.last_area = Some(area);
        f.render_widget(Clear, area);
        let title = truncate_end_width(" Guide ", popup_title_budget(area));
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(area);
        f.render_widget(block, area);
        self.close_rect = render_popup_close_button(f, area);
        if inner.width == 0 || inner.height == 0 {
            self.content_rect = None;
            return;
        }

        // Tab row (compact labels on narrow screens)
        let full_labels = [
            "[1 Files]",
            "[2 Preview/Edit]",
            "[3 Duplicates]",
            "[4 Information]",
        ];
        let compact_labels = ["[1 F]", "[2 P/E]", "[3 D]", "[4 i]"];
        let tiny_labels = ["[1]", "[2]", "[3]", "[4]"];
        let line_width = |labels: &[&str]| -> usize {
            labels.iter().map(|l| l.chars().count()).sum::<usize>() + labels.len() - 1
        };
        let labels = if line_width(&full_labels) <= inner.width as usize {
            full_labels
        } else if line_width(&compact_labels) <= inner.width as usize {
            compact_labels
        } else {
            tiny_labels
        };
        let mut spans = Vec::new();
        let mut x = inner.x;
        self.tab_rects.clear();
        for (i, section) in GuideSection::ALL.iter().enumerate() {
            let label = labels[i].to_string();
            let width = label.chars().count() as u16;
            let rect = Rect::new(
                x,
                inner.y,
                width.min(inner.width.saturating_sub(x.saturating_sub(inner.x))),
                1,
            );
            self.tab_rects.push((*section, rect));
            let style = if *section == self.section {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Cyan)
            };
            spans.push(Span::styled(label, style));
            spans.push(Span::raw(" "));
            x = x.saturating_add(width).saturating_add(1);
            if x >= inner.right() {
                break;
            }
        }
        f.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );

        if inner.height < 2 {
            self.content_rect = None;
            return;
        }
        let content_rect = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);
        self.content_rect = Some(content_rect);
        self.chip_rects.clear();
        self.reset_rect = None;
        let idx = self.section.index();

        match self.section {
            GuideSection::Files | GuideSection::Duplicates => {
                let text = match self.section {
                    GuideSection::Duplicates => Self::duplicates_text(app),
                    _ => Self::files_text(app),
                };
                let total = wrapped_line_count(&text, content_rect.width);
                let para = Paragraph::new(text).wrap(Wrap { trim: false });
                self.max_scroll = total.saturating_sub(content_rect.height as usize) as u16;
                self.scroll[idx] = self.scroll[idx].min(self.max_scroll);
                f.render_widget(para.scroll((self.scroll[idx], 0)), content_rect);
            }
            GuideSection::PreviewEdit => {
                let text = Self::preview_edit_text(app);
                let total = wrapped_line_count(&text, content_rect.width);
                let para = Paragraph::new(text).wrap(Wrap { trim: false });
                self.max_scroll = total.saturating_sub(content_rect.height as usize) as u16;
                self.scroll[idx] = self.scroll[idx].min(self.max_scroll);
                f.render_widget(para.scroll((self.scroll[idx], 0)), content_rect);
            }
            GuideSection::Information => {
                let lines = Self::information_lines(app, f.area());
                self.max_scroll = (lines.len() as u16).saturating_sub(content_rect.height);
                self.scroll[idx] = self.scroll[idx].min(self.max_scroll);
                let text = lines.join("\n");
                f.render_widget(
                    Paragraph::new(text).scroll((self.scroll[idx], 0)),
                    content_rect,
                );
                // Compute chip/reset rectangles for mouse hit-testing.
                if lines.len() > 7 {
                    let line_y = content_rect.y as i32 + 7 - self.scroll[idx] as i32;
                    if line_y >= content_rect.y as i32 && line_y < content_rect.bottom() as i32 {
                        let line = &lines[7];
                        let mut offset = 0usize;
                        for token in line.split_whitespace() {
                            let token_start = line[offset..]
                                .find(token)
                                .map(|i| offset + i)
                                .unwrap_or(offset);
                            let token_end = token_start + token.chars().count();
                            let rect = Rect::new(
                                content_rect.x.saturating_add(token_start as u16),
                                line_y as u16,
                                token.chars().count() as u16,
                                1,
                            );
                            let clean = token.trim_matches(['[', ']']).trim_end_matches('*');
                            if clean == "Reset" {
                                self.reset_rect = Some(rect);
                            } else if let Some(proto) = Self::protocol_from_chip(clean) {
                                self.chip_rects.push((proto, rect));
                            }
                            offset = token_end;
                        }
                    }
                }
            }
        }
        let window = crate::tui::ui::ScrollWindow {
            offset: self.scroll[idx] as usize,
            visible: content_rect.height as usize,
            total: (self.max_scroll as usize).saturating_add(content_rect.height as usize),
        };
        if self.max_scroll > 0 {
            render_scroll_indicator(f, content_rect, window);
        }
    }

    async fn handle_event(&mut self, event: &Event, app: &mut App) -> Result<Message> {
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Char('h') | KeyCode::Char('?') | KeyCode::Esc | KeyCode::Char('q') => {
                    app.show_guide_overlay = false;
                }
                KeyCode::Tab | KeyCode::Right => {
                    let idx = self.section.index();
                    self.switch_section(GuideSection::ALL[(idx + 1) % GuideSection::ALL.len()]);
                }
                KeyCode::BackTab | KeyCode::Left => {
                    let idx = self.section.index();
                    self.switch_section(
                        GuideSection::ALL
                            [(idx + GuideSection::ALL.len() - 1) % GuideSection::ALL.len()],
                    );
                }
                KeyCode::Char('1') => self.switch_section(GuideSection::Files),
                KeyCode::Char('2') => self.switch_section(GuideSection::PreviewEdit),
                KeyCode::Char('3') => self.switch_section(GuideSection::Duplicates),
                KeyCode::Char('4') => self.switch_section(GuideSection::Information),
                KeyCode::Up => self.adjust_scroll(-1),
                KeyCode::Down => self.adjust_scroll(1),
                KeyCode::PageUp => self.adjust_scroll(-(self.viewport_page() as i32)),
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    self.adjust_scroll(self.viewport_page() as i32)
                }
                KeyCode::Backspace if self.section == GuideSection::Information => {
                    app.reset_image_protocol();
                }
                KeyCode::Backspace => self.adjust_scroll(-(self.viewport_page() as i32)),
                KeyCode::Home => self.adjust_scroll(i16::MIN as i32),
                KeyCode::End => self.adjust_scroll(i16::MAX as i32),
                KeyCode::Char('p') if self.section == GuideSection::Information => {
                    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
                    app.cycle_image_protocol(!shift);
                }
                KeyCode::Char('P') if self.section == GuideSection::Information => {
                    app.cycle_image_protocol(false);
                }
                _ => {}
            },
            Event::Mouse(mouse) => {
                let (x, y) = (mouse.column, mouse.row);
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let Some(rect) = self.close_rect {
                            if rect_contains(rect, x, y) {
                                app.show_guide_overlay = false;
                                self.close_rect = None;
                                return Ok(Message::Consume);
                            }
                        }
                        for (section, rect) in &self.tab_rects {
                            if rect_contains(*rect, x, y) {
                                self.switch_section(*section);
                                return Ok(Message::Consume);
                            }
                        }
                        if self.section == GuideSection::Information {
                            if let Some(rect) = self.reset_rect {
                                if rect_contains(rect, x, y) {
                                    app.reset_image_protocol();
                                    return Ok(Message::Consume);
                                }
                            }
                            for (proto, rect) in &self.chip_rects {
                                if rect_contains(*rect, x, y) {
                                    app.set_image_protocol(*proto);
                                    return Ok(Message::Consume);
                                }
                            }
                        }
                    }
                    MouseEventKind::ScrollUp => self.adjust_scroll(-3),
                    MouseEventKind::ScrollDown => self.adjust_scroll(3),
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(Message::Consume)
    }
}

impl GuideOverlayComponent {
    fn viewport_page(&self) -> u16 {
        self.content_rect
            .map(|r| page_step(r.height as usize).min(u16::MAX as usize) as u16)
            .unwrap_or(10)
    }
}
