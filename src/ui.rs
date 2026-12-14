use std::io::{Stdout, Write, stdout};

use anyhow::Result;
use crossterm::cursor::{MoveToColumn, MoveToPreviousLine};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::{Attribute, Print, SetAttribute};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{execute, queue};

use crate::emoji::Emojis;
use crate::status::Status;

pub enum Action {
    /// Index into the items: publish its current (maybe edited) status.
    Publish(usize),
    Regenerate,
    Quit,
}

pub struct Item {
    /// As the LLM wrote it.
    pub original: Status,
    /// After edits.
    pub current: Status,
}

enum Mode {
    Pick,
    Edit { buf: Vec<char>, pos: usize },
}

pub struct Picker<'a> {
    pub items: Vec<Item>,
    emojis: &'a Emojis,
    cursor: usize,
    mode: Mode,
    message: Option<String>,
    drawn: u16,
}

/// Restores the terminal even on error or panic.
struct RawMode;

impl RawMode {
    fn on() -> Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

impl<'a> Picker<'a> {
    pub fn new(suggestions: Vec<Status>, emojis: &'a Emojis) -> Self {
        let items = suggestions
            .into_iter()
            .map(|s| Item {
                original: s.clone(),
                current: s,
            })
            .collect();
        Self {
            items,
            emojis,
            cursor: 0,
            mode: Mode::Pick,
            message: None,
            drawn: 0,
        }
    }

    pub fn run(&mut self) -> Result<Action> {
        let _raw = RawMode::on()?;
        let mut out = stdout();
        loop {
            self.draw(&mut out)?;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            if let Some(action) = self.handle(key) {
                self.clear(&mut out)?;
                return Ok(action);
            }
        }
    }

    fn handle(&mut self, key: KeyEvent) -> Option<Action> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Action::Quit);
        }
        self.message = None;
        match &mut self.mode {
            Mode::Pick => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.cursor = self.cursor.checked_sub(1).unwrap_or(self.items.len() - 1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.cursor = (self.cursor + 1) % self.items.len();
                }
                KeyCode::Char(c @ '1'..='9') => {
                    let i = c as usize - '1' as usize;
                    if i < self.items.len() {
                        self.cursor = i;
                    }
                }
                KeyCode::Enter => {
                    let item = &self.items[self.cursor];
                    match item.current.problem(self.emojis) {
                        Some(problem) => {
                            self.message =
                                Some(format!("Can't publish: {problem}. Press e to edit."))
                        }
                        None => return Some(Action::Publish(self.cursor)),
                    }
                }
                KeyCode::Char('e') => {
                    let buf: Vec<char> = self.items[self.cursor]
                        .current
                        .to_string()
                        .chars()
                        .collect();
                    let pos = buf.len();
                    self.mode = Mode::Edit { buf, pos };
                }
                KeyCode::Char('r') => return Some(Action::Regenerate),
                KeyCode::Char('q') | KeyCode::Esc => return Some(Action::Quit),
                _ => {}
            },
            Mode::Edit { buf, pos } => match key.code {
                KeyCode::Enter => {
                    let line: String = buf.iter().collect();
                    self.items[self.cursor].current = Status::parse(&line);
                    self.mode = Mode::Pick;
                }
                KeyCode::Esc => self.mode = Mode::Pick,
                KeyCode::Left => *pos = pos.saturating_sub(1),
                KeyCode::Right => *pos = (*pos + 1).min(buf.len()),
                KeyCode::Home => *pos = 0,
                KeyCode::End => *pos = buf.len(),
                KeyCode::Backspace if *pos > 0 => {
                    *pos -= 1;
                    buf.remove(*pos);
                }
                KeyCode::Delete if *pos < buf.len() => {
                    buf.remove(*pos);
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    buf.drain(..*pos);
                    *pos = 0;
                }
                KeyCode::Char(c) => {
                    buf.insert(*pos, c);
                    *pos += 1;
                }
                _ => {}
            },
        }
        None
    }

    fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (i, item) in self.items.iter().enumerate() {
            let marker = if i == self.cursor { '>' } else { ' ' };
            let glyph = Emojis::glyph(&item.current.emoji).unwrap_or(" ");
            let edited = if item.current != item.original {
                " (edited)"
            } else {
                ""
            };
            let warning = item
                .current
                .problem(self.emojis)
                .map(|p| format!("  ⚠️ {p}"))
                .unwrap_or_default();
            lines.push(format!(
                "{marker} {}. {glyph} {}{edited}{warning}",
                i + 1,
                item.current
            ));
        }
        lines.push(String::new());
        match &self.mode {
            Mode::Pick => {
                lines.push("↑↓/1-9 choose · enter publish · e edit · r regenerate · q quit".into())
            }
            Mode::Edit { buf, .. } => {
                lines.push("enter save · esc cancel".into());
                lines.push(format!("edit: {}", buf.iter().collect::<String>()));
            }
        }
        if let Some(message) = &self.message {
            lines.push(message.clone());
        }
        lines
    }

    fn draw(&mut self, out: &mut Stdout) -> Result<()> {
        self.clear(out)?;
        let width = match terminal::size() {
            Ok((w, _)) if w > 0 => w as usize,
            _ => 80,
        };
        let lines = self.lines();
        let last = lines.len() - 1;
        let mut rows = 0;
        for (i, line) in lines.iter().enumerate() {
            let bold = i == self.cursor && i < self.items.len();
            if bold {
                queue!(out, SetAttribute(Attribute::Bold))?;
            }
            queue!(out, Print(line))?;
            if bold {
                queue!(out, SetAttribute(Attribute::Reset))?;
            }
            let wraps = line.chars().count().saturating_sub(1) / width;
            if i < last {
                queue!(out, Print("\r\n"))?;
                rows += 1 + wraps;
            } else {
                rows += wraps;
            }
        }
        // Rows to move up on the next redraw, from the last drawn row.
        self.drawn = rows as u16;
        if let Mode::Edit { pos, .. } = &self.mode
            && self.message.is_none()
        {
            queue!(out, MoveToColumn(("edit: ".len() + pos) as u16))?;
        }
        out.flush()?;
        Ok(())
    }

    fn clear(&mut self, out: &mut Stdout) -> Result<()> {
        if self.drawn > 0 {
            queue!(out, MoveToPreviousLine(self.drawn))?;
        } else {
            queue!(out, MoveToColumn(0))?;
        }
        execute!(out, Clear(ClearType::FromCursorDown))?;
        self.drawn = 0;
        Ok(())
    }
}
