use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use jiff::Span;
use serde::Deserialize;

pub const LLM_KEY_ENV: &str = "MOOD_LLM_API_KEY";
pub const SLACK_TOKEN_ENV: &str = "MOOD_SLACK_TOKEN";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// OpenAI-compatible endpoint, e.g. https://openrouter.ai/api/v1
    pub base_url: String,
    pub model: String,
    #[serde(default = "default_expiration")]
    pub default_expiration: Span,
    #[serde(default = "default_suggestions")]
    pub suggestions: usize,
    #[serde(default = "default_history_selected")]
    pub history_selected: usize,
    #[serde(default = "default_history_unselected")]
    pub history_unselected: usize,
    /// Merged into the LLM request body, e.g. `reasoning = { effort = "low" }`.
    #[serde(default)]
    pub extra_body: toml::Table,
}

fn default_expiration() -> Span {
    Span::new().hours(24)
}
fn default_suggestions() -> usize {
    5
}
fn default_history_selected() -> usize {
    50
}
fn default_history_unselected() -> usize {
    30
}

pub struct Secrets {
    pub llm_key: String,
    pub slack_token: String,
}

impl Config {
    #[tracing::instrument(name = "config")]
    pub fn load() -> Result<Self> {
        let path = config_path()?;
        let raw = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "can't read {}: create it with at least `base_url` and `model`",
                path.display()
            )
        })?;
        let config: Config = toml::from_str(&raw)
            .with_context(|| format!("invalid config in {}", path.display()))?;
        tracing::info!(path = %path.display(), base_url = %config.base_url, model = %config.model, "config loaded");
        if config.suggestions == 0 {
            bail!("`suggestions` must be at least 1");
        }
        Ok(config)
    }
}

impl Secrets {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            llm_key: env(LLM_KEY_ENV)?,
            slack_token: env(SLACK_TOKEN_ENV)?,
        })
    }
}

fn env(name: &str) -> Result<String> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => Ok(v),
        _ => bail!("{name} is not set"),
    }
}

fn dir(base: Option<PathBuf>, kind: &str) -> Result<PathBuf> {
    Ok(base
        .with_context(|| format!("can't find the {kind} directory"))?
        .join("mood"))
}

pub fn config_path() -> Result<PathBuf> {
    Ok(dir(dirs::config_dir(), "config")?.join("config.toml"))
}

pub fn history_path() -> Result<PathBuf> {
    Ok(dir(dirs::data_dir(), "data")?.join("history.jsonl"))
}

pub fn emoji_cache_path() -> Result<PathBuf> {
    Ok(dir(dirs::cache_dir(), "cache")?.join("emojis.json"))
}

/// Emoji images shown in the preview.
pub fn emoji_images_dir() -> Result<PathBuf> {
    Ok(dir(dirs::cache_dir(), "cache")?.join("emoji"))
}
