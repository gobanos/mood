use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use jiff::{Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

use crate::status::Status;

/// One published status.
#[derive(Debug, Serialize, Deserialize)]
pub struct Entry {
    pub at: ZonedDateTime,
    pub mood: Option<String>,
    /// Every suggestion shown during the session, regenerated batches included.
    pub shown: Vec<Status>,
    /// The suggestion as the LLM wrote it.
    pub chosen: Status,
    /// What went to Slack: differs from `chosen` when edited.
    pub published: Status,
    /// None when the status never expires.
    pub expires_at: Option<Timestamp>,
    /// One-off instructions given while regenerating, e.g. "funnier".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
}

impl Entry {
    pub fn edited(&self) -> bool {
        self.chosen != self.published
    }
}

#[tracing::instrument(name = "history", skip_all, fields(path = %path.display()))]
pub fn load(path: &Path) -> Result<Vec<Entry>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("can't read {}", path.display())),
    };
    raw.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(i, line)| {
            serde_json::from_str(line)
                .with_context(|| format!("{}:{}: invalid entry", path.display(), i + 1))
        })
        .collect()
}

pub fn append(path: &Path, entry: &Entry) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("can't open {}", path.display()))?;
    writeln!(file, "{}", serde_json::to_string(entry)?)?;
    Ok(())
}

/// The last `n` entries, oldest first.
pub fn recent(entries: &[Entry], n: usize) -> &[Entry] {
    &entries[entries.len().saturating_sub(n)..]
}

/// Up to `n` distinct suggestions that were shown but not chosen, most recent first.
pub fn unselected(entries: &[Entry], n: usize) -> Vec<&Status> {
    let mut out: Vec<&Status> = Vec::new();
    for entry in entries.iter().rev() {
        for status in entry.shown.iter().rev() {
            if out.len() == n {
                return out;
            }
            if *status != entry.chosen && !out.contains(&status) {
                out.push(status);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_entries_written_before_hints() {
        let line = r#"{"at":"2026-12-14T10:00:00+01:00[Europe/Paris]","mood":null,"shown":[],"chosen":{"emoji":":zzz:","text":"Nap"},"published":{"emoji":":zzz:","text":"Nap"},"expires_at":null}"#;
        let entry: Entry = serde_json::from_str(line).unwrap();
        assert!(entry.hints.is_empty());
        assert!(!serde_json::to_string(&entry).unwrap().contains("hints"));
    }
}
