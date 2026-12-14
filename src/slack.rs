use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tracing::{debug, info};

use crate::status::Status;

const API: &str = "https://slack.com/api";

/// `expiration` is a unix timestamp, 0 for never.
#[tracing::instrument(name = "slack.set_status", skip_all)]
pub fn set_status(token: &str, status: &Status, expiration: i64) -> Result<()> {
    let body = json!({
        "profile": {
            "status_text": status.text,
            "status_emoji": status.emoji,
            "status_expiration": expiration,
        }
    });
    debug!(%body, "users.profile.set");
    let res = reqwest::blocking::Client::new()
        .post(format!("{API}/users.profile.set"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .context("can't reach Slack")?;
    check(res).context("users.profile.set failed")?;
    info!(emoji = %status.emoji, text = %status.text, expiration, "status set");
    Ok(())
}

#[tracing::instrument(name = "slack.emoji_list", skip_all)]
/// Custom emojis: name → image URL, or `alias:<name>`.
pub fn emoji_list(token: &str) -> Result<BTreeMap<String, String>> {
    let res = reqwest::blocking::Client::new()
        .get(format!("{API}/emoji.list"))
        .bearer_auth(token)
        .send()
        .context("can't reach Slack")?;
    let body = check(res).context("emoji.list failed")?;
    let names = body["emoji"]
        .as_object()
        .context("emoji.list: no `emoji` object")?
        .iter()
        .filter_map(|(name, v)| Some((name.clone(), v.as_str()?.to_string())))
        .collect();
    Ok(names)
}

/// Slack answers 200 with `ok: false` on errors.
fn check(res: reqwest::blocking::Response) -> Result<Value> {
    let status = res.status();
    let body: Value = res.json().with_context(|| format!("HTTP {status}"))?;
    if body["ok"].as_bool() != Some(true) {
        let error = body["error"].as_str().unwrap_or("unknown error");
        match body["needed"].as_str() {
            Some(scope) => bail!("{error} (needs scope {scope})"),
            None => bail!("{error}"),
        }
    }
    Ok(body)
}
