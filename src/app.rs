//! The picker's state and what each key does to it. No I/O: the caller runs
//! the returned commands and feeds their results back.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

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

pub enum Mode {
    Pick,
    Edit { field: Field, input: Input },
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
            Mode::Edit { field, input } => Some((*field, input)),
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
        match &mut self.mode {
            Mode::Pick => self.on_pick_key(key),
            Mode::Edit { field, input } => match key.code {
                KeyCode::Esc => {
                    self.mode = Mode::Pick;
                    None
                }
                KeyCode::Enter => {
                    let (field, text) = (*field, input.text().to_string());
                    self.submit(field, text)
                }
                _ => {
                    input.handle(key);
                    None
                }
            },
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
            KeyCode::Enter if len > 0 => match self.items[self.cursor].current.problem(self.emojis)
            {
                Some(problem) => {
                    self.message = Some(Message::Error(format!(
                        "Can't publish: {problem}. Press e to edit."
                    )))
                }
                None => return Some(Command::Publish(self.cursor)),
            },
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

    fn edit(&mut self, field: Field, text: &str) {
        self.mode = Mode::Edit {
            field,
            input: Input::new(text),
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use jiff::Span;

    use super::*;

    fn emojis() -> Emojis {
        Emojis {
            custom: BTreeSet::from(["partyparrot".to_string()]),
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
