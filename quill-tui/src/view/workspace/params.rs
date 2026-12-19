//! The parameter window: one row per value, bound in the order shown. The
//! server's description pre-fills rows; the user may add, remove, reorder
//! and retype anything. Nothing is checked against the statement.
use std::sync::atomic::{AtomicU64, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quill_core::query::{Bindings, ParameterInput, ParameterKey, ParameterSpec};
use ratatui::{
    Frame,
    layout::{Constraint, Flex, Layout, Position, Rect},
    text::{Line, Span},
    widgets::{Cell, Clear, Paragraph, Row as TableRow, Table},
};

use crate::{
    component::KeyHint,
    store::queries::QueryName,
    widget::{
        input::{InputEvent, TextInput},
        panel, theme,
    },
};

pub const HINTS: &[KeyHint] = &[
    KeyHint::new("enter", "edit"),
    KeyHint::new("a/A", "add/add named"),
    KeyHint::new("d", "delete"),
    KeyHint::new("J/K", "move"),
    KeyHint::new("n", "null"),
    KeyHint::new("esc/p", "close"),
];
pub const EDIT_HINTS: &[KeyHint] = &[
    KeyHint::new("enter", "keep"),
    KeyHint::new("esc", "discard"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    Name,
    Type,
    Value,
}

impl Column {
    const fn next(self) -> Self {
        match self {
            Self::Name => Self::Type,
            Self::Type | Self::Value => Self::Value,
        }
    }

    const fn prev(self) -> Self {
        match self {
            Self::Value => Self::Type,
            Self::Type | Self::Name => Self::Name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    /// `None` binds by position.
    name: Option<String>,
    /// Display hint from the server, e.g. a Cassandra column.
    label: Option<String>,
    native_type: String,
    /// The type came from the server and has not been edited.
    described: bool,
    value: String,
    null: bool,
}

impl Row {
    fn new(name: Option<String>) -> Self {
        Self {
            name,
            label: None,
            native_type: String::new(),
            described: false,
            value: String::new(),
            null: false,
        }
    }

    fn from_input(name: Option<String>, input: &ParameterInput) -> Self {
        Self {
            native_type: input.native_type().unwrap_or_default().to_owned(),
            value: input.text.clone().unwrap_or_default(),
            null: input.text.is_none(),
            ..Self::new(name)
        }
    }

    fn input(&self) -> ParameterInput {
        let text = (!self.null).then_some(self.value.as_str());
        ParameterInput::new(Some(&self.native_type), text)
    }

    /// Fill what the user has not: the type and the label.
    fn describe(&mut self, spec: &ParameterSpec) {
        if self.native_type.trim().is_empty()
            && let Some(native_type) = &spec.native_type
        {
            self.native_type.clone_from(native_type);
            self.described = true;
        }
        if self.label.is_none() {
            self.label.clone_from(&spec.label);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Idle,
    Describing,
    Checking,
    Error(String),
}

/// What the workspace should do after a key.
#[derive(Debug, PartialEq, Eq)]
pub enum WindowEvent {
    Consumed,
    /// Save the bindings and close, checking the statement first unless
    /// that is already settled.
    Close,
}

pub struct ParamsWindow {
    id: u64,
    query: QueryName,
    positional: bool,
    named: bool,
    rows: Vec<Row>,
    cursor: usize,
    column: Column,
    editing: Option<TextInput>,
    status: Status,
    /// The close check failed and was shown; the next close goes through.
    armed: bool,
}

impl ParamsWindow {
    /// Edit `bindings` for `query`, offering the binding styles the driver
    /// accepts.
    pub fn new(query: QueryName, bindings: &Bindings, positional: bool, named: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let rows = bindings
            .positional
            .iter()
            .map(|input| Row::from_input(None, input))
            .chain(
                bindings
                    .named
                    .iter()
                    .map(|(name, input)| Row::from_input(Some(name.clone()), input)),
            )
            .collect();
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            query,
            positional,
            named,
            rows,
            cursor: 0,
            column: Column::Value,
            editing: None,
            status: Status::Idle,
            armed: false,
        }
    }

    pub const fn id(&self) -> u64 {
        self.id
    }

    pub const fn query(&self) -> &QueryName {
        &self.query
    }

    pub fn hints(&self) -> &'static [KeyHint] {
        if self.editing.is_some() {
            EDIT_HINTS
        } else {
            HINTS
        }
    }

    pub fn describing(&mut self) {
        self.status = Status::Describing;
    }

    pub fn checking(&mut self) {
        self.status = Status::Checking;
    }

    /// Whether a close should skip the statement check.
    pub fn settled(&self) -> bool {
        self.armed || self.status == Status::Checking
    }

    /// The rows as bindings: positional in the order shown, named by name.
    pub fn bindings(&self) -> Bindings {
        let mut bindings = Bindings::new();
        for row in &self.rows {
            match &row.name {
                None => bindings.positional.push(row.input()),
                Some(name) => {
                    bindings.named.insert(name.trim().to_owned(), row.input());
                }
            }
        }
        bindings
    }

    /// Show a describe failure; it never blocks running.
    pub fn error(&mut self, message: String) {
        self.status = Status::Error(message);
    }

    /// The close check failed: show why and let the next close through.
    pub fn check_failed(&mut self, message: String) {
        self.error(message);
        self.armed = true;
    }

    /// Pre-fill from the server's description: missing rows are added,
    /// empty types filled, and nothing the user entered is replaced.
    pub fn prefill(&mut self, specs: &[ParameterSpec]) {
        self.status = Status::Idle;
        for spec in specs {
            let at = match &spec.key {
                ParameterKey::Position(n) => {
                    let mut seen = 0;
                    let found = self.rows.iter().position(|r| {
                        seen += usize::from(r.name.is_none());
                        r.name.is_none() && seen == n.get()
                    });
                    match found {
                        Some(at) => at,
                        None => {
                            let have = self.rows.iter().filter(|r| r.name.is_none()).count();
                            for _ in have..n.get() {
                                self.insert_positional();
                            }
                            self.last_positional()
                        }
                    }
                }
                ParameterKey::Name(name) => {
                    match self.rows.iter().position(|r| r.name.as_ref() == Some(name)) {
                        Some(at) => at,
                        None => {
                            self.rows.push(Row::new(Some(name.clone())));
                            self.rows.len() - 1
                        }
                    }
                }
            };
            self.rows[at].describe(spec);
        }
    }

    /// Positional rows go after the last positional row, before named ones.
    fn insert_positional(&mut self) -> usize {
        let at = self
            .rows
            .iter()
            .rposition(|r| r.name.is_none())
            .map_or(0, |i| i + 1);
        self.rows.insert(at, Row::new(None));
        at
    }

    fn last_positional(&self) -> usize {
        self.rows
            .iter()
            .rposition(|r| r.name.is_none())
            .unwrap_or_default()
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> WindowEvent {
        if let Some(input) = &mut self.editing {
            // Backspace past the start keeps editing rather than cancelling.
            if key.code == KeyCode::Backspace && input.text().is_empty() {
                return WindowEvent::Consumed;
            }
            match input.handle_key(key) {
                InputEvent::Submit => {
                    let text = input.text().to_owned();
                    self.editing = None;
                    self.commit(text);
                }
                InputEvent::Cancel => self.editing = None,
                InputEvent::Edited | InputEvent::Ignored => {}
            }
            return WindowEvent::Consumed;
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc | KeyCode::Char('p') => return WindowEvent::Close,
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Char('J') => self.swap(1),
            KeyCode::Char('K') => self.swap(-1),
            KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => {
                self.column = self.column.prev();
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => {
                self.column = self.column.next();
            }
            KeyCode::Enter | KeyCode::Char('i' | 'e') => self.edit(),
            KeyCode::Char('a') if !shift && self.positional => {
                self.cursor = self.insert_positional();
                self.column = Column::Value;
            }
            KeyCode::Char('A') if self.named => {
                self.rows.push(Row::new(Some(String::new())));
                self.cursor = self.rows.len() - 1;
                self.column = Column::Name;
                self.edit();
            }
            KeyCode::Char('d' | 'x') if self.cursor < self.rows.len() => {
                self.rows.remove(self.cursor);
                self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
            }
            KeyCode::Char('n') => {
                if let Some(row) = self.rows.get_mut(self.cursor) {
                    row.null = !row.null;
                }
            }
            _ => {}
        }
        WindowEvent::Consumed
    }

    fn step(&mut self, by: isize) {
        let last = self.rows.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(by).min(last);
    }

    fn swap(&mut self, by: isize) {
        let to = self.cursor.saturating_add_signed(by);
        if to != self.cursor && to < self.rows.len() {
            self.rows.swap(self.cursor, to);
            self.cursor = to;
        }
    }

    fn edit(&mut self) {
        let Some(row) = self.rows.get(self.cursor) else {
            return;
        };
        let text = match self.column {
            Column::Name => match &row.name {
                Some(name) => name.as_str(),
                // Positions follow row order.
                None => return,
            },
            Column::Type => &row.native_type,
            Column::Value => &row.value,
        };
        self.editing = Some(TextInput::with_text(text));
    }

    fn commit(&mut self, text: String) {
        let Some(row) = self.rows.get_mut(self.cursor) else {
            return;
        };
        match self.column {
            Column::Name => row.name = Some(text),
            Column::Type => {
                row.native_type = text;
                row.described = false;
            }
            Column::Value => {
                row.value = text;
                row.null = false;
            }
        }
    }

    pub fn render(&self, frame: &mut Frame, area: Rect) {
        let height = u16::try_from(self.rows.len().max(1))
            .unwrap_or(u16::MAX)
            .saturating_add(5);
        let [row] = Layout::vertical([Constraint::Length(height.min(area.height))])
            .flex(Flex::Center)
            .areas(area);
        let [area] = Layout::horizontal([Constraint::Length(area.width.min(100))])
            .flex(Flex::Center)
            .areas(row);
        let block = panel::block(&format!("parameters · {}", self.query), true);
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        let [table_area, status_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);

        let mut position = 0;
        let rows: Vec<TableRow> = self
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let name = match &row.name {
                    None => {
                        position += 1;
                        Span::raw(format!("#{position}"))
                    }
                    Some(name) => Span::raw(format!(":{name}")),
                };
                let label = Span::styled(row.label.clone().unwrap_or_default(), theme::DIM);
                let native_type = Span::styled(
                    row.native_type.clone(),
                    if row.described {
                        theme::DIM
                    } else {
                        ratatui::style::Style::new()
                    },
                );
                let value = if row.null {
                    Span::styled("NULL", theme::DIM)
                } else {
                    Span::raw(row.value.clone())
                };
                let selected = i == self.cursor;
                let cell = |span: Span<'static>, column: Column| {
                    let cell = Cell::from(span);
                    if selected && column == self.column {
                        cell.style(theme::CELL_CURSOR)
                    } else {
                        cell
                    }
                };
                let editing = |column: Column, span: Span<'static>| match &self.editing {
                    Some(input) if selected && column == self.column => {
                        Span::raw(input.text().to_owned())
                    }
                    _ => span,
                };
                let line = TableRow::new([
                    cell(editing(Column::Name, name), Column::Name),
                    Cell::from(label),
                    cell(editing(Column::Type, native_type), Column::Type),
                    cell(editing(Column::Value, value), Column::Value),
                ]);
                if selected {
                    line.style(theme::ROW_CURSOR)
                } else {
                    line
                }
            })
            .collect();
        let widths = [
            Constraint::Length(16),
            Constraint::Length(12),
            Constraint::Length(24),
            Constraint::Min(10),
        ];
        let header = TableRow::new(["key", "label", "type", "value"]).style(theme::TITLE);
        frame.render_widget(
            Table::new(rows, widths).header(header).column_spacing(1),
            table_area,
        );
        if self.rows.is_empty() {
            let mut hint = Vec::new();
            if self.positional {
                hint.push("a adds a positional value");
            }
            if self.named {
                hint.push("A adds a named value");
            }
            let empty = Paragraph::new(hint.join(" · ")).style(theme::DIM);
            frame.render_widget(
                empty,
                table_area.offset(ratatui::layout::Offset { x: 0, y: 1 }),
            );
        }
        let status = match &self.status {
            Status::Idle => Line::styled("bound in order shown; unchecked", theme::DIM),
            Status::Describing => Line::styled("describing…", theme::PENDING),
            Status::Checking => {
                Line::styled("checking statement… close again to skip", theme::PENDING)
            }
            Status::Error(message) => Line::styled(
                if self.armed {
                    format!("{message} · close again to keep anyway")
                } else {
                    message.clone()
                },
                theme::ERROR,
            ),
        };
        frame.render_widget(Paragraph::new(status), status_area);
        if let Some(input) = &self.editing {
            let x = match self.column {
                Column::Name => 0,
                Column::Type => 30,
                Column::Value => 55,
            };
            let y = u16::try_from(self.cursor)
                .unwrap_or(u16::MAX)
                .saturating_add(1);
            let cursor = Position::new(
                table_area
                    .x
                    .saturating_add(x)
                    .saturating_add(input.width())
                    .min(table_area.right().saturating_sub(1)),
                table_area
                    .y
                    .saturating_add(y)
                    .min(table_area.bottom().saturating_sub(1)),
            );
            frame.set_cursor_position(cursor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(window: &mut ParamsWindow, code: KeyCode) -> WindowEvent {
        window.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(window: &mut ParamsWindow, text: &str) {
        for c in text.chars() {
            press(window, KeyCode::Char(c));
        }
        press(window, KeyCode::Enter);
    }

    fn window() -> ParamsWindow {
        ParamsWindow::new(QueryName::parse("q").unwrap(), &Bindings::new(), true, true)
    }

    fn spec(key: ParameterKey, native_type: &str) -> ParameterSpec {
        ParameterSpec {
            key,
            native_type: Some(native_type.into()),
            label: None,
        }
    }

    #[test]
    fn rows_bind_in_order_shown() {
        let mut w = window();
        press(&mut w, KeyCode::Char('a'));
        press(&mut w, KeyCode::Enter);
        typed(&mut w, "1");
        press(&mut w, KeyCode::Char('a'));
        press(&mut w, KeyCode::Enter);
        typed(&mut w, "2");
        press(&mut w, KeyCode::Char('n'));
        press(&mut w, KeyCode::Char('K'));
        let bindings = w.bindings();
        assert_eq!(
            bindings.positional,
            [
                ParameterInput::null(None),
                ParameterInput::new(None, Some("1"))
            ]
        );
        press(&mut w, KeyCode::Char('d'));
        assert_eq!(w.bindings().positional.len(), 1);
    }

    #[test]
    fn named_rows_start_by_naming() {
        let mut w = window();
        press(&mut w, KeyCode::Char('A'));
        typed(&mut w, "id");
        press(&mut w, KeyCode::Tab);
        press(&mut w, KeyCode::Enter);
        typed(&mut w, "Int64");
        press(&mut w, KeyCode::Tab);
        press(&mut w, KeyCode::Enter);
        typed(&mut w, "7");
        assert_eq!(
            w.bindings().named.get("id"),
            Some(&ParameterInput::new(Some("Int64"), Some("7")))
        );
    }

    #[test]
    fn prefill_adds_rows_and_fills_only_empty_types() {
        let mut bindings = Bindings::new();
        bindings
            .positional
            .push(ParameterInput::new(Some("text"), Some("x")));
        let mut w = ParamsWindow::new(QueryName::parse("q").unwrap(), &bindings, true, true);
        w.prefill(&[
            spec(ParameterKey::nth(0), "int8"),
            spec(ParameterKey::nth(2), "uuid"),
            spec(ParameterKey::Name("limit".into()), "UInt64"),
        ]);
        let bindings = w.bindings();
        let types: Vec<_> = bindings
            .positional
            .iter()
            .map(|p| p.native_type().map(str::to_owned))
            .collect();
        assert_eq!(types, [Some("text".into()), None, Some("uuid".into())]);
        assert_eq!(
            bindings.named.get("limit").and_then(|p| p.native_type()),
            Some("UInt64")
        );
    }

    #[test]
    fn backspace_on_empty_keeps_editing() {
        let mut w = window();
        press(&mut w, KeyCode::Char('a'));
        press(&mut w, KeyCode::Enter);
        press(&mut w, KeyCode::Backspace);
        assert!(w.editing.is_some());
        press(&mut w, KeyCode::Esc);
        assert!(w.editing.is_none());
        assert_eq!(press(&mut w, KeyCode::Esc), WindowEvent::Close);
    }

    #[test]
    fn styles_the_driver_lacks_are_not_offered() {
        let mut w = ParamsWindow::new(
            QueryName::parse("q").unwrap(),
            &Bindings::new(),
            true,
            false,
        );
        press(&mut w, KeyCode::Char('A'));
        assert!(w.rows.is_empty());
        press(&mut w, KeyCode::Char('a'));
        assert_eq!(w.rows.len(), 1);
    }

    #[test]
    fn a_failed_check_lets_the_next_close_through() {
        let mut w = window();
        assert!(!w.settled());
        w.check_failed("cannot insert multiple commands".into());
        assert!(w.settled());
    }
}
