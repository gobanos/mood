//! Full-screen picker: draws the `App`, runs its commands (LLM calls in a
//! thread, the Slack publish) and feeds the results back.

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;
use jiff::{Timestamp, ZonedDateTime};
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use tracing::{debug, info};

use crate::app::{App, Command, Completion, Field, Generate, Hits, Message, Mode};
use crate::config::Config;
use crate::emoji::{Emojis, Kind};
use crate::expiry::Expiry;
use crate::history::Entry;
use crate::picture::Pictures;
use crate::status::{MAX_TEXT_CHARS, Status, Suggestion};
use crate::{config, llm, prompt, slack, telemetry};

const ACCENT: Color = Color::Cyan;
const WARN: Color = Color::Yellow;
const ERROR: Color = Color::Red;
const DIM: Color = Color::DarkGray;
/// Faded from the theme's own text color: `DIM` is lighter than it on some themes.
const NOTE: Style = Style::new()
    .add_modifier(Modifier::DIM)
    .add_modifier(Modifier::ITALIC);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const TICK: Duration = Duration::from_millis(80);

/// What the session needs from outside the app.
pub struct Deps<'a> {
    pub config: Arc<Config>,
    pub llm_key: Arc<str>,
    pub slack_token: &'a str,
    pub system: Arc<str>,
    pub history: &'a [Entry],
}

pub enum Outcome {
    Quit,
    Published {
        /// Into `app.items`.
        index: usize,
        at: ZonedDateTime,
        expires_at: Option<Timestamp>,
    },
}

type Generated = (u64, Result<Vec<Suggestion>, String>);

pub fn run(app: &mut App, deps: &Deps) -> Result<Outcome> {
    // Dropped last: the logs print once the screen is back.
    let _hold = telemetry::hold_stderr();
    let mut terminal = ratatui::try_init()?;
    let result = config::emoji_images_dir().and_then(|dir| {
        // Queries the terminal: before mouse events can get in the way.
        let pictures = Pictures::new(dir);
        // Native text selection needs Shift while it's on.
        execute!(std::io::stdout(), EnableMouseCapture)?;
        Session::new(deps, pictures).run(&mut terminal, app)
    });
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

struct Session<'d, 'a> {
    deps: &'d Deps<'a>,
    tx: mpsc::Sender<Generated>,
    rx: mpsc::Receiver<Generated>,
    calls: usize,
    started: Instant,
    pictures: Pictures,
}

impl<'d, 'a> Session<'d, 'a> {
    fn new(deps: &'d Deps<'a>, pictures: Pictures) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            deps,
            tx,
            rx,
            calls: 0,
            started: Instant::now(),
            pictures,
        }
    }

    fn run(&mut self, terminal: &mut DefaultTerminal, app: &mut App) -> Result<Outcome> {
        let mut command = Some(app.start());
        loop {
            match command.take() {
                Some(Command::Quit) => {
                    info!("quit without publishing");
                    return Ok(Outcome::Quit);
                }
                Some(Command::Generate(g)) => self.generate(app, g),
                Some(Command::Publish(index)) => {
                    app.message = Some(Message::Info("Publishing…".into()));
                    self.draw(terminal, app)?;
                    match self.publish(app, index) {
                        Ok(outcome) => return Ok(outcome),
                        Err(e) => app.on_publish_failed(format!("{e:#}")),
                    }
                }
                None => {}
            }
            while let Ok((id, result)) = self.rx.try_recv() {
                app.on_generated(id, result);
            }
            self.pictures.poll();
            self.draw(terminal, app)?;
            if event::poll(TICK)? {
                command = match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => app.on_key(key),
                    Event::Mouse(mouse) => app.on_mouse(mouse, Instant::now()),
                    _ => None,
                };
            }
        }
    }

    fn draw(&mut self, terminal: &mut DefaultTerminal, app: &mut App) -> Result<()> {
        let frame = (self.started.elapsed().as_millis() / TICK.as_millis()) as usize;
        let now = ZonedDateTime::now();
        let pictures = &mut self.pictures;
        let mut hits = Hits::default();
        terminal.draw(|f| hits = render(f, app, &now, frame, Some(pictures)))?;
        app.hits = hits;
        Ok(())
    }

    /// Builds the prompt here, calls the LLM in a thread.
    fn generate(&mut self, app: &App, g: Generate) {
        self.calls += 1;
        info!(n = self.calls, mood = g.mood, hint = g.hint, "generate");
        let config = &self.deps.config;
        let user = prompt::user(&prompt::Request {
            now: &ZonedDateTime::now(),
            mood: g.mood.as_deref(),
            history: self.deps.history,
            selected: config.history_selected,
            unselected: config.history_unselected,
            emojis: app.emojis(),
            session: &app.shown,
            hint: g.hint.as_deref(),
        });
        let config = Arc::clone(config);
        let key = Arc::clone(&self.deps.llm_key);
        let system = Arc::clone(&self.deps.system);
        let tx = self.tx.clone();
        let n = self.calls;
        let span = tracing::Span::current();
        std::thread::spawn(move || {
            let result = span.in_scope(|| llm::suggest(&config, &key, n, &system, &user));
            if let Ok(suggestions) = &result {
                for s in suggestions {
                    debug!(parent: &span, status = %s.status, note = %s.note, "suggestion");
                }
            }
            // The receiver is gone when the session ended meanwhile.
            let _ = tx.send((g.id, result.map_err(|e| format!("{e:#}"))));
        });
    }

    fn publish(&self, app: &App, index: usize) -> Result<Outcome> {
        let item = &app.items[index];
        info!(
            pick = index + 1,
            edited = item.edited(),
            original = %item.original,
            published = %item.current,
            "publish"
        );
        let at = ZonedDateTime::now();
        let expires_at = app.expiry.at(&at)?;
        let expiration = expires_at.map(Timestamp::as_second).unwrap_or(0);
        slack::set_status(self.deps.slack_token, &item.current, expiration)?;
        Ok(Outcome::Published {
            index,
            at,
            expires_at,
        })
    }
}

/// `spinner` is the animation frame. No `pictures`, no emoji images.
/// Returns where the clickable parts went.
pub fn render(
    f: &mut Frame,
    app: &App,
    now: &ZonedDateTime,
    spinner: usize,
    pictures: Option<&mut Pictures>,
) -> Hits {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(5),
        Constraint::Length(2),
    ])
    .areas(f.area());
    let [list, preview] =
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(body);
    let mut hits = Hits::default();
    render_header(f, app, now, header, &mut hits);
    render_list(f, app, spinner, list, &mut hits);
    render_preview(f, app, now, preview, pictures);
    render_footer(f, app, footer, &mut hits);
    hits
}

fn block(title: &str) -> Block<'_> {
    Block::bordered()
        .border_style(Style::new().fg(DIM))
        .title(Span::styled(format!(" {title} "), Style::new().bold()))
}

/// Puts the terminal cursor in a field, `x` cells in from its start.
fn place_cursor(f: &mut Frame, area: Rect, x: u16, y: u16) {
    let x = (area.x + x).min(area.right().saturating_sub(1));
    f.set_cursor_position(Position::new(x, area.y + y));
}

/// Row `y` of `area`, from `x` cells in: where an edited field's text sits.
fn field_at(area: Rect, x: u16, y: u16) -> Rect {
    let x = x.min(area.width);
    Rect::new(area.x + x, area.y + y, area.width - x, 1).intersection(area)
}

/// The text of `field` when it's being edited, and the cursor's cell offset.
fn edited<'s>(app: &'s App, field: Field) -> Option<(&'s str, u16)> {
    let (_, input) = app.editing().filter(|(f, _)| *f == field)?;
    let before: String = input.text().chars().take(input.pos()).collect();
    Some((input.text(), Span::raw(before).width() as u16))
}

fn until(expiry: &Expiry, now: &ZonedDateTime) -> String {
    match expiry.at(now) {
        Ok(Some(t)) => t
            .to_zoned_datetime(now.time_zone().clone())
            .strftime("until %a %H:%M")
            .to_string(),
        Ok(None) => "stays until you change it".into(),
        Err(e) => format!("{e:#}"),
    }
}

fn render_header(f: &mut Frame, app: &App, now: &ZonedDateTime, area: Rect, hits: &mut Hits) {
    let block = block("mood");
    let inner = block.inner(area);
    f.render_widget(block, area);
    const LABEL: u16 = 9;
    let label = |s: &str| Span::styled(format!("{s:<9}"), Style::new().fg(DIM));

    let mood = match (edited(app, Field::Mood), &app.mood) {
        (Some((text, x)), _) => {
            place_cursor(f, inner, LABEL + x, 0);
            hits.field = field_at(inner, LABEL, 0);
            Line::from(vec![
                label("Mood"),
                Span::styled(text, Style::new().fg(ACCENT)),
            ])
        }
        (None, Some(mood)) => Line::from(vec![label("Mood"), Span::raw(mood)]),
        (None, None) => Line::from(vec![
            label("Mood"),
            Span::styled("none, guessing from history", Style::new().fg(DIM).italic()),
        ]),
    };
    let expiry = match edited(app, Field::Expiry) {
        Some((text, x)) => {
            place_cursor(f, inner, LABEL + x, 1);
            hits.field = field_at(inner, LABEL, 1);
            Line::from(vec![
                label("Expires"),
                Span::styled(text, Style::new().fg(ACCENT)),
                Span::styled("   2h · 19:00 · never", Style::new().fg(DIM)),
            ])
        }
        None => Line::from(vec![
            label("Expires"),
            Span::raw(app.expiry.to_string()),
            Span::styled(
                format!(" · {}", until(&app.expiry, now)),
                Style::new().fg(DIM),
            ),
        ]),
    };
    f.render_widget(Paragraph::new(vec![mood, expiry]), inner);
}

/// The glyph of a standard emoji (or an alias to one), or its shortcode.
fn emoji_label(emojis: &Emojis, status: &Status) -> String {
    match emojis.glyph(&status.emoji) {
        Some(glyph) => glyph.to_string(),
        None => status.emoji.clone(),
    }
}

fn render_list(f: &mut Frame, app: &App, spinner: usize, area: Rect, hits: &mut Hits) {
    let title = if app.generating() {
        format!("suggestions {}", SPINNER[spinner % SPINNER.len()])
    } else {
        "suggestions".into()
    };
    let block = block(&title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    hits.list = area;

    if app.items.is_empty() {
        let text = if app.generating() {
            "Thinking…"
        } else {
            "Nothing yet. Press r to generate."
        };
        f.render_widget(
            Paragraph::new(Span::styled(text, Style::new().fg(DIM).italic())),
            inner,
        );
        return;
    }

    let notes = shows_notes(inner.height, app.items.len());
    let rows = if notes { 2 } else { 1 };
    let mut lines = Vec::new();
    // The edited line's start, where the emoji popup hangs.
    let mut popup_at = None;
    for (i, item) in app.items.iter().enumerate() {
        let rows_at = Rect::new(
            inner.x,
            inner.y + (i * rows) as u16,
            inner.width,
            rows as u16,
        )
        .intersection(inner);
        if !rows_at.is_empty() {
            hits.items.push((rows_at, i));
        }
        let selected = i == app.cursor;
        let number = format!("{} {}. ", if selected { "›" } else { " " }, i + 1);
        let indent = Span::raw(&number).width();
        let note = notes.then(|| {
            let width = (inner.width as usize).saturating_sub(indent);
            Line::from(vec![
                Span::raw(" ".repeat(indent)),
                Span::styled(truncate(&item.note, width), NOTE),
            ])
        });
        if selected && let Some((text, x)) = edited(app, Field::Status) {
            place_cursor(f, inner, indent as u16 + x, (i * rows) as u16);
            hits.field = field_at(inner, indent as u16, (i * rows) as u16);
            popup_at = Some((inner.x + indent as u16, inner.y + (i * rows) as u16));
            lines.push(Line::from(vec![
                Span::styled(number, Style::new().fg(ACCENT)),
                Span::styled(text, Style::new().fg(ACCENT)),
            ]));
            lines.extend(note);
            continue;
        }
        let style = if selected {
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        let mut spans = vec![
            Span::styled(number, style),
            Span::styled(
                format!(
                    "{} {}",
                    emoji_label(app.emojis(), &item.current),
                    item.current.text
                ),
                style,
            ),
        ];
        if item.edited() {
            spans.push(Span::styled(" ✎", Style::new().fg(DIM)));
        }
        if item.current.problem(app.emojis()).is_some() {
            spans.push(Span::styled(" ⚠", Style::new().fg(WARN)));
        }
        lines.push(Line::from(spans));
        lines.extend(note);
    }
    f.render_widget(Paragraph::new(lines), inner);
    if let (Some(c), Some((x, y))) = (app.completion(), popup_at) {
        render_completion(f, app.emojis(), c, x, y, hits);
    }
}

/// Under the edited line at (`x`, `y`), or over it when there's no room.
fn render_completion(
    f: &mut Frame,
    emojis: &Emojis,
    c: &Completion,
    x: u16,
    y: u16,
    hits: &mut Hits,
) {
    let lines: Vec<Line> = c
        .names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let glyph = emojis.glyph(name).unwrap_or(" ");
            let style = if i == c.selected {
                Style::new().fg(ACCENT).add_modifier(Modifier::REVERSED)
            } else {
                Style::new()
            };
            Line::styled(format!(" {glyph} :{name}: "), style)
        })
        .collect();
    let screen = f.area();
    let width = (lines.iter().map(Line::width).max().unwrap_or(0) as u16 + 2)
        .min(screen.right().saturating_sub(x));
    let height = lines.len() as u16 + 2;
    let y = if y + 1 + height <= screen.bottom() {
        y + 1
    } else {
        y.saturating_sub(height)
    };
    let area = Rect::new(x, y, width, height).intersection(screen);
    hits.popup = area;
    let rows = Block::bordered().inner(area);
    hits.completions = (0..c.names.len())
        .map(|i| {
            (
                Rect::new(rows.x, rows.y + i as u16, rows.width, 1).intersection(rows),
                i,
            )
        })
        .filter(|(r, _)| !r.is_empty())
        .collect();
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().border_style(Style::new().fg(DIM))),
        area,
    );
}

/// Notes take a line under each item: dropped when they'd push items out.
fn shows_notes(height: u16, items: usize) -> bool {
    height as usize >= 2 * items
}

/// Cuts `text` to `width` cells, ending with `…` when cut.
fn truncate(text: &str, width: usize) -> String {
    if Span::raw(text).width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = Span::raw(c.to_string()).width();
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    if width > 0 {
        out.push('…');
    }
    out
}

fn render_preview(
    f: &mut Frame,
    app: &App,
    now: &ZonedDateTime,
    area: Rect,
    pictures: Option<&mut Pictures>,
) {
    let block = block("preview");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some(item) = app.items.get(app.cursor) else {
        return;
    };
    // The highlighted emoji while choosing one.
    let choosing = app.completion().map(|c| Status {
        emoji: c.shortcode(),
        text: item.current.text.clone(),
    });
    let status = choosing.as_ref().unwrap_or(&item.current);
    let label = |s: &str| Span::styled(format!("{s:<8}"), Style::new().fg(DIM));

    let mut lines = vec![Line::from(vec![
        Span::raw(format!("{} ", emoji_label(app.emojis(), status))),
        Span::styled(&status.text, Style::new().bold()),
    ])];
    if !item.note.is_empty() {
        lines.push(Line::styled(&item.note, NOTE));
    }
    lines.push(Line::default());
    let kind = if status.emoji.is_empty() {
        Span::styled("none", Style::new().fg(DIM))
    } else {
        match app.emojis().kind(&status.emoji) {
            Kind::Standard => Span::styled(format!("{} (standard)", status.emoji), Style::new()),
            Kind::Custom => Span::styled(format!("{} (custom)", status.emoji), Style::new()),
            Kind::Unknown => {
                Span::styled(format!("{} (unknown)", status.emoji), Style::new().fg(WARN))
            }
        }
    };
    lines.push(Line::from(vec![label("Emoji"), kind]));
    let chars = status.text.chars().count();
    let count = Span::styled(
        format!("{chars}/{MAX_TEXT_CHARS} chars"),
        if chars > MAX_TEXT_CHARS {
            Style::new().fg(WARN)
        } else {
            Style::new()
        },
    );
    lines.push(Line::from(vec![label("Text"), count]));
    lines.push(Line::from(vec![
        label("Clears"),
        Span::raw(until(&app.expiry, now)),
    ]));
    if item.edited() {
        lines.push(Line::from(vec![
            label("Was"),
            Span::styled(item.original.to_string(), Style::new().fg(DIM)),
        ]));
    }
    if let Some(problem) = status.problem(app.emojis()) {
        lines.push(Line::default());
        lines.push(Line::styled(format!("⚠ {problem}"), Style::new().fg(WARN)));
    }
    let used: u16 = lines.iter().map(|l| wrapped_height(l, inner.width)).sum();
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);

    // The emoji, as big as the room left under the text allows.
    let top = inner.y + used + 1;
    if let Some(pictures) = pictures
        && let Some(url) = app.emojis().picture_url(&status.emoji)
        && top + MIN_PICTURE_ROWS <= inner.bottom()
    {
        let area = Rect::new(inner.x, top, inner.width, inner.bottom() - top);
        pictures.render(&url, area, f.buffer_mut());
    }
}

/// Fewer rows than this and the emoji isn't worth drawing.
const MIN_PICTURE_ROWS: u16 = 3;

/// The rows `line` takes once wrapped to `width`.
fn wrapped_height(line: &Line, width: u16) -> u16 {
    (line.width() as u16).div_ceil(width.max(1)).max(1)
}

fn render_footer(f: &mut Frame, app: &App, area: Rect, hits: &mut Hits) {
    let [top, help] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    let line = if let Some((text, x)) = edited(app, Field::Hint) {
        const LABEL: &str = " Hint: ";
        place_cursor(f, top, LABEL.len() as u16 + x, 0);
        hits.field = field_at(top, LABEL.len() as u16, 0);
        Line::from(vec![
            Span::styled(LABEL, Style::new().fg(DIM)),
            Span::styled(text, Style::new().fg(ACCENT)),
        ])
    } else {
        match &app.message {
            Some(Message::Error(e)) => Line::styled(format!(" {e}"), Style::new().fg(ERROR)),
            Some(Message::Info(m)) => Line::styled(format!(" {m}"), Style::new().fg(DIM)),
            None => Line::default(),
        }
    };
    f.render_widget(Paragraph::new(line), top);
    f.render_widget(
        Paragraph::new(Line::styled(
            format!(" {}", help_text(app)),
            Style::new().fg(DIM),
        )),
        help,
    );
}

fn help_text(app: &App) -> &'static str {
    if app.completion().is_some() {
        return "↑↓ choose · tab/enter insert · esc close";
    }
    match &app.mode {
        Mode::Edit {
            field: Field::Mood | Field::Hint,
            ..
        } => "enter regenerate · esc cancel",
        Mode::Edit { .. } => "enter save · esc cancel",
        Mode::Pick if app.items.is_empty() && app.generating() => {
            "m mood · t expiry · esc cancel · q quit"
        }
        Mode::Pick if app.items.is_empty() => "r regenerate · m mood · t expiry · q quit",
        Mode::Pick if app.generating() => {
            "↑↓ 1-9 choose · enter publish · e edit · m mood · t expiry · esc cancel · q quit"
        }
        Mode::Pick => {
            "↑↓ 1-9 choose · enter publish · e edit · m mood · t expiry · r regenerate · R with hint · q quit"
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };

    use super::*;

    fn screen(app: &App) -> String {
        screen_of(app, 16)
    }

    fn screen_of(app: &App, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, height)).unwrap();
        let now: ZonedDateTime = "2026-12-14T10:00:00[Europe/Paris]".parse().unwrap();
        terminal
            .draw(|f| {
                render(f, app, &now, 0, None);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn emojis() -> Emojis {
        Emojis {
            custom: BTreeMap::from([(
                "partyparrot".to_string(),
                "https://emoji.slack-edge.com/p.gif".to_string(),
            )]),
        }
    }

    fn ready(emojis: &Emojis) -> App<'_> {
        let mut app = App::new(
            emojis,
            Some("tired".into()),
            Expiry::parse("19:00").unwrap(),
        );
        let Command::Generate(g) = app.start() else {
            panic!()
        };
        app.on_generated(
            g.id,
            Ok(vec![
                Suggestion {
                    status: Status::parse(":partyparrot: Party time"),
                    note: "The Slack party parrot".into(),
                },
                Suggestion {
                    status: Status::parse(":nope: Broken"),
                    note: "A very long note that will never fit in the list, so it gets cut".into(),
                },
            ]),
        );
        app
    }

    #[test]
    fn shows_mood_expiry_list_and_preview() {
        let emojis = emojis();
        let screen = screen(&ready(&emojis));
        assert!(screen.contains("Mood     tired"), "{screen}");
        assert!(
            screen.contains("Expires  19:00 · until Mon 19:00"),
            "{screen}"
        );
        assert!(screen.contains("› 1. :partyparrot: Party time"), "{screen}");
        assert!(screen.contains("2. :nope: Broken ⚠"), "{screen}");
        assert!(screen.contains(":partyparrot: (custom)"), "{screen}");
        assert!(screen.contains("enter publish"), "{screen}");
    }

    #[test]
    fn shows_problems_in_the_preview() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        app.on_key(KeyEvent::from(KeyCode::Down));
        // Taller: the long note wraps over two preview lines.
        let screen = screen_of(&app, 20);
        assert!(screen.contains(":nope: (unknown)"), "{screen}");
        assert!(screen.contains("⚠ unknown emoji :nope:"), "{screen}");
    }

    #[test]
    fn shows_progress_and_errors() {
        let emojis = emojis();
        let mut app = App::new(&emojis, None, Expiry::Never);
        app.start();
        let shown = screen(&app);
        assert!(shown.contains("suggestions ⠋"), "{shown}");
        assert!(shown.contains("Thinking…"), "{shown}");
        assert!(shown.contains("none, guessing from history"), "{shown}");
        assert!(
            shown.contains("never · stays until you change it"),
            "{shown}"
        );

        app.on_publish_failed("invalid_auth".into());
        assert!(screen(&app).contains("Can't publish: invalid_auth"));
    }

    #[test]
    fn edits_in_place() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        app.on_key(KeyEvent::from(KeyCode::Char('R')));
        app.on_key(KeyEvent::from(KeyCode::Char('x')));
        let screen = screen(&app);
        assert!(screen.contains("Hint: x"), "{screen}");
        assert!(screen.contains("enter regenerate · esc cancel"), "{screen}");
    }

    #[test]
    fn shows_the_emoji_popup_and_previews_the_highlighted_one() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        app.on_key(KeyEvent::from(KeyCode::Char('e')));
        app.on_key(KeyEvent::from(KeyCode::Home));
        for c in ":snowm".chars() {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        app.on_key(KeyEvent::from(KeyCode::Down));
        let screen = screen_of(&app, 20);
        // Wide glyphs leave an empty cell after them in the buffer.
        assert!(screen.contains("☃️  :snowman: "), "{screen}");
        assert!(screen.contains("⛄  :snowman_without_snow: "), "{screen}");
        assert!(
            screen.contains(":snowman_without_snow: (standard)"),
            "{screen}"
        );
        assert!(screen.contains("esc close"), "{screen}");
    }

    #[test]
    fn shows_notes_under_items_and_in_the_preview() {
        let emojis = emojis();
        let screen = screen(&ready(&emojis));
        let lines: Vec<&str> = screen.lines().collect();
        let first = lines
            .iter()
            .position(|l| l.contains("› 1. :partyparrot: Party time"))
            .unwrap();
        assert!(
            lines[first + 1].contains("│     The Slack party parrot"),
            "{screen}"
        );
        assert!(
            lines[first + 3].contains("A very long note that will never fit in the lis…│"),
            "{screen}"
        );
        // In the preview, under the status.
        assert!(
            lines[first + 1].contains("│The Slack party parrot"),
            "{screen}"
        );
    }

    #[test]
    fn drops_notes_from_the_list_when_short_of_rows() {
        let emojis = emojis();
        let screen = screen_of(&ready(&emojis), 9);
        assert!(screen.contains("2. :nope: Broken"), "{screen}");
        assert!(!screen.contains("A very long note"), "{screen}");
    }

    /// Draws `app` and records its hits, like the session does.
    fn draw(app: &mut App, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(100, height)).unwrap();
        let now: ZonedDateTime = "2026-12-14T10:00:00[Europe/Paris]".parse().unwrap();
        let mut hits = Hits::default();
        terminal
            .draw(|f| hits = render(f, app, &now, 0, None))
            .unwrap();
        app.hits = hits;
        terminal
    }

    /// The cell where `text` starts on screen.
    fn find(app: &mut App, text: &str) -> (u16, u16) {
        let terminal = draw(app, 20);
        let buffer = terminal.backend().buffer();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let rest: String = (x..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect();
                if rest.starts_with(text) {
                    return (x, y);
                }
            }
        }
        panic!("{text:?} not on screen");
    }

    fn mouse(kind: MouseEventKind, (column, row): (u16, u16)) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn click(app: &mut App, at: (u16, u16), when: Instant) -> Option<Command> {
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), at), when)
    }

    /// Clicks on `text`, `dx` cells after its start.
    fn click_on(app: &mut App, text: &str, dx: u16, when: Instant) -> Option<Command> {
        let (x, y) = find(app, text);
        click(app, (x + dx, y), when)
    }

    fn edit_status_with(app: &mut App, typed: &str) {
        app.on_key(KeyEvent::from(KeyCode::Char('e')));
        app.on_key(KeyEvent::from(KeyCode::Home));
        for c in typed.chars() {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
    }

    #[test]
    fn click_selects_and_double_click_publishes() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        let t = Instant::now();
        assert!(click_on(&mut app, "2. :nope:", 0, t).is_none());
        assert_eq!(app.cursor, 1);
        // On the note row too.
        assert!(click_on(&mut app, "The Slack party parrot", 0, t).is_none());
        assert_eq!(app.cursor, 0);
        let publish = click_on(
            &mut app,
            "1. :partyparrot:",
            0,
            t + Duration::from_millis(100),
        );
        assert!(matches!(publish, Some(Command::Publish(0))), "{publish:?}");
    }

    #[test]
    fn slow_clicks_and_clicks_on_two_items_dont_publish() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        let t = Instant::now();
        click_on(&mut app, "1. :partyparrot:", 0, t);
        assert!(click_on(&mut app, "1. :partyparrot:", 0, t + Duration::from_secs(1)).is_none());
        click_on(&mut app, "2. :nope:", 0, t);
        assert!(click_on(&mut app, "1. :partyparrot:", 0, t).is_none());
    }

    #[test]
    fn double_click_on_a_broken_status_explains() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        let t = Instant::now();
        click_on(&mut app, "2. :nope:", 0, t);
        assert!(click_on(&mut app, "2. :nope:", 0, t).is_none());
        assert!(matches!(&app.message, Some(Message::Error(e)) if e.contains("unknown emoji")));
    }

    #[test]
    fn wheel_moves_through_the_list_without_wrapping() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        let at = find(&mut app, "1. :partyparrot:");
        app.on_mouse(mouse(MouseEventKind::ScrollDown, at), Instant::now());
        app.on_mouse(mouse(MouseEventKind::ScrollDown, at), Instant::now());
        assert_eq!(app.cursor, 1);
        app.on_mouse(mouse(MouseEventKind::ScrollUp, at), Instant::now());
        app.on_mouse(mouse(MouseEventKind::ScrollUp, at), Instant::now());
        assert_eq!(app.cursor, 0);
        // Outside the list: nothing.
        let header = find(&mut app, "Mood");
        app.on_mouse(mouse(MouseEventKind::ScrollDown, header), Instant::now());
        assert_eq!(app.cursor, 0);
    }

    #[test]
    fn click_in_a_field_moves_its_cursor() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        app.on_key(KeyEvent::from(KeyCode::Char('m')));
        click_on(&mut app, "tired", 2, Instant::now());
        assert_eq!(app.editing().unwrap().1.pos(), 2);
        // Past the end: at the end.
        click_on(&mut app, "tired", 30, Instant::now());
        assert_eq!(app.editing().unwrap().1.pos(), 5);
    }

    #[test]
    fn click_in_the_popup_inserts_the_shortcode() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        edit_status_with(&mut app, ":snowm");
        click_on(&mut app, ":snowman_without_snow:", 0, Instant::now());
        assert!(app.completion().is_none());
        let clicked = app.editing().unwrap().1.text().to_string();

        // Same as picking it with the keyboard.
        let mut keyed = ready(&emojis);
        edit_status_with(&mut keyed, ":snowm");
        keyed.on_key(KeyEvent::from(KeyCode::Down));
        keyed.on_key(KeyEvent::from(KeyCode::Tab));
        assert_eq!(clicked, keyed.editing().unwrap().1.text());
        assert!(clicked.starts_with(":snowman_without_snow: "), "{clicked}");
    }

    #[test]
    fn wheel_in_the_popup_moves_its_selection() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        edit_status_with(&mut app, ":snowm");
        let at = find(&mut app, ":snowman:");
        app.on_mouse(mouse(MouseEventKind::ScrollDown, at), Instant::now());
        assert_eq!(app.completion().unwrap().selected, 1);
    }

    #[test]
    fn click_outside_closes_the_popup_but_keeps_the_edit() {
        let emojis = emojis();
        let mut app = ready(&emojis);
        edit_status_with(&mut app, ":snowm");
        click_on(&mut app, "Expires", 0, Instant::now());
        assert!(app.completion().is_none());
        assert_eq!(app.editing().unwrap().0, Field::Status);
    }

    #[test]
    fn truncates_by_cells() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("🎉🎉🎉", 4), "🎉…");
    }
}
