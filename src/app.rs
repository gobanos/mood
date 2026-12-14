//! The picker's state and what each key does to it. No I/O: the caller runs
//! the returned commands and feeds their results back.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::text::Span;

use crate::emoji::Emojis;
use crate::expiry::Expiry;
use crate::status::{Status, Suggestion};

pub struct Item {
    /// As the LLM wrote it.
    pub original: Status,
    /// After edits.
    pub current: Status,
    /// The LLM's note on `original`, empty when it gave none.
    pub note: String,
}

impl Item {
    pub fn edited(&self) -> bool {
        self.current != self.original
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Mood,
    Expiry,
    /// The status under the cursor.
    Status,
    /// A one-off instruction for the next generation.
    Hint,
}

/// Two clicks on the same item closer than this publish it.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Where the last draw put what can be clicked, in screen cells.
#[derive(Debug, Default)]
pub struct Hits {
    /// The suggestions box.
    pub list: Rect,
    /// Each visible item's rows, note included, with its index.
    pub items: Vec<(Rect, usize)>,
    /// The emoji popup, border included.
    pub popup: Rect,
    /// Each popup name's row, with its index.
    pub completions: Vec<(Rect, usize)>,
    /// The edited field, from its text's first cell to the end of the row.
    pub field: Rect,
}

fn find<T: Copy>(hits: &[(Rect, T)], at: Position) -> Option<T> {
    hits.iter().find(|(r, _)| r.contains(at)).map(|(_, t)| *t)
}

/// Most names the emoji popup lists.
const COMPLETIONS: usize = 8;

pub enum Mode {
    Pick,
    Edit {
        field: Field,
        input: Input,
        /// The emoji popup, while typing a leading `:shortcode`.
        completion: Option<Completion>,
    },
}

/// Emoji names for the `:shortcode` being typed.
pub struct Completion {
    /// Without colons.
    pub names: Vec<String>,
    pub selected: usize,
}

impl Completion {
    /// The highlighted name, as a `:shortcode:`.
    pub fn shortcode(&self) -> String {
        format!(":{}:", self.names[self.selected])
    }
}

/// A one-line text field.
pub struct Input {
    text: String,
    /// In chars.
    pos: usize,
}

impl Input {
    fn new(text: &str) -> Self {
        Self {
            text: text.to_string(),
            pos: text.chars().count(),
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// The cursor, in chars.
    pub fn pos(&self) -> usize {
        self.pos
    }

    fn len(&self) -> usize {
        self.text.chars().count()
    }

    /// The byte offset of a char position.
    fn byte(&self, pos: usize) -> usize {
        self.text
            .char_indices()
            .nth(pos)
            .map_or(self.text.len(), |(i, _)| i)
    }

    /// The end of the first word, in bytes.
    fn first_word_end(&self) -> usize {
        self.text
            .find(char::is_whitespace)
            .unwrap_or(self.text.len())
    }

    /// What follows the leading `:` when the cursor is in an unclosed
    /// `:shortcode` at the start of the line.
    fn emoji_query(&self) -> Option<&str> {
        let cursor = self.byte(self.pos);
        if !self.text.starts_with(':') || cursor > self.first_word_end() {
            return None;
        }
        let typed = self.text.get(1..cursor)?;
        (!typed.is_empty() && !typed.contains(':')).then_some(typed)
    }

    /// The end of the `:shortcode` being typed, in bytes: its closing colon
    /// if the first word has one after the cursor, the cursor otherwise.
    fn shortcode_end(&self) -> usize {
        let cursor = self.byte(self.pos);
        match self.text[cursor..self.first_word_end()].find(':') {
            Some(i) => cursor + i + 1,
            None => cursor,
        }
    }

    /// Puts the cursor on the char drawn at `cell` cells from the start.
    fn click(&mut self, cell: u16) {
        let mut used = 0;
        self.pos = self
            .text
            .chars()
            .take_while(|c| {
                used += Span::raw(c.to_string()).width();
                used <= cell as usize
            })
            .count();
    }

    /// Swaps the `:shortcode` being typed for `with`, then a space and the cursor.
    fn replace_shortcode(&mut self, with: &str) {
        let rest = self.text[self.shortcode_end()..].trim_start();
        self.text = format!("{with} {rest}");
        self.pos = with.chars().count() + 1;
    }

    fn handle(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Left => self.pos = self.pos.saturating_sub(1),
            KeyCode::Right => self.pos = (self.pos + 1).min(self.len()),
            KeyCode::Home => self.pos = 0,
            KeyCode::End => self.pos = self.len(),
            KeyCode::Char('a') if ctrl => self.pos = 0,
            KeyCode::Char('e') if ctrl => self.pos = self.len(),
            KeyCode::Char('u') if ctrl => {
                self.text.drain(..self.byte(self.pos));
                self.pos = 0;
            }
            KeyCode::Char('k') if ctrl => self.text.truncate(self.byte(self.pos)),
            KeyCode::Backspace if self.pos > 0 => {
                self.pos -= 1;
                self.text.remove(self.byte(self.pos));
            }
            KeyCode::Delete if self.pos < self.len() => {
                self.text.remove(self.byte(self.pos));
            }
            KeyCode::Char(c) if !ctrl => {
                self.text.insert(self.byte(self.pos), c);
                self.pos += 1;
            }
            _ => {}
        }
    }
}

pub enum Message {
    Info(String),
    Error(String),
}

/// Ask the LLM for a new batch.
#[derive(Debug)]
pub struct Generate {
    /// Matches the result to the request: only the latest one is kept.
    pub id: u64,
    pub mood: Option<String>,
    pub hint: Option<String>,
}

#[derive(Debug)]
pub enum Command {
    Generate(Generate),
    /// Index into the items: publish its current (maybe edited) status.
    Publish(usize),
    Quit,
}

struct Pending {
    id: u64,
    mood: Option<String>,
}

pub struct App<'a> {
    emojis: &'a Emojis,
    pub mood: Option<String>,
    pub expiry: Expiry,
    pub items: Vec<Item>,
    pub cursor: usize,
    pub mode: Mode,
    pub message: Option<Message>,
    /// Every suggestion shown this session, all batches.
    pub shown: Vec<Status>,
    /// The hints given this session.
    pub hints: Vec<String>,
    /// The mood the shown items were generated from.
    pub batch_mood: Option<String>,
    /// Set by the caller after each draw.
    pub hits: Hits,
    /// The last click on an item, for double clicks.
    last_click: Option<(Instant, usize)>,
    pending: Option<Pending>,
    last_id: u64,
}

impl<'a> App<'a> {
    pub fn new(emojis: &'a Emojis, mood: Option<String>, expiry: Expiry) -> Self {
        Self {
            emojis,
            mood,
            expiry,
            items: Vec::new(),
            cursor: 0,
            mode: Mode::Pick,
            message: None,
            shown: Vec::new(),
            hints: Vec::new(),
            batch_mood: None,
            hits: Hits::default(),
            last_click: None,
            pending: None,
            last_id: 0,
        }
    }

    pub fn emojis(&self) -> &Emojis {
        self.emojis
    }

    /// The first generation.
    pub fn start(&mut self) -> Command {
        self.generate(None)
    }

    pub fn generating(&self) -> bool {
        self.pending.is_some()
    }

    /// The field being edited and its input.
    pub fn editing(&self) -> Option<(Field, &Input)> {
        match &self.mode {
            Mode::Pick => None,
            Mode::Edit { field, input, .. } => Some((*field, input)),
        }
    }

    /// The emoji popup, when open.
    pub fn completion(&self) -> Option<&Completion> {
        match &self.mode {
            Mode::Edit { completion, .. } => completion.as_ref(),
            Mode::Pick => None,
        }
    }

    pub fn on_generated(&mut self, id: u64, result: Result<Vec<Suggestion>, String>) {
        let Some(pending) = self.pending.take_if(|p| p.id == id) else {
            return;
        };
        match result {
            Ok(suggestions) => {
                self.shown
                    .extend(suggestions.iter().map(|s| s.status.clone()));
                self.items = suggestions
                    .into_iter()
                    .map(|s| Item {
                        original: s.status.clone(),
                        current: s.status,
                        note: s.note,
                    })
                    .collect();
                self.cursor = 0;
                self.batch_mood = pending.mood;
                if let Mode::Edit {
                    field: Field::Status,
                    ..
                } = self.mode
                {
                    // The edited item is gone.
                    self.mode = Mode::Pick;
                }
            }
            Err(e) => self.message = Some(Message::Error(format!("Can't generate: {e}"))),
        }
    }

    pub fn on_publish_failed(&mut self, error: String) {
        self.message = Some(Message::Error(format!("Can't publish: {error}")));
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Option<Command> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Command::Quit);
        }
        self.message = None;
        let emojis = self.emojis;
        match &mut self.mode {
            Mode::Pick => self.on_pick_key(key),
            Mode::Edit {
                field,
                input,
                completion: Some(c),
            } => {
                match key.code {
                    KeyCode::Esc => self.close_completion(),
                    KeyCode::Up => {
                        c.selected = c.selected.checked_sub(1).unwrap_or(c.names.len() - 1);
                    }
                    KeyCode::Down => c.selected = (c.selected + 1) % c.names.len(),
                    KeyCode::Tab | KeyCode::Enter => {
                        input.replace_shortcode(&c.shortcode());
                        self.close_completion();
                    }
                    _ => {
                        input.handle(key);
                        let names = complete(emojis, *field, input);
                        self.set_completion(names);
                    }
                }
                None
            }
            Mode::Edit {
                field,
                input,
                completion: None,
            } => match key.code {
                KeyCode::Esc => {
                    self.mode = Mode::Pick;
                    None
                }
                KeyCode::Enter => {
                    let (field, text) = (*field, input.text().to_string());
                    self.submit(field, text)
                }
                _ => {
                    let before = (input.text().to_string(), input.pos());
                    input.handle(key);
                    // Moving and typing reopen it, Esc'd or not.
                    if before != (input.text().to_string(), input.pos()) {
                        let names = complete(emojis, *field, input);
                        self.set_completion(names);
                    }
                    None
                }
            },
        }
    }

    /// `now` tells a double click from two clicks.
    pub fn on_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<Command> {
        let at = Position::new(mouse.column, mouse.row);
        let hits = &self.hits;
        let up = match mouse.kind {
            MouseEventKind::ScrollUp => true,
            MouseEventKind::ScrollDown => false,
            MouseEventKind::Down(MouseButton::Left) => {
                self.message = None;
                return self.on_click(at, now);
            }
            _ => return None,
        };
        match &mut self.mode {
            Mode::Edit {
                completion: Some(c),
                ..
            } if hits.popup.contains(at) => {
                let last = c.names.len() - 1;
                c.selected = if up {
                    c.selected.saturating_sub(1)
                } else {
                    (c.selected + 1).min(last)
                };
            }
            Mode::Pick if hits.list.contains(at) && !self.items.is_empty() => {
                let last = self.items.len() - 1;
                self.cursor = if up {
                    self.cursor.saturating_sub(1)
                } else {
                    (self.cursor + 1).min(last)
                };
            }
            _ => {}
        }
        None
    }

    fn on_click(&mut self, at: Position, now: Instant) -> Option<Command> {
        let emojis = self.emojis;
        let hits = &self.hits;
        match &mut self.mode {
            Mode::Pick => {
                let i = find(&hits.items, at)?;
                let double = self
                    .last_click
                    .is_some_and(|(t, j)| j == i && now.duration_since(t) < DOUBLE_CLICK);
                self.cursor = i;
                if double {
                    self.last_click = None;
                    return self.publish();
                }
                self.last_click = Some((now, i));
            }
            Mode::Edit {
                input,
                completion: Some(c),
                ..
            } if hits.popup.contains(at) => {
                if let Some(i) = find(&hits.completions, at) {
                    c.selected = i;
                    input.replace_shortcode(&c.shortcode());
                    self.close_completion();
                }
            }
            Mode::Edit { field, input, .. } => {
                if hits.field.contains(at) {
                    input.click(at.x - hits.field.x);
                    let names = complete(emojis, *field, input);
                    self.set_completion(names);
                } else {
                    // Only Esc cancels the edit.
                    self.close_completion();
                }
            }
        }
        None
    }

    fn close_completion(&mut self) {
        self.set_completion(Vec::new());
    }

    fn set_completion(&mut self, names: Vec<String>) {
        if let Mode::Edit { completion, .. } = &mut self.mode {
            *completion = (!names.is_empty()).then_some(Completion { names, selected: 0 });
        }
    }

    fn on_pick_key(&mut self, key: KeyEvent) -> Option<Command> {
        let len = self.items.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                self.cursor = self.cursor.checked_sub(1).unwrap_or(len - 1);
            }
            KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                self.cursor = (self.cursor + 1) % len;
            }
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < len {
                    self.cursor = i;
                }
            }
            KeyCode::Enter if len > 0 => return self.publish(),
            KeyCode::Char('e') if len > 0 => {
                let text = self.items[self.cursor].current.to_string();
                self.edit(Field::Status, &text);
            }
            KeyCode::Char('m') => {
                let text = self.mood.clone().unwrap_or_default();
                self.edit(Field::Mood, &text);
            }
            KeyCode::Char('t') => {
                let text = self.expiry.to_string();
                self.edit(Field::Expiry, &text);
            }
            KeyCode::Char('R') => self.edit(Field::Hint, ""),
            KeyCode::Char('r') => return Some(self.generate(None)),
            KeyCode::Esc if self.generating() => {
                self.pending = None;
                self.message = Some(Message::Info("Cancelled.".into()));
            }
            KeyCode::Esc | KeyCode::Char('q') => return Some(Command::Quit),
            _ => {}
        }
        None
    }

    /// The item under the cursor, unless it can't be published.
    fn publish(&mut self) -> Option<Command> {
        match self.items[self.cursor].current.problem(self.emojis) {
            Some(problem) => {
                self.message = Some(Message::Error(format!(
                    "Can't publish: {problem}. Press e to edit."
                )));
                None
            }
            None => Some(Command::Publish(self.cursor)),
        }
    }

    fn edit(&mut self, field: Field, text: &str) {
        self.mode = Mode::Edit {
            field,
            input: Input::new(text),
            completion: None,
        };
    }

    /// Enter in a field. Stays in the field when its text is invalid.
    fn submit(&mut self, field: Field, text: String) -> Option<Command> {
        let text = text.trim().to_string();
        match field {
            Field::Mood => {
                self.mode = Mode::Pick;
                self.mood = Some(text).filter(|t| !t.is_empty());
                return Some(self.generate(None));
            }
            Field::Hint => {
                self.mode = Mode::Pick;
                let hint = Some(text).filter(|t| !t.is_empty());
                if let Some(hint) = &hint {
                    self.hints.push(hint.clone());
                }
                return Some(self.generate(hint));
            }
            Field::Expiry => match Expiry::parse(&text) {
                Ok(expiry) => {
                    self.expiry = expiry;
                    self.mode = Mode::Pick;
                }
                Err(e) => self.message = Some(Message::Error(format!("{e}"))),
            },
            Field::Status => {
                if let Some(item) = self.items.get_mut(self.cursor) {
                    item.current = Status::parse(&text);
                }
                self.mode = Mode::Pick;
            }
        }
        None
    }

    fn generate(&mut self, hint: Option<String>) -> Command {
        self.last_id += 1;
        self.pending = Some(Pending {
            id: self.last_id,
            mood: self.mood.clone(),
        });
        Command::Generate(Generate {
            id: self.last_id,
            mood: self.mood.clone(),
            hint,
        })
    }
}

/// Emoji names for the status field's leading `:shortcode`.
fn complete(emojis: &Emojis, field: Field, input: &Input) -> Vec<String> {
    match (field, input.emoji_query()) {
        (Field::Status, Some(query)) => emojis.complete(query, COMPLETIONS),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use jiff::Span;

    use super::*;

    fn emojis() -> Emojis {
        Emojis {
            custom: BTreeMap::from([(
                "partyparrot".to_string(),
                "https://emoji.slack-edge.com/p.gif".to_string(),
            )]),
        }
    }

    fn status(s: &str) -> Status {
        Status::parse(s)
    }

    fn suggestion(s: &str) -> Suggestion {
        Suggestion {
            status: status(s),
            note: String::new(),
        }
    }

    fn app(emojis: &Emojis) -> App<'_> {
        App::new(
            emojis,
            Some("tired".into()),
            Expiry::For(Span::new().hours(24)),
        )
    }

    /// An app showing two suggestions, not generating.
    fn ready(emojis: &Emojis) -> App<'_> {
        let mut app = app(emojis);
        let Command::Generate(g) = app.start() else {
            panic!("start should generate")
        };
        app.on_generated(
            g.id,
            Ok(vec![
                suggestion(":coffee: Need coffee"),
                suggestion(":zzz: Nap time"),
            ]),
        );
        app
    }

    fn editing<'s>(app: &'s App) -> Option<(Field, &'s str)> {
        app.editing().map(|(field, input)| (field, input.text()))
    }

    fn press(app: &mut App, code: KeyCode) -> Option<Command> {
        app.on_key(KeyEvent::from(code))
    }

    fn typing(app: &mut App, text: &str) {
        for c in text.chars() {
            assert!(press(app, KeyCode::Char(c)).is_none());
        }
    }

    fn generate(cmd: Option<Command>) -> Generate {
        match cmd {
            Some(Command::Generate(g)) => g,
            _ => panic!("expected a generation"),
        }
    }

    fn error<'a>(app: &'a App) -> &'a str {
        match &app.message {
            Some(Message::Error(e)) => e,
            _ => panic!("expected an error"),
        }
    }

    #[test]
    fn starts_by_generating_from_the_given_mood() {
        let emojis = emojis();
        let mut app = app(&emojis);
        let g = generate(Some(app.start()));
        assert_eq!(g.mood.as_deref(), Some("tired"));
        assert_eq!(g.hint, None);
        assert!(app.generating());
        assert!(app.items.is_empty());

        app.on_generated(g.id, Ok(vec![suggestion(":coffee: Need coffee")]));
        assert!(!app.generating());
        assert_eq!(app.items.len(), 1);
        assert_eq!(app.shown, vec![status(":coffee: Need coffee")]);
        assert_eq!(app.batch_mood.as_deref(), Some("tired"));
    }

    #[test]
    fn keeps_the_note_on_the_item() {
        let emojis = emojis();
        let mut app = app(&emojis);
        let g = generate(Some(app.start()));
        let mut s = suggestion(":zzz: Nap");
        s.note = "Garfield".into();
        app.on_generated(g.id, Ok(vec![s]));
        assert_eq!(app.items[0].note, "Garfield");
        assert_eq!(app.shown, vec![status(":zzz: Nap")]);
    }

    #[test]
    fn esc_cancels_a_generation_then_quits() {
        let emojis = emojis();
        let mut app = app(&emojis);
        let g = generate(Some(app.start()));
        assert!(press(&mut app, KeyCode::Esc).is_none());
        assert!(!app.generating());

        // Arrives after the cancel: dropped.
        app.on_generated(g.id, Ok(vec![suggestion(":coffee: Need coffee")]));
        assert!(app.items.is_empty());
        assert!(app.shown.is_empty());

        assert!(matches!(press(&mut app, KeyCode::Esc), Some(Command::Quit)));
    }

    #[test]
    fn a_new_generation_supersedes_the_running_one() {
        let emojis = emojis();
        let mut app = app(&emojis);
        let first = generate(Some(app.start()));
        let second = generate(press(&mut app, KeyCode::Char('r')));
        assert_ne!(first.id, second.id);

        app.on_generated(first.id, Ok(vec![suggestion(":one: Old")]));
        assert!(app.items.is_empty());
        assert!(app.generating());
        app.on_generated(second.id, Ok(vec![suggestion(":two: New")]));
        assert_eq!(app.items[0].current, status(":two: New"));
    }

    #[test]
    fn the_old_list_stays_usable_while_regenerating() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        generate(press(&mut app, KeyCode::Char('r')));
        press(&mut app, KeyCode::Down);
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Some(Command::Publish(1))
        ));
    }

    #[test]
    fn a_new_batch_replaces_the_list_and_adds_to_shown() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        press(&mut app, KeyCode::Down);
        let g = generate(press(&mut app, KeyCode::Char('r')));
        app.on_generated(g.id, Ok(vec![suggestion(":tada: Party")]));
        assert_eq!(app.items.len(), 1);
        assert_eq!(app.cursor, 0);
        assert_eq!(app.shown.len(), 3);
    }

    #[test]
    fn a_failed_generation_keeps_the_list() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        let g = generate(press(&mut app, KeyCode::Char('r')));
        app.on_generated(g.id, Err("timeout".into()));
        assert!(!app.generating());
        assert_eq!(app.items.len(), 2);
        assert!(error(&app).contains("timeout"));
    }

    #[test]
    fn editing_the_mood_regenerates() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        assert!(press(&mut app, KeyCode::Char('m')).is_none());
        assert_eq!(editing(&app), Some((Field::Mood, "tired")));
        typing(&mut app, ", happy");
        let g = generate(press(&mut app, KeyCode::Enter));
        assert_eq!(g.mood.as_deref(), Some("tired, happy"));
        assert_eq!(app.mood.as_deref(), Some("tired, happy"));
        assert_eq!(editing(&app), None);

        // The shown list still comes from the old mood until the new one lands.
        assert_eq!(app.batch_mood.as_deref(), Some("tired"));
        app.on_generated(g.id, Ok(vec![suggestion(":tada: Party")]));
        assert_eq!(app.batch_mood.as_deref(), Some("tired, happy"));
    }

    #[test]
    fn an_empty_mood_means_none() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        press(&mut app, KeyCode::Char('m'));
        app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        typing(&mut app, "  ");
        let g = generate(press(&mut app, KeyCode::Enter));
        assert_eq!(g.mood, None);
        assert_eq!(app.mood, None);
    }

    #[test]
    fn esc_cancels_an_edit_without_quitting() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        press(&mut app, KeyCode::Char('m'));
        typing(&mut app, "q");
        assert!(press(&mut app, KeyCode::Esc).is_none());
        assert_eq!(editing(&app), None);
        assert_eq!(app.mood.as_deref(), Some("tired"));
    }

    #[test]
    fn editing_the_expiry() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(editing(&app), Some((Field::Expiry, "24h")));
        app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        typing(&mut app, "soon");
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert!(error(&app).contains("soon"));
        assert_eq!(editing(&app), Some((Field::Expiry, "soon")));

        app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        typing(&mut app, "19:00");
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert_eq!(editing(&app), None);
        assert_eq!(app.expiry.to_string(), "19:00");
        assert!(app.message.is_none());
    }

    #[test]
    fn regenerating_with_a_hint() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        assert!(press(&mut app, KeyCode::Char('R')).is_none());
        assert_eq!(editing(&app), Some((Field::Hint, "")));
        typing(&mut app, "funnier");
        let g = generate(press(&mut app, KeyCode::Enter));
        assert_eq!(g.hint.as_deref(), Some("funnier"));
        assert_eq!(g.mood.as_deref(), Some("tired"));
        assert_eq!(app.hints, vec!["funnier".to_string()]);

        // An empty hint is a plain regeneration.
        press(&mut app, KeyCode::Char('R'));
        let g = generate(press(&mut app, KeyCode::Enter));
        assert_eq!(g.hint, None);
        assert_eq!(app.hints.len(), 1);
    }

    #[test]
    fn editing_a_status() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        press(&mut app, KeyCode::Char('2'));
        press(&mut app, KeyCode::Char('e'));
        assert_eq!(editing(&app), Some((Field::Status, ":zzz: Nap time")));
        typing(&mut app, "!");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.items[1].current, status(":zzz: Nap time!"));
        assert_eq!(app.items[1].original, status(":zzz: Nap time"));
    }

    fn names<'s>(app: &'s App) -> Vec<&'s str> {
        app.completion()
            .map(|c| c.names.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// Edits the first status, emptied.
    fn editing_empty_status(emojis: &Emojis) -> App<'_> {
        let mut app = ready(emojis);
        press(&mut app, KeyCode::Char('e'));
        press(&mut app, KeyCode::Home);
        let ctrl_k = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
        app.on_key(ctrl_k);
        app
    }

    #[test]
    fn typing_a_shortcode_opens_the_emoji_popup() {
        let emojis = emojis();
        let mut app = editing_empty_status(&emojis);
        typing(&mut app, ":");
        assert!(app.completion().is_none(), "nothing typed yet");
        typing(&mut app, "zz");
        press(&mut app, KeyCode::Left);
        let after_left = names(&app);
        assert!(!after_left.is_empty(), "cursor inside");
        assert!(
            after_left.iter().all(|n| n.contains('z')),
            "matches up to the cursor"
        );
        press(&mut app, KeyCode::End);
        for _ in 0..2 {
            press(&mut app, KeyCode::Backspace);
        }
        typing(&mut app, "partyp");
        assert_eq!(names(&app), ["partyparrot"]);
        typing(&mut app, ": ");
        assert!(app.completion().is_none(), "closed by the colon");
    }

    #[test]
    fn the_popup_only_opens_on_a_leading_shortcode_in_a_status() {
        let emojis = emojis();
        let mut app = editing_empty_status(&emojis);
        typing(&mut app, "Nap :sno");
        assert!(app.completion().is_none());
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('m'));
        typing(&mut app, ":sno");
        assert!(app.completion().is_none(), "not in the mood");
    }

    #[test]
    fn choosing_from_the_popup() {
        let emojis = emojis();
        let mut app = editing_empty_status(&emojis);
        typing(&mut app, "Snow day");
        press(&mut app, KeyCode::Home);
        typing(&mut app, ":snowm");
        assert_eq!(names(&app)[0], "snowman");
        press(&mut app, KeyCode::Down);
        assert_eq!(
            app.completion().unwrap().shortcode(),
            ":snowman_without_snow:"
        );
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        assert_eq!(
            app.completion().unwrap().selected,
            names(&app).len() - 1,
            "wraps"
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Tab);
        assert!(app.completion().is_none());
        assert_eq!(editing(&app), Some((Field::Status, ":snowman: Snow day")));
        assert_eq!(app.editing().unwrap().1.pos(), ":snowman: ".len());
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.items[0].current, status(":snowman: Snow day"));
    }

    #[test]
    fn choosing_replaces_the_whole_shortcode() {
        let emojis = emojis();
        let mut app = editing_empty_status(&emojis);
        typing(&mut app, ":zzz: Nap");
        press(&mut app, KeyCode::Home);
        for _ in 0..3 {
            press(&mut app, KeyCode::Right);
        }
        assert!(app.completion().is_some());
        press(&mut app, KeyCode::Enter);
        assert_eq!(editing(&app), Some((Field::Status, ":zzz: Nap")));
    }

    #[test]
    fn esc_closes_the_popup_then_the_edit() {
        let emojis = emojis();
        let mut app = editing_empty_status(&emojis);
        typing(&mut app, ":snowm");
        press(&mut app, KeyCode::Esc);
        assert!(app.completion().is_none());
        assert!(app.editing().is_some());
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.items[0].current,
            status(":snowm"),
            "enter saves as typed"
        );
    }

    #[test]
    fn enter_publishes_only_a_valid_status() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        press(&mut app, KeyCode::Char('e'));
        app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        typing(&mut app, ":nope: Hi");
        press(&mut app, KeyCode::Enter);
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert!(error(&app).contains("unknown emoji"));

        press(&mut app, KeyCode::Char('j'));
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Some(Command::Publish(1))
        ));
    }

    #[test]
    fn a_failed_publish_shows_the_error() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        app.on_publish_failed("invalid_auth".into());
        assert!(error(&app).contains("invalid_auth"));
        // The next key clears it.
        press(&mut app, KeyCode::Down);
        assert!(app.message.is_none());
    }

    #[test]
    fn quitting() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        press(&mut app, KeyCode::Char('m'));
        assert!(press(&mut app, KeyCode::Char('q')).is_none());
        assert!(matches!(
            app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Command::Quit)
        ));

        let mut app = ready(&emojis);
        generate(press(&mut app, KeyCode::Char('r')));
        assert!(matches!(
            press(&mut app, KeyCode::Char('q')),
            Some(Command::Quit)
        ));
    }

    #[test]
    fn an_empty_list_ignores_list_keys() {
        let emojis = emojis();
        let mut app = app(&emojis);
        app.start();
        for code in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Char('1'),
            KeyCode::Enter,
            KeyCode::Char('e'),
        ] {
            assert!(press(&mut app, code).is_none());
        }
        assert_eq!(editing(&app), None);
    }

    #[test]
    fn navigation_wraps() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, 1);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.cursor, 0);
        press(&mut app, KeyCode::Char('9'));
        assert_eq!(app.cursor, 0);
    }
}
