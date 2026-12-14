mod app;
mod config;
mod emoji;
mod expiry;
mod history;
mod llm;
mod picture;
mod prompt;
mod slack;
mod status;
mod telemetry;
mod tui;

use std::sync::Arc;

use anyhow::Result;
use clap::Parser;
use tracing::{error, info};

use crate::app::App;
use crate::config::{Config, Secrets};
use crate::emoji::Emojis;
use crate::expiry::Expiry;
use crate::history::Entry;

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
    let cli = Cli::parse();
    let telemetry = telemetry::init();
    let result = tracing::info_span!("mood").in_scope(|| {
        let result = run(cli);
        if let Err(e) = &result {
            // Printed plainly below; this one is for OTel only.
            error!(target: telemetry::EXIT_TARGET, "{e:#}");
        }
        result
    });
    telemetry.shutdown();
    if let Err(e) = result {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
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
    info!(
        entries = history.len(),
        selected = history::recent(&history, config.history_selected).len(),
        unselected = history::unselected(&history, config.history_unselected).len(),
        "history loaded"
    );
    let emojis = Emojis::load(&secrets.slack_token, &config::emoji_cache_path()?);
    let deps = tui::Deps {
        system: prompt::system(config.suggestions).into(),
        config: Arc::new(config),
        llm_key: secrets.llm_key.into(),
        slack_token: &secrets.slack_token,
        history: &history,
    };

    let mut app = App::new(&emojis, mood, expiry);
    let tui::Outcome::Published {
        index,
        at,
        expires_at,
    } = tui::run(&mut app, &deps)?
    else {
        return Ok(());
    };
    let item = &app.items[index];
    history::append(
        &history_path,
        &Entry {
            at: at.clone(),
            mood: app.batch_mood.clone(),
            shown: app.shown.clone(),
            chosen: item.original.clone(),
            published: item.current.clone(),
            expires_at,
            hints: app.hints.clone(),
        },
    )?;
    let until = match expires_at {
        Some(t) => t
            .to_zoned_datetime(at.time_zone().clone())
            .strftime(" until %a %H:%M")
            .to_string(),
        None => String::new(),
    };
    println!("✅ {}{until}", item.current);
    Ok(())
}
