mod config;
mod emoji;
mod expiry;
mod history;
mod llm;
mod prompt;
mod slack;
mod status;
mod ui;

use anyhow::Result;
use clap::Parser;
use jiff::{Timestamp, ZonedDateTime};

use crate::config::{Config, Secrets};
use crate::emoji::Emojis;
use crate::expiry::Expiry;
use crate::history::Entry;
use crate::status::Status;
use crate::ui::{Action, Picker};

/// Suggests a Slack status from your mood and your past picks, then sets it.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// How you feel, in your own words. Optional.
    mood: Vec<String>,
    /// Clear the status after this long (2h, 30m, 1h30m). Default from config, 24h.
    #[arg(long = "for", value_name = "DURATION", group = "expiry")]
    for_: Option<String>,
    /// Clear the status at this time (19:00), today or tomorrow.
    #[arg(long, value_name = "HH:MM", group = "expiry")]
    until: Option<String>,
    /// Never clear the status.
    #[arg(long, group = "expiry")]
    never: bool,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load()?;
    let secrets = Secrets::from_env()?;
    let expiry = if cli.never {
        Expiry::Never
    } else if let Some(s) = &cli.until {
        Expiry::parse_until(s)?
    } else if let Some(s) = &cli.for_ {
        Expiry::parse_for(s)?
    } else {
        Expiry::For(config.default_expiration)
    };
    let mood = Some(cli.mood.join(" "))
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty());

    let history_path = config::history_path()?;
    let history = history::load(&history_path)?;
    let emojis = Emojis::load(&secrets.slack_token, &config::emoji_cache_path()?);
    let system = prompt::system(config.suggestions);

    let mut shown: Vec<Status> = Vec::new();
    loop {
        let now = ZonedDateTime::now();
        let user = prompt::user(&prompt::Request {
            now: &now,
            mood: mood.as_deref(),
            history: &history,
            selected: config.history_selected,
            unselected: config.history_unselected,
            emojis: &emojis,
            session: &shown,
        });
        eprintln!("Thinking…");
        let suggestions = llm::suggest(&config, &secrets.llm_key, &system, &user);
        clear_line();
        let suggestions = suggestions?;
        shown.extend(suggestions.iter().cloned());

        let mut picker = Picker::new(suggestions, &emojis);
        match picker.run()? {
            Action::Quit => return Ok(()),
            Action::Regenerate => continue,
            Action::Publish(i) => {
                let item = &picker.items[i];
                let now = ZonedDateTime::now();
                let expires_at = expiry.at(&now)?;
                let expiration = expires_at.map(Timestamp::as_second).unwrap_or(0);
                slack::set_status(&secrets.slack_token, &item.current, expiration)?;
                history::append(
                    &history_path,
                    &Entry {
                        at: now.clone(),
                        mood,
                        shown,
                        chosen: item.original.clone(),
                        published: item.current.clone(),
                        expires_at,
                    },
                )?;
                let until = match expires_at {
                    Some(t) => t
                        .to_zoned_datetime(now.time_zone().clone())
                        .strftime(" until %a %H:%M")
                        .to_string(),
                    None => String::new(),
                };
                println!("✅ {}{until}", item.current);
                return Ok(());
            }
        }
    }
}

/// Erases the "Thinking…" line.
fn clear_line() {
    use crossterm::{cursor, execute, terminal};
    let _ = execute!(
        std::io::stderr(),
        cursor::MoveToPreviousLine(1),
        terminal::Clear(terminal::ClearType::CurrentLine)
    );
}
