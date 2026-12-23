use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputLayer {
    QuitConfirm,
    Guide,
    ActionMenu,
    ActionForm,
    InputBox,
    Terminal,
    View,
}

#[derive(Clone, Debug, Default)]
pub struct UiLayout {
    pub frame: Rect,
    pub content: Rect,
    pub list: Rect,
    pub detail: Rect,
    pub paths: Option<Rect>,
    pub preview: Option<Rect>,
    pub status: Rect,
    pub explorer_header_columns: [Rect; 3],
    pub status_guide_rect: Option<Rect>,
    pub terminal_inner: Option<Rect>,
}

impl UiLayout {
    pub fn reset_frame(&mut self, frame: Rect) {
        self.frame = frame;
        self.content = Rect::default();
        self.list = Rect::default();
        self.detail = Rect::default();
        self.paths = None;
        self.preview = None;
        self.status = Rect::default();
        self.explorer_header_columns = [Rect::default(); 3];
        self.status_guide_rect = None;
        self.terminal_inner = None;
    }
}

pub fn rect_contains(rect: Rect, x: u16, y: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && x >= rect.x
        && x < rect.x.saturating_add(rect.width)
        && y >= rect.y
        && y < rect.y.saturating_add(rect.height)
}

/// Returns the row index for a click at `y` in a bordered list/table.
pub fn list_row_at(
    area: Rect,
    offset: usize,
    total: usize,
    has_header: bool,
    y: u16,
) -> Option<usize> {
    if area.width < 2 || area.height < 2 {
        return None;
    }
    let top = area.y.saturating_add(1).saturating_add(if has_header { 1 } else { 0 });
    let bottom = area.y.saturating_add(area.height.saturating_sub(1));
    if y < top || y >= bottom {
        return None;
    }
    let index = offset.saturating_add((y - top) as usize);
    if index < total {
        Some(index)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollWindow {
    pub offset: usize,
    pub visible: usize,
    pub total: usize,
}

impl ScrollWindow {
    pub fn end(&self) -> usize {
        self.offset.saturating_add(self.visible).min(self.total)
    }

    pub fn can_scroll(&self) -> bool {
        self.total > self.visible
    }
}

pub fn scroll_window_for_selection(
    selected: usize,
    current_offset: usize,
    total: usize,
    viewport: usize,
) -> ScrollWindow {
    if total == 0 || viewport == 0 {
        return ScrollWindow {
            offset: 0,
            visible: viewport.min(total),
            total,
        };
    }
    let visible = viewport.min(total);
    let max_offset = total.saturating_sub(visible);
    let mut offset = current_offset.min(max_offset);
    if selected < offset {
        offset = selected;
    } else if selected >= offset.saturating_add(visible) {
        offset = selected.saturating_add(1).saturating_sub(visible);
        offset = offset.min(max_offset);
    }
    ScrollWindow {
        offset,
        visible,
        total,
    }
}

pub fn page_step(visible: usize) -> usize {
    visible.saturating_sub(1).max(1)
}

/// Draw a compact one-column scrollbar inside `area` (right edge).
/// Returns false if there is nothing to scroll.
pub fn render_scroll_indicator(
    f: &mut ratatui::Frame,
    area: Rect,
    window: ScrollWindow,
) -> bool {
    if !window.can_scroll() || area.height == 0 || area.width == 0 {
        return false;
    }
    let x = area.right().saturating_sub(1);
    let top = area.y;
    let bottom = area.bottom().saturating_sub(1);
    let height = area.height.max(1) as usize;
    let thumb_height = ((window.visible * height) / window.total.max(1))
        .max(1)
        .min(height);
    let max_offset = window.total.saturating_sub(window.visible).max(1);
    let max_thumb_top = height.saturating_sub(thumb_height);
    let thumb_top = if max_thumb_top == 0 {
        0
    } else {
        (window.offset * max_thumb_top) / max_offset
    };
    let buffer = f.buffer_mut();
    for i in 0..height {
        let y = top.saturating_add(i as u16);
        if y > bottom {
            break;
        }
        let (symbol, color) = if i == 0 {
            ("▲", Color::DarkGray)
        } else if i + 1 == height {
            ("▼", Color::DarkGray)
        } else if i >= thumb_top && i < thumb_top + thumb_height {
            ("█", Color::Gray)
        } else {
            ("│", Color::DarkGray)
        };
        if let Some(cell) = buffer.cell_mut((x, y)) {
            cell.set_symbol(symbol);
            cell.set_style(Style::default().fg(color));
        }
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySpec {
    Char(char),
    Ctrl(char),
    Alt(char),
    F(u8),
}

impl KeySpec {
    pub fn parse(value: &str) -> Result<Self, String> {
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return Err("disabled".to_string());
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(num) = lower.strip_prefix('f') {
            if let Ok(n) = num.parse::<u8>() {
                if (1..=12).contains(&n) {
                    return Ok(KeySpec::F(n));
                }
            }
            return Err(format!("invalid function key: {}", value));
        }
        if let Some(rest) = lower.strip_prefix("ctrl+") {
            let mut chars = rest.chars();
            if let (Some(c), None) = (chars.next(), chars.next()) {
                if c.is_ascii() {
                    return Ok(KeySpec::Ctrl(c.to_ascii_lowercase()));
                }
            }
            return Err(format!("invalid ctrl key: {}", value));
        }
        if let Some(rest) = lower.strip_prefix("alt+") {
            let mut chars = rest.chars();
            if let (Some(c), None) = (chars.next(), chars.next()) {
                return Ok(KeySpec::Alt(c));
            }
            return Err(format!("invalid alt key: {}", value));
        }
        let mut chars = trimmed.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => Ok(KeySpec::Char(c)),
            _ => Err(format!("invalid key: {}", value)),
        }
    }

    pub fn matches(&self, key: &KeyEvent) -> bool {
        match self {
            KeySpec::Char(c) => {
                key.code == KeyCode::Char(*c)
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
            }
            KeySpec::Ctrl(c) => {
                key.code == KeyCode::Char(*c)
                    && key.modifiers.contains(KeyModifiers::CONTROL)
            }
            KeySpec::Alt(c) => {
                key.code == KeyCode::Char(*c)
                    && key.modifiers.contains(KeyModifiers::ALT)
            }
            KeySpec::F(n) => key.code == KeyCode::F(*n),
        }
    }

    pub fn label(&self) -> String {
        match self {
            KeySpec::Char(c) => c.to_string(),
            KeySpec::Ctrl(c) => format!("Ctrl+{}", c.to_ascii_uppercase()),
            KeySpec::Alt(c) => format!("Alt+{}", c),
            KeySpec::F(n) => format!("F{}", n),
        }
    }

    pub fn parse_refresh_alt(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        match Self::parse(trimmed) {
            Ok(spec) if !conflicts_with_fixed_shortcut(&spec) => Some(spec),
            Ok(_) => {
                log::warn!("refresh_alt_key '{}' conflicts with an existing shortcut; using F5", value);
                Some(KeySpec::F(5))
            }
            Err(err) => {
                log::warn!("invalid refresh_alt_key '{}' ({}); using F5", value, err);
                Some(KeySpec::F(5))
            }
        }
    }
}

fn conflicts_with_fixed_shortcut(spec: &KeySpec) -> bool {
    matches!(
        spec,
        KeySpec::Char('r' | 'R' | 'q' | 'h' | '?' | 's' | 'd' | 'e' | 'a' | 'g' | 't' | 'n' | 'z' | 'D' | 'x' | ' ')
    )
}

pub fn wrapped_line_count(text: &str, width: u16) -> usize {
    let width = width.max(1) as usize;
    text.lines()
        .map(|line| {
            let w = line.width();
            if w == 0 { 1 } else { (w + width - 1) / width }
        })
        .sum::<usize>()
        .max(1)
}

