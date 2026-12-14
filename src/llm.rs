use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::Config;
use crate::status::Status;

#[derive(Deserialize)]
struct Suggestions {
    suggestions: Vec<Status>,
}

/// One call to an OpenAI-compatible `/chat/completions` endpoint.
pub fn suggest(config: &Config, key: &str, system: &str, user: &str) -> Result<Vec<Status>> {
    let url = format!("{}/chat/completions", config.base_url.trim_end_matches('/'));
    let body = json!({
        "model": config.model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
    });
    let res = reqwest::blocking::Client::new()
        .post(&url)
        .bearer_auth(key)
        .json(&body)
        .send()
        .with_context(|| format!("can't reach {url}"))?;
    let status = res.status();
    let text = res.text().context("can't read the LLM response")?;
    if !status.is_success() {
        bail!("LLM answered HTTP {status}: {text}");
    }
    let response: Value =
        serde_json::from_str(&text).with_context(|| format!("LLM response isn't JSON: {text}"))?;
    let content = response["choices"][0]["message"]["content"]
        .as_str()
        .with_context(|| format!("no message in the LLM response: {text}"))?;
    let parsed: Suggestions = serde_json::from_str(strip_fences(content))
        .with_context(|| format!("LLM didn't return the expected JSON: {content}"))?;
    if parsed.suggestions.is_empty() {
        bail!("LLM returned no suggestion");
    }
    Ok(parsed
        .suggestions
        .into_iter()
        .map(|s| Status {
            emoji: normalize_emoji(&s.emoji),
            text: s.text.trim().to_string(),
        })
        .collect())
}

/// Some models wrap JSON in a ```json block despite being told not to.
fn strip_fences(content: &str) -> &str {
    let content = content.trim();
    let Some(inner) = content.strip_prefix("```") else {
        return content;
    };
    let inner = inner.strip_prefix("json").unwrap_or(inner);
    inner.strip_suffix("```").unwrap_or(inner).trim()
}

fn normalize_emoji(emoji: &str) -> String {
    let name = emoji.trim().trim_matches(':');
    if name.is_empty() {
        String::new()
    } else {
        format!(":{name}:")
    }
}
