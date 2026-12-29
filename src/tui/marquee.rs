use std::time::{Duration, Instant};

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::core::config::UiConfig;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarqueeConfig {
    pub enabled: bool,
    pub start_delay_ms: u64,
    pub step_interval_ms: u64,
    pub end_pause_ms: u64,
    pub gap_columns: usize,
    pub max_cycles: u32,
}

impl MarqueeConfig {
    pub fn from_ui(ui: &UiConfig) -> Self {
        Self {
            enabled: ui.marquee_enabled,
            start_delay_ms: ui.marquee_start_delay_ms,
            step_interval_ms: ui.marquee_step_interval_ms.max(1),
            end_pause_ms: ui.marquee_end_pause_ms,
            gap_columns: ui.marquee_gap_columns,
            max_cycles: ui.marquee_max_cycles,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarqueePhase {
    StartDelay,
    Scrolling,
    EndPause,
    Stopped,
}

#[derive(Clone, Debug)]
pub struct MarqueeState {
    key: Option<String>,
    text_width: usize,
    viewport_width: usize,
    offset: usize,
    phase: MarqueePhase,
    phase_started: Instant,
    completed_cycles: u32,
    gap_columns: usize,
    max_cycles: u32,
}

impl Default for MarqueeState {
    fn default() -> Self {
        Self {
            key: None,
            text_width: 0,
            viewport_width: 0,
            offset: 0,
            phase: MarqueePhase::Stopped,
            phase_started: Instant::now(),
            completed_cycles: 0,
            gap_columns: 4,
            max_cycles: 2,
        }
    }
}

impl MarqueeState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn phase(&self) -> MarqueePhase {
        self.phase
    }

    pub fn completed_cycles(&self) -> u32 {
        self.completed_cycles
    }

    pub fn is_animating(&self) -> bool {
        self.key.is_some() && self.phase != MarqueePhase::Stopped
    }

    /// Synchronize the state with the current text/viewport. Returns true when
    /// the state was reset or transitioned.
    pub fn sync(
        &mut self,
        now: Instant,
        config: &MarqueeConfig,
        key: impl Into<String>,
        text_width: usize,
        viewport_width: usize,
    ) -> bool {
        let key = key.into();
        let changed = self.key.as_deref() != Some(key.as_str())
            || self.text_width != text_width
            || self.viewport_width != viewport_width
            || self.gap_columns != config.gap_columns
            || self.max_cycles != config.max_cycles;
        if changed {
            self.key = Some(key);
            self.text_width = text_width;
            self.viewport_width = viewport_width;
            self.offset = 0;
            self.completed_cycles = 0;
            self.gap_columns = config.gap_columns;
            self.max_cycles = config.max_cycles;
            self.phase_started = now;
            if config.enabled && viewport_width > 0 && text_width > viewport_width {
                self.phase = MarqueePhase::StartDelay;
            } else {
                self.phase = MarqueePhase::Stopped;
            }
        }
        if !config.enabled || viewport_width == 0 || text_width <= viewport_width {
            let was_animating = self.phase != MarqueePhase::Stopped;
            self.phase = MarqueePhase::Stopped;
            self.offset = 0;
            return changed || was_animating;
        }
        changed
    }

    pub fn advance(&mut self, now: Instant, config: &MarqueeConfig) -> bool {
        if !config.enabled || self.key.is_none() {
            return false;
        }
        if self.phase == MarqueePhase::Stopped {
            return false;
        }
        let cycle_len = self.text_width.saturating_add(self.gap_columns).max(1);
        let start_delay = Duration::from_millis(config.start_delay_ms);
        let step_interval = Duration::from_millis(config.step_interval_ms.max(1));
        let end_pause = Duration::from_millis(config.end_pause_ms);
        let mut changed = false;
        // Guard against pathological jumps in time (e.g. laptop suspend).
        for _ in 0..10_000 {
            match self.phase {
                MarqueePhase::StartDelay => {
                    if now.saturating_duration_since(self.phase_started) >= start_delay {
                        self.phase = MarqueePhase::Scrolling;
                        self.phase_started = now;
                        changed = true;
                    } else {
                        break;
                    }
                }
                MarqueePhase::Scrolling => {
                    let elapsed = now.saturating_duration_since(self.phase_started);
                    if elapsed < step_interval {
                        break;
                    }
                    let steps = (elapsed.as_millis() / step_interval.as_millis().max(1)) as usize;
                    if steps == 0 {
                        break;
                    }
                    let total = self.offset.saturating_add(steps);
                    let cycles = total / cycle_len;
                    let next_offset = total % cycle_len;
                    self.phase_started += step_interval * steps as u32;
                    self.offset = next_offset;
                    changed = true;
                    if cycles > 0 {
                        self.completed_cycles = self.completed_cycles.saturating_add(cycles as u32);
                        if self.max_cycles > 0 && self.completed_cycles >= self.max_cycles {
                            self.offset = 0;
                            self.phase = MarqueePhase::Stopped;
                            break;
                        }
                        self.offset = 0;
                        self.phase = MarqueePhase::EndPause;
                    }
                }
                MarqueePhase::EndPause => {
                    if now.saturating_duration_since(self.phase_started) >= end_pause {
                        self.offset = 0;
                        self.phase = MarqueePhase::Scrolling;
                        self.phase_started = now;
                        changed = true;
                    } else {
                        break;
                    }
                }
                MarqueePhase::Stopped => break,
            }
        }
        changed
    }

    pub fn next_deadline(&self, now: Instant, config: &MarqueeConfig) -> Option<Duration> {
        if !config.enabled || !self.is_animating() {
            return None;
        }
        let duration = match self.phase {
            MarqueePhase::StartDelay => Duration::from_millis(config.start_delay_ms),
            MarqueePhase::Scrolling => Duration::from_millis(config.step_interval_ms.max(1)),
            MarqueePhase::EndPause => Duration::from_millis(config.end_pause_ms),
            MarqueePhase::Stopped => return None,
        };
        let elapsed = now.saturating_duration_since(self.phase_started);
        Some(
            duration
                .saturating_sub(elapsed)
                .max(Duration::from_millis(1)),
        )
    }

    pub fn visible(&self, text: &str) -> String {
        if self.text_width <= self.viewport_width {
            return text.to_string();
        }
        visible_marquee_slice(text, self.viewport_width, self.offset, self.gap_columns)
    }
}

/// Render text with marquee scrolling when it exceeds the viewport. Falls back
/// to `fallback_truncate` when marquee animation is disabled.
pub fn render_scrolling_text(
    state: &mut MarqueeState,
    now: Instant,
    config: &MarqueeConfig,
    key: impl Into<String>,
    text: &str,
    text_width: usize,
    viewport_width: usize,
    fallback_truncate: fn(&str, usize) -> String,
) -> String {
    state.sync(now, config, key, text_width, viewport_width);
    state.advance(now, config);
    if text_width <= viewport_width {
        text.to_string()
    } else if config.enabled {
        state.visible(text)
    } else {
        fallback_truncate(text, viewport_width)
    }
}

/// Return a viewport_width-wide slice of `text` scrolled by `offset` columns.
/// A blank gap of `gap_columns` is inserted between repeated cycles. Wide
/// characters are never split across the viewport boundary.
pub fn visible_marquee_slice(
    text: &str,
    viewport_width: usize,
    offset: usize,
    gap_columns: usize,
) -> String {
    if viewport_width == 0 {
        return String::new();
    }
    let text_width = text.width();
    if text_width <= viewport_width {
        let mut out = text.to_string();
        let used = out.width();
        if used < viewport_width {
            out.push_str(&" ".repeat(viewport_width - used));
        }
        return out;
    }
    let cycle_len = text_width.saturating_add(gap_columns).max(1);
    let offset = offset % cycle_len;
    let window_end = offset.saturating_add(viewport_width);
    let mut cells: Vec<(char, usize)> = Vec::new();
    let mut total_width = 0usize;
    let mut guard = 0usize;
    while total_width < window_end && guard < 4096 {
        for ch in text.chars() {
            let width = ch.width().unwrap_or(0);
            cells.push((ch, width));
            total_width = total_width.saturating_add(width);
        }
        for _ in 0..gap_columns {
            cells.push((' ', 1));
            total_width = total_width.saturating_add(1);
        }
        guard += 1;
    }
    let mut out = String::new();
    let mut col = 0usize;
    for (ch, width) in cells {
        if width == 0 {
            if col >= offset && col < window_end {
                out.push(ch);
            }
            continue;
        }
        let start = col;
        let end = col.saturating_add(width);
        col = end;
        if end <= offset || start >= window_end {
            continue;
        }
        if start >= offset && end <= window_end {
            out.push(ch);
        } else {
            let overlap_start = start.max(offset);
            let overlap_end = end.min(window_end);
            let overlap = overlap_end.saturating_sub(overlap_start);
            for _ in 0..overlap {
                out.push(' ');
            }
        }
    }
    let used = out.width();
    if used < viewport_width {
        out.push_str(&" ".repeat(viewport_width - used));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> MarqueeConfig {
        MarqueeConfig {
            enabled: true,
            start_delay_ms: 1500,
            step_interval_ms: 200,
            end_pause_ms: 1500,
            gap_columns: 4,
            max_cycles: 2,
        }
    }

    #[test]
    fn test_marquee_slice_ascii_and_wide_chars() {
        assert_eq!(visible_marquee_slice("abcdef", 4, 0, 2), "abcd");
        assert_eq!(visible_marquee_slice("abcdef", 4, 2, 2), "cdef");
        assert_eq!(visible_marquee_slice("abcdef", 4, 6, 2), "  ab");
        assert_eq!(visible_marquee_slice("abcdef", 4, 8, 2), "abcd");
        // Japanese characters have width 2 and must not be split.
        let jp = "日本語ファイル";
        let s = visible_marquee_slice(jp, 5, 1, 2);
        assert_eq!(s.width(), 5);
        let s0 = visible_marquee_slice(jp, 5, 0, 2);
        assert_eq!(s0.width(), 5);
        assert!(s0.starts_with("日本"));
    }

    #[test]
    fn test_marquee_timing_and_max_cycles() {
        let cfg = config();
        let t0 = Instant::now();
        let mut state = MarqueeState::new();
        assert!(state.sync(t0, &cfg, "key", 10, 4));
        assert_eq!(state.phase(), MarqueePhase::StartDelay);
        assert!(!state.advance(t0 + Duration::from_millis(1499), &cfg));
        assert_eq!(state.phase(), MarqueePhase::StartDelay);
        assert!(state.advance(t0 + Duration::from_millis(1500), &cfg));
        assert_eq!(state.phase(), MarqueePhase::Scrolling);
        assert_eq!(state.offset(), 0);
        let start = t0 + Duration::from_millis(1500);
        assert!(state.advance(start + Duration::from_millis(200), &cfg));
        assert_eq!(state.offset(), 1);
        // cycle_len = 10 + 4 = 14; advance to the exact cycle boundary.
        assert!(state.advance(start + Duration::from_millis(200 * 14), &cfg));
        assert_eq!(state.phase(), MarqueePhase::EndPause);
        assert_eq!(state.offset(), 0);
        assert_eq!(state.completed_cycles(), 1);
        // End pause completes and the second cycle runs to the end.
        let cycle_end = start + Duration::from_millis(200 * 14);
        assert!(state.advance(cycle_end + Duration::from_millis(1500), &cfg));
        assert_eq!(state.phase(), MarqueePhase::Scrolling);
        let second_start = cycle_end + Duration::from_millis(1500);
        assert!(state.advance(second_start + Duration::from_millis(200 * 14), &cfg));
        assert_eq!(state.phase(), MarqueePhase::Stopped);
        assert_eq!(state.offset(), 0);
        assert_eq!(state.completed_cycles(), 2);
        assert!(!state.is_animating());
        assert_eq!(state.next_deadline(second_start, &cfg), None);
    }

    #[test]
    fn test_marquee_disabled_and_fitting_text_stops() {
        let t0 = Instant::now();
        let mut cfg = config();
        cfg.enabled = false;
        let mut state = MarqueeState::new();
        state.sync(t0, &cfg, "key", 10, 4);
        assert_eq!(state.phase(), MarqueePhase::Stopped);
        assert_eq!(state.next_deadline(t0, &cfg), None);

        cfg.enabled = true;
        state.sync(t0, &cfg, "key2", 4, 4);
        assert_eq!(state.phase(), MarqueePhase::Stopped);
        assert_eq!(state.visible("abcd"), "abcd");
    }
}
