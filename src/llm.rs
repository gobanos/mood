use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{Span, debug, info};

use crate::config::Config;
use crate::status::{Status, Suggestion};

#[derive(Deserialize)]
struct Suggestions {
    suggestions: Vec<Raw>,
}

#[derive(Deserialize)]
struct Raw {
    emoji: String,
    text: String,
    /// Some models forget it: not worth failing the batch.
    #[serde(default)]
    note: String,
}

/// One call to an OpenAI-compatible `/chat/completions` endpoint.
/// `n` numbers the calls of a session: 2 and up are regenerations.
#[tracing::instrument(
    name = "llm.call",
    skip_all,
    fields(n, model = %config.model, latency_ms, prompt_tokens, completion_tokens),
)]
pub fn suggest(
    config: &Config,
    key: &str,
    n: usize,
    system: &str,
    user: &str,
) -> Result<Vec<Suggestion>> {
    let span = Span::current();
    span.record("n", n);
    let url = format!("{}/chat/completions", config.base_url.trim_end_matches('/'));
    let mut body = json!({
        "model": config.model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
    });
    if let (Some(body), Value::Object(extra)) = (
        body.as_object_mut(),
        serde_json::to_value(&config.extra_body)?,
    ) {
        body.extend(extra);
    }
    debug!(%system, "system prompt");
    debug!(%user, "user prompt");
    if !config.extra_body.is_empty() {
        debug!(extra_body = %serde_json::to_string(&config.extra_body)?, "extra body");
    }

    let started = Instant::now();
    let res = reqwest::blocking::Client::new()
        .post(&url)
        .bearer_auth(key)
        .json(&body)
        .send()
        .with_context(|| format!("can't reach {url}"))?;
    let status = res.status();
    let text = res.text().context("can't read the LLM response")?;
    let latency_ms = started.elapsed().as_millis() as u64;
    span.record("latency_ms", latency_ms);
    debug!(http_status = status.as_u16(), response = %text, "raw response");
    if !status.is_success() {
        bail!("LLM answered HTTP {status}: {text}");
    }

    let response: Value =
        serde_json::from_str(&text).with_context(|| format!("LLM response isn't JSON: {text}"))?;
    let usage = &response["usage"];
    let prompt_tokens = usage["prompt_tokens"].as_u64();
    let completion_tokens = usage["completion_tokens"].as_u64();
    if let Some(t) = prompt_tokens {
        span.record("prompt_tokens", t);
    }
    if let Some(t) = completion_tokens {
        span.record("completion_tokens", t);
    }
    let message = &response["choices"][0]["message"];
    if let Some(reasoning) = reasoning(message) {
        debug!(%reasoning, "reasoning");
    }

    let content = message["content"]
        .as_str()
        .with_context(|| format!("no message in the LLM response: {text}"))?;
    let suggestions = parse(content)?;
    info!(
        latency_ms,
        prompt_tokens,
        completion_tokens,
        suggestions = suggestions.len(),
        "LLM answered"
    );
    Ok(suggestions)
}

/// The message content: `{"suggestions":[...]}`, maybe in a ```json block.
fn parse(content: &str) -> Result<Vec<Suggestion>> {
    let parsed: Suggestions = serde_json::from_str(strip_fences(content))
        .with_context(|| format!("LLM didn't return the expected JSON: {content}"))?;
    if parsed.suggestions.is_empty() {
        bail!("LLM returned no suggestion");
    }
    Ok(parsed
        .suggestions
        .into_iter()
        .map(|s| Suggestion {
            status: Status {
                emoji: normalize_emoji(&s.emoji),
                text: s.text.trim().to_string(),
            },
            note: s.note.trim().to_string(),
        })
        .collect())
}

/// OpenRouter puts it in `reasoning` and/or `reasoning_details[]` (`text` or `summary`).
fn reasoning(message: &Value) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(details) = message["reasoning_details"].as_array() {
        parts.extend(
            details
                .iter()
                .filter_map(|d| d["text"].as_str().or_else(|| d["summary"].as_str())),
        );
    }
    if parts.is_empty()
        && let Some(r) = message["reasoning"].as_str()
    {
        parts.push(r);
    }
    let joined = parts.join("\n").trim().to_string();
    (!joined.is_empty()).then_some(joined)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_note() {
        let parsed =
            parse(r#"{"suggestions":[{"emoji":"zzz","text":" Nap ","note":" From Garfield "}]}"#)
                .unwrap();
        assert_eq!(parsed[0].status, Status::parse(":zzz: Nap"));
        assert_eq!(parsed[0].note, "From Garfield");
    }

    #[test]
    fn accepts_a_missing_note() {
        let parsed = parse(r#"{"suggestions":[{"emoji":":zzz:","text":"Nap"}]}"#).unwrap();
        assert_eq!(parsed[0].note, "");
    }
}
