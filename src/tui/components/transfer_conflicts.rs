//! Standalone transfer conflict selector. No filesystem operations are performed.
//! Space marks rows; bulk commands apply to marked rows, or all if none are marked.
//! Suggestions only avoid names visible here. The caller must revalidate all
//! destination availability and overwrite capabilities when executing.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::core::transfer::{validate_transfer_basename, ConflictDecision};
use crate::core::BackendKind;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
    Frame,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryType {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    Unresolved,
    Overwrite,
    SaveAs(String),
    Skip,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferConflict {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub destination_kind: BackendKind,
    pub source_type: EntryType,
    pub destination_type: EntryType,
    /// Supplied by the caller; never inferred from metadata.
    pub overwrite_supported: bool,
    choice: ConflictChoice,
    marked: bool,
}

impl TransferConflict {
    pub fn new(
        source: PathBuf,
        destination: PathBuf,
        destination_kind: BackendKind,
        source_type: EntryType,
        destination_type: EntryType,
        overwrite_supported: bool,
    ) -> Self {
        Self {
            source,
            destination,
            destination_kind,
            source_type,
            destination_type,
            overwrite_supported,
            choice: ConflictChoice::Unresolved,
            marked: false,
        }
    }

    pub fn choice(&self) -> &ConflictChoice {
        &self.choice
    }
    pub fn marked(&self) -> bool {
        self.marked
    }
    pub fn can_overwrite(&self) -> bool {
        self.overwrite_supported
            && self.source_type != EntryType::Symlink
            && self.destination_type != EntryType::Symlink
    }
}

pub fn validate_basename(kind: BackendKind, name: &str) -> Result<(), &'static str> {
    validate_transfer_basename(kind, OsStr::new(name))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictAction {
    None,
    Changed,
    Submit,
    Cancel,
}

struct EditState {
    index: usize,
    text: String,
    cursor: usize,
}

pub struct TransferConflicts {
    conflicts: Vec<TransferConflict>,
    list: ListState,
    list_area: Rect,
    detail_area: Rect,
    detail_scroll: u16,
    detail_scroll_limit: u16,
    buttons: [Rect; 8],
    edit: Option<EditState>,
    message: Option<String>,
}

impl TransferConflicts {
    pub fn new(conflicts: Vec<TransferConflict>) -> Self {
        let mut list = ListState::default();
        if !conflicts.is_empty() {
            list.select(Some(0));
        }
        Self {
            conflicts,
            list,
            list_area: Rect::default(),
            detail_area: Rect::default(),
            detail_scroll: 0,
            detail_scroll_limit: 0,
            buttons: [Rect::default(); 8],
            edit: None,
            message: None,
        }
    }
    pub fn conflicts(&self) -> &[TransferConflict] {
        &self.conflicts
    }
    pub fn selected(&self) -> Option<usize> {
        self.list.selected()
    }
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
    pub fn editing_name(&self) -> Option<&str> {
        self.edit.as_ref().map(|e| e.text.as_str())
    }
    pub fn set_marked(&mut self, index: usize, marked: bool) -> bool {
        if let Some(entry) = self.conflicts.get_mut(index) {
            entry.marked = marked;
            true
        } else {
            false
        }
    }
    pub fn set_choice(&mut self, index: usize, choice: ConflictChoice) -> Result<(), String> {
        let entry = self.conflicts.get(index).ok_or("Invalid conflict index")?;
        if choice == ConflictChoice::Overwrite && !entry.can_overwrite() {
            return Err("Overwrite is unavailable for this conflict".into());
        }
        if let ConflictChoice::SaveAs(name) = &choice {
            validate_basename(entry.destination_kind, name).map_err(str::to_owned)?;
            let target = entry.destination.with_file_name(name);
            if self.conflicts.iter().enumerate().any(|(i, other)| {
                other.destination == target
                    || (i != index
                        && matches!(&other.choice, ConflictChoice::SaveAs(n)
                    if other.destination.with_file_name(n) == target))
            }) {
                return Err("Save-as name conflicts with another destination".into());
            }
        }
        self.conflicts[index].choice = choice;
        Ok(())
    }
    /// Deterministic suggestion; does not query the destination. Non-UTF-8
    /// filenames are suggested through their lossy display form because the
    /// inline editor edits UTF-8 text; the caller revalidates the final name.
    pub fn suggest_name(&self, index: usize) -> Option<String> {
        let entry = self.conflicts.get(index)?;
        let raw = entry.destination.file_name()?.to_string_lossy();
        let name = raw.as_ref();
        let (stem, extension) =
            if let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) {
                if !ext.is_empty() {
                    name.split_at(name.len() - ext.len() - 1)
                } else {
                    (name, "")
                }
            } else {
                (name, "")
            };
        for number in 1u64.. {
            let suffix = if number == 1 {
                " (copy)".to_owned()
            } else {
                format!(" (copy {number})")
            };
            let name = format!("{stem}{suffix}{extension}");
            if validate_basename(entry.destination_kind, &name).is_err() {
                continue;
            }
            let target = entry.destination.with_file_name(&name);
            if !self.conflicts.iter().enumerate().any(|(i, other)| {
                other.destination == target
                    || (i != index
                        && matches!(&other.choice, ConflictChoice::SaveAs(n)
                    if other.destination.with_file_name(n) == target))
            }) {
                return Some(name);
            }
        }
        None
    }
    /// Restore decisions from a previous rejection so the user can adjust
    /// only the conflicting entries.
    pub fn restore_decisions(&mut self, decisions: &[ConflictDecision], message: Option<String>) {
        for (entry, decision) in self.conflicts.iter_mut().zip(decisions.iter()) {
            let choice = match decision {
                ConflictDecision::Overwrite => {
                    if entry.can_overwrite() {
                        Some(ConflictChoice::Overwrite)
                    } else {
                        None
                    }
                }
                ConflictDecision::Skip => Some(ConflictChoice::Skip),
                ConflictDecision::SaveAs(path) => path
                    .file_name()
                    .map(|name| ConflictChoice::SaveAs(name.to_string_lossy().into_owned())),
            };
            if let Some(choice) = choice {
                entry.choice = choice;
            }
        }
        self.message = message;
        self.edit = None;
        self.detail_scroll = 0;
    }
    pub fn set_message(&mut self, message: impl Into<String>) {
        self.message = Some(message.into());
    }
    pub fn can_submit(&self) -> bool {
        !self.conflicts.is_empty()
            && self.edit.is_none()
            && self.conflicts.iter().all(|e| match &e.choice {
                ConflictChoice::Unresolved => false,
                ConflictChoice::Overwrite => e.can_overwrite(),
                ConflictChoice::SaveAs(name) => validate_basename(e.destination_kind, name).is_ok(),
                ConflictChoice::Skip => true,
            })
    }
    fn select_delta(&mut self, delta: isize) {
        if !self.conflicts.is_empty() {
            let previous = self.selected();
            self.list.select(Some(
                self.selected()
                    .unwrap_or(0)
                    .saturating_add_signed(delta)
                    .min(self.conflicts.len() - 1),
            ));
            if self.selected() != previous {
                self.detail_scroll = 0;
            }
        }
    }
    fn bulk(&mut self, key: char) {
        let marked = self.conflicts.iter().any(|e| e.marked);
        let indices: Vec<_> = self
            .conflicts
            .iter()
            .enumerate()
            .filter_map(|(i, e)| (!marked || e.marked).then_some(i))
            .collect();
        let mut unavailable = 0;
        for i in indices {
            let choice = match key {
                'O' => Some(ConflictChoice::Overwrite),
                'S' => self.suggest_name(i).map(ConflictChoice::SaveAs),
                _ => Some(ConflictChoice::Skip),
            };
            if choice.map_or(true, |choice| self.set_choice(i, choice).is_err()) {
                unavailable += 1;
            }
        }
        self.message =
            (unavailable > 0).then(|| format!("{unavailable} conflict(s) could not be changed"));
    }
    fn begin_edit(&mut self, index: usize) {
        let name = match &self.conflicts[index].choice {
            ConflictChoice::SaveAs(name) => Some(name.clone()),
            _ => self.suggest_name(index),
        };
        let text = name.unwrap_or_else(|| {
            self.conflicts[index]
                .destination
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        let cursor = text.len();
        self.edit = Some(EditState {
            index,
            text,
            cursor,
        });
        self.message = None;
        self.detail_scroll = 0;
    }
    fn submit(&mut self) -> ConflictAction {
        if self.can_submit() {
            ConflictAction::Submit
        } else {
            self.message = Some("Resolve every conflict before submitting".into());
            ConflictAction::Changed
        }
    }
    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .title(" Transfer conflicts ")
            .borders(Borders::ALL);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let button_rows = if inner.height >= 5 { 2 } else { 0 };
        let help_rows = if inner.height >= 7 { 1 } else { 0 };
        let content_height = inner.height.saturating_sub(button_rows + help_rows);
        let list_height = if content_height >= 2 {
            content_height / 2
        } else {
            0
        };
        let detail_height = content_height.saturating_sub(list_height);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(list_height),
                Constraint::Length(detail_height),
                Constraint::Length(help_rows),
                Constraint::Length(button_rows / 2),
                Constraint::Length(button_rows / 2),
            ])
            .split(inner);
        self.list_area = chunks[0];
        let rows: Vec<_> = self
            .conflicts
            .iter()
            .map(|e| {
                let choice = match &e.choice {
                    ConflictChoice::Unresolved => "?".into(),
                    ConflictChoice::Overwrite => "overwrite".into(),
                    ConflictChoice::SaveAs(name) => format!("save as {name}"),
                    ConflictChoice::Skip => "skip".into(),
                };
                ListItem::new(format!(
                    "{} {} -> {} [{choice}]",
                    if e.marked { "[x]" } else { "[ ]" },
                    e.source.display(),
                    e.destination.display()
                ))
            })
            .collect();
        frame.render_stateful_widget(
            List::new(rows).highlight_style(Style::default().bg(Color::Blue).fg(Color::White)),
            self.list_area,
            &mut self.list,
        );
        let edit_detail = if let Some(edit) = &self.edit {
            let text = format!(
                "{}│{}",
                &edit.text[..edit.cursor],
                &edit.text[edit.cursor..]
            );
            format!("Edit name: {text}\nEnter accept / Esc cancel\n")
        } else {
            String::new()
        };
        let detail = if let Some(e) = self.selected().and_then(|i| self.conflicts.get(i)) {
            let choice = match &e.choice {
                ConflictChoice::Unresolved => "Unresolved".to_owned(),
                ConflictChoice::Overwrite => "Overwrite".to_owned(),
                ConflictChoice::SaveAs(name) => format!("Save as: {name}"),
                ConflictChoice::Skip => "Skip".to_owned(),
            };
            format!(
                "{edit_detail}{}Source: {}\nDestination: {}\nChoice: {choice}\n{:?} -> {:?}; overwrite {}",
                self.message.as_ref().map(|m| format!("{m}\n")).unwrap_or_default(),
                e.source.display(),
                e.destination.display(),
                e.source_type,
                e.destination_type,
                if e.can_overwrite() {
                    "available"
                } else {
                    "unavailable"
                }
            )
        } else {
            "No conflicts".into()
        };
        self.detail_area = chunks[1];
        // A conservative bound keeps every wrapped line reachable without
        // depending on ratatui's unstable rendered-line-count API.
        self.detail_scroll_limit = u16::try_from(detail.chars().count()).unwrap_or(u16::MAX);
        self.detail_scroll = self.detail_scroll.min(self.detail_scroll_limit);
        frame.render_widget(
            Paragraph::new(detail)
                .wrap(Wrap { trim: false })
                .scroll((self.detail_scroll, 0)),
            self.detail_area,
        );
        frame.render_widget(
            Paragraph::new("Space mark  [/] detail scroll  O/S/K marked or all"),
            chunks[2],
        );
        for (row, labels) in [
            ["o One", "s Edit", "k One", "Enter"],
            ["O Bulk", "S Bulk", "K Bulk", "Esc"],
        ]
        .iter()
        .enumerate()
        {
            let buttons = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Ratio(1, 4); 4])
                .split(chunks[3 + row]);
            for (column, label) in labels.iter().enumerate() {
                self.buttons[row * 4 + column] = buttons[column];
                frame.render_widget(Paragraph::new(*label), buttons[column]);
            }
        }
    }
    pub fn handle_event(&mut self, event: &Event) -> ConflictAction {
        if self.edit.is_some() {
            match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                    KeyCode::Up if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.detail_scroll = self.detail_scroll.saturating_sub(1);
                    }
                    KeyCode::Down if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.detail_scroll = self
                            .detail_scroll
                            .saturating_add(1)
                            .min(self.detail_scroll_limit);
                    }
                    KeyCode::Esc => {
                        self.edit = None;
                        self.message = None;
                    }
                    KeyCode::Enter => {
                        let edit = self.edit.as_ref().unwrap();
                        match self.set_choice(edit.index, ConflictChoice::SaveAs(edit.text.clone()))
                        {
                            Ok(()) => {
                                self.edit = None;
                                self.message = None;
                            }
                            Err(e) => self.message = Some(e),
                        }
                    }
                    KeyCode::Backspace => {
                        let e = self.edit.as_mut().unwrap();
                        if let Some((start, _)) = e.text[..e.cursor].char_indices().next_back() {
                            e.text.drain(start..e.cursor);
                            e.cursor = start;
                        }
                    }
                    KeyCode::Delete => {
                        let e = self.edit.as_mut().unwrap();
                        if let Some(c) = e.text[e.cursor..].chars().next() {
                            e.text.drain(e.cursor..e.cursor + c.len_utf8());
                        }
                    }
                    KeyCode::Left => {
                        let e = self.edit.as_mut().unwrap();
                        if let Some((start, _)) = e.text[..e.cursor].char_indices().next_back() {
                            e.cursor = start;
                        }
                    }
                    KeyCode::Right => {
                        let e = self.edit.as_mut().unwrap();
                        if let Some(c) = e.text[e.cursor..].chars().next() {
                            e.cursor += c.len_utf8();
                        }
                    }
                    KeyCode::Home => self.edit.as_mut().unwrap().cursor = 0,
                    KeyCode::End => {
                        let e = self.edit.as_mut().unwrap();
                        e.cursor = e.text.len();
                    }
                    KeyCode::Char(c)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        let e = self.edit.as_mut().unwrap();
                        e.text.insert(e.cursor, c);
                        e.cursor += c.len_utf8();
                    }
                    _ => return ConflictAction::None,
                },
                Event::Paste(text) => {
                    let e = self.edit.as_mut().unwrap();
                    e.text.insert_str(e.cursor, text);
                    e.cursor += text.len();
                }
                Event::Mouse(mouse) if contains(self.detail_area, mouse.column, mouse.row) => {
                    match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            self.detail_scroll = self.detail_scroll.saturating_sub(1)
                        }
                        MouseEventKind::ScrollDown => {
                            self.detail_scroll = self
                                .detail_scroll
                                .saturating_add(1)
                                .min(self.detail_scroll_limit)
                        }
                        _ => return ConflictAction::None,
                    }
                }
                _ => return ConflictAction::None,
            }
            return ConflictAction::Changed;
        }
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                match key.code {
                    KeyCode::Esc => return ConflictAction::Cancel,
                    KeyCode::Enter => return self.submit(),
                    KeyCode::Up => self.select_delta(-1),
                    KeyCode::Down => self.select_delta(1),
                    KeyCode::PageUp => self.select_delta(-(self.list_area.height.max(1) as isize)),
                    KeyCode::PageDown => self.select_delta(self.list_area.height.max(1) as isize),
                    KeyCode::Home if !self.conflicts.is_empty() => {
                        self.list.select(Some(0));
                        self.detail_scroll = 0;
                    }
                    KeyCode::End if !self.conflicts.is_empty() => {
                        self.list.select(Some(self.conflicts.len() - 1));
                        self.detail_scroll = 0;
                    }
                    KeyCode::Char('[') => self.detail_scroll = self.detail_scroll.saturating_sub(1),
                    KeyCode::Char(']') => {
                        self.detail_scroll = self
                            .detail_scroll
                            .saturating_add(1)
                            .min(self.detail_scroll_limit)
                    }
                    KeyCode::Char('A') => self.conflicts.iter_mut().for_each(|e| e.marked = true),
                    KeyCode::Char('I') => {
                        self.conflicts.iter_mut().for_each(|e| e.marked = !e.marked)
                    }
                    KeyCode::Char(c @ ('O' | 'S' | 'K')) => self.bulk(c),
                    KeyCode::Char(' ') => {
                        if let Some(i) = self.selected() {
                            self.conflicts[i].marked = !self.conflicts[i].marked;
                        }
                    }
                    KeyCode::Char('o' | 'k') => {
                        if let Some(i) = self.selected() {
                            let choice = if key.code == KeyCode::Char('o') {
                                ConflictChoice::Overwrite
                            } else {
                                ConflictChoice::Skip
                            };
                            self.message = self.set_choice(i, choice).err();
                        }
                    }
                    KeyCode::Char('s') => {
                        if let Some(i) = self.selected() {
                            self.begin_edit(i);
                        }
                    }
                    _ => return ConflictAction::None,
                }
                ConflictAction::Changed
            }
            Event::Mouse(mouse) => {
                let (x, y) = (mouse.column, mouse.row);
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        if contains(self.list_area, x, y) {
                            let i = self
                                .list
                                .offset()
                                .saturating_add((y - self.list_area.y) as usize);
                            if i < self.conflicts.len() {
                                if self.selected() != Some(i) {
                                    self.detail_scroll = 0;
                                }
                                self.list.select(Some(i));
                                if x.saturating_sub(self.list_area.x) < 3 {
                                    self.conflicts[i].marked = !self.conflicts[i].marked;
                                }
                            }
                        } else if let Some(button) =
                            self.buttons.iter().position(|r| contains(*r, x, y))
                        {
                            match button {
                                0 | 2 => {
                                    if let Some(i) = self.selected() {
                                        let choice = if button == 0 {
                                            ConflictChoice::Overwrite
                                        } else {
                                            ConflictChoice::Skip
                                        };
                                        self.message = self.set_choice(i, choice).err();
                                    }
                                }
                                1 => {
                                    if let Some(i) = self.selected() {
                                        self.begin_edit(i);
                                    }
                                }
                                3 => return self.submit(),
                                4 => self.bulk('O'),
                                5 => self.bulk('S'),
                                6 => self.bulk('K'),
                                _ => return ConflictAction::Cancel,
                            }
                        } else {
                            return ConflictAction::None;
                        }
                        ConflictAction::Changed
                    }
                    MouseEventKind::ScrollUp if contains(self.list_area, x, y) => {
                        self.select_delta(-1);
                        ConflictAction::Changed
                    }
                    MouseEventKind::ScrollDown if contains(self.list_area, x, y) => {
                        self.select_delta(1);
                        ConflictAction::Changed
                    }
                    MouseEventKind::ScrollUp if contains(self.detail_area, x, y) => {
                        self.detail_scroll = self.detail_scroll.saturating_sub(1);
                        ConflictAction::Changed
                    }
                    MouseEventKind::ScrollDown if contains(self.detail_area, x, y) => {
                        self.detail_scroll = self
                            .detail_scroll
                            .saturating_add(1)
                            .min(self.detail_scroll_limit);
                        ConflictAction::Changed
                    }
                    _ => ConflictAction::None,
                }
            }
            _ => ConflictAction::None,
        }
    }
}

fn contains(rect: Rect, x: u16, y: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && x >= rect.x
        && x < rect.right()
        && y >= rect.y
        && y < rect.bottom()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, MouseEvent};
    use ratatui::{backend::TestBackend, Terminal};

    fn conflict(
        name: &str,
        source: EntryType,
        destination: EntryType,
        allow: bool,
    ) -> TransferConflict {
        TransferConflict::new(
            PathBuf::from("/source").join(name),
            PathBuf::from("/destination").join(name),
            BackendKind::Local,
            source,
            destination,
            allow,
        )
    }
    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn overwrite_requires_capability_and_no_symlinks() {
        let mut state = TransferConflicts::new(vec![
            conflict("a", EntryType::File, EntryType::File, true),
            conflict("b", EntryType::File, EntryType::File, false),
            conflict("c", EntryType::Symlink, EntryType::File, true),
            conflict("d", EntryType::File, EntryType::Symlink, true),
        ]);
        assert!(state.set_choice(0, ConflictChoice::Overwrite).is_ok());
        for i in 1..4 {
            assert!(state.set_choice(i, ConflictChoice::Overwrite).is_err());
            assert_eq!(state.conflicts()[i].choice(), &ConflictChoice::Unresolved);
        }
        state.handle_event(&key(KeyCode::Char('O')));
        assert!(state.message().unwrap().contains('3'));
        assert!(!state.can_submit());
    }

    #[test]
    fn names_reject_invalid_values_and_known_collisions() {
        let mut state = TransferConflicts::new(vec![
            conflict("a.txt", EntryType::File, EntryType::File, true),
            conflict("b.txt", EntryType::File, EntryType::File, true),
        ]);
        for name in ["", ".", "..", "../x", "x/y", "x\0", "b.txt"] {
            assert!(state
                .set_choice(0, ConflictChoice::SaveAs(name.into()))
                .is_err());
        }
        state
            .set_choice(0, ConflictChoice::SaveAs("new.txt".into()))
            .unwrap();
        assert!(state
            .set_choice(1, ConflictChoice::SaveAs("new.txt".into()))
            .is_err());
        state.set_choice(1, ConflictChoice::Skip).unwrap();
        assert_eq!(
            state.handle_event(&key(KeyCode::Enter)),
            ConflictAction::Submit
        );
    }

    #[test]
    fn validation_uses_backend_syntax_and_handles_non_utf8_suggestions() {
        let mut state = TransferConflicts::new(vec![TransferConflict::new(
            PathBuf::from("/source/a"),
            PathBuf::from("/destination/a"),
            BackendKind::OneDrive,
            EntryType::File,
            EntryType::File,
            true,
        )]);
        for name in [
            "bad/name",
            "bad\\name",
            "bad:name",
            "bad\nname",
            "trail ",
            "trail.",
        ] {
            assert!(state
                .set_choice(0, ConflictChoice::SaveAs(name.into()))
                .is_err());
        }
        assert!(state
            .set_choice(0, ConflictChoice::SaveAs("ok name.txt".into()))
            .is_ok());

        let mut local = TransferConflicts::new(vec![TransferConflict::new(
            PathBuf::from("/source/a"),
            PathBuf::from("/destination/a"),
            BackendKind::Local,
            EntryType::File,
            EntryType::File,
            true,
        )]);
        assert!(local
            .set_choice(0, ConflictChoice::SaveAs("back\\slash".into()))
            .is_ok());

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let non_utf8 = PathBuf::from(std::ffi::OsString::from_vec(vec![b'a', 0xff, b'b']));
            let mut non_utf8_state = TransferConflicts::new(vec![TransferConflict::new(
                non_utf8.clone(),
                non_utf8,
                BackendKind::Local,
                EntryType::File,
                EntryType::File,
                true,
            )]);
            let suggestion = non_utf8_state.suggest_name(0).expect("lossy suggestion");
            assert!(suggestion.contains("(copy)"));
            non_utf8_state.handle_event(&key(KeyCode::Char('s')));
            assert!(non_utf8_state.editing_name().is_some());
        }
    }

    #[test]
    fn restore_decisions_preserves_previous_choices_and_message() {
        let mut state = TransferConflicts::new(vec![
            conflict("a.txt", EntryType::File, EntryType::File, true),
            conflict("b.txt", EntryType::File, EntryType::File, true),
        ]);
        state.restore_decisions(
            &[
                ConflictDecision::SaveAs(PathBuf::from("/destination/renamed.txt")),
                ConflictDecision::Skip,
            ],
            Some("Save-as destination already exists".into()),
        );
        assert_eq!(
            state.conflicts()[0].choice(),
            &ConflictChoice::SaveAs("renamed.txt".into())
        );
        assert_eq!(state.conflicts()[1].choice(), &ConflictChoice::Skip);
        assert_eq!(state.message(), Some("Save-as destination already exists"));
        assert!(state.can_submit());
    }

    #[test]
    fn bulk_respects_marks_and_suggests_unique_names() {
        let mut state = TransferConflicts::new(vec![
            conflict("a.txt", EntryType::File, EntryType::File, true),
            conflict("a (copy).txt", EntryType::File, EntryType::File, true),
            conflict(".hidden", EntryType::File, EntryType::File, true),
        ]);
        state.set_marked(0, true);
        state.handle_event(&key(KeyCode::Char('S')));
        assert_eq!(
            state.conflicts()[0].choice(),
            &ConflictChoice::SaveAs("a (copy 2).txt".into())
        );
        assert_eq!(state.conflicts()[1].choice(), &ConflictChoice::Unresolved);
        state.set_marked(0, false);
        state.handle_event(&key(KeyCode::Char('S')));
        assert_eq!(
            state.conflicts()[2].choice(),
            &ConflictChoice::SaveAs(".hidden (copy)".into())
        );
        assert!(state.can_submit());
    }

    #[test]
    fn edit_error_and_cancel_preserve_previous_choice() {
        let mut state =
            TransferConflicts::new(vec![conflict("a", EntryType::File, EntryType::File, true)]);
        state.set_choice(0, ConflictChoice::Skip).unwrap();
        state.handle_event(&key(KeyCode::Char('s')));
        state.handle_event(&key(KeyCode::Home));
        state.handle_event(&key(KeyCode::Char('/')));
        state.handle_event(&key(KeyCode::Enter));
        assert!(state.message().is_some());
        assert!(state.editing_name().is_some());
        state.handle_event(&key(KeyCode::Esc));
        assert_eq!(state.conflicts()[0].choice(), &ConflictChoice::Skip);
        state.handle_event(&key(KeyCode::Char('s')));
        state.handle_event(&Event::Paste("é".into()));
        state.handle_event(&key(KeyCode::Left));
        state.handle_event(&key(KeyCode::Delete));
        state.handle_event(&key(KeyCode::Enter));
        assert_eq!(
            state.conflicts()[0].choice(),
            &ConflictChoice::SaveAs("a (copy)".into())
        );
    }

    #[test]
    fn mouse_selection_and_narrow_render() {
        let mut state = TransferConflicts::new(
            (0..10)
                .map(|i| conflict(&format!("{i}"), EntryType::File, EntryType::File, true))
                .collect(),
        );
        for (width, height) in [(0, 0), (1, 1), (2, 2), (8, 4), (60, 9)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| state.draw(frame, frame.area()))
                .unwrap();
        }
        let mouse = |kind, column, row| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let area = state.list_area;
        state.handle_event(&mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y,
        ));
        assert!(state.conflicts()[0].marked());
        state.handle_event(&mouse(MouseEventKind::ScrollDown, area.x, area.y));
        assert_eq!(state.selected(), Some(1));
        let button = state.buttons[6];
        state.handle_event(&mouse(
            MouseEventKind::Down(MouseButton::Left),
            button.x,
            button.y,
        ));
        assert_eq!(state.conflicts()[0].choice(), &ConflictChoice::Skip);
        assert_eq!(state.conflicts()[1].choice(), &ConflictChoice::Unresolved);
    }

    #[test]
    fn narrow_details_and_individual_mouse_choices() {
        let mut state = TransferConflicts::new(vec![
            conflict("alpha.txt", EntryType::File, EntryType::File, true),
            conflict("beta.txt", EntryType::File, EntryType::File, true),
        ]);
        state.handle_event(&key(KeyCode::Char('S')));
        let mut terminal = Terminal::new(TestBackend::new(20, 9)).unwrap();
        let mut seen = String::new();
        for _ in 0..50 {
            terminal
                .draw(|frame| state.draw(frame, frame.area()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            for y in state.detail_area.y..state.detail_area.bottom() {
                for x in state.detail_area.x..state.detail_area.right() {
                    seen.push_str(buffer[(x, y)].symbol());
                }
                seen.push('\n');
            }
            state.handle_event(&key(KeyCode::Char(']')));
        }
        assert!(seen.contains("Source:"));
        assert!(seen.contains("Destination:"));
        assert!(seen.contains("Choice:"));
        assert!(seen.contains("alpha (copy).txt"));
        assert!(seen.contains("/source/alpha.txt"));
        assert!(seen.contains("/destination/"));

        terminal
            .draw(|frame| state.draw(frame, frame.area()))
            .unwrap();
        let button = state.buttons[2];
        state.handle_event(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: button.x,
            row: button.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(state.conflicts()[0].choice(), &ConflictChoice::Skip);
        assert!(matches!(
            state.conflicts()[1].choice(),
            ConflictChoice::SaveAs(_)
        ));
    }
}
