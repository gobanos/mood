use std::fmt;

use serde::{Deserialize, Serialize};

use crate::emoji::Emojis;

/// Slack rejects longer status texts.
pub const MAX_TEXT_CHARS: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub emoji: String,
    pub text: String,
}

/// A status as the LLM suggests it, with a note shown only in the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub status: Status,
    /// Explains the reference: never stored, never sent back to the LLM.
    pub note: String,
}

impl Status {
    /// Parses an edited line: an optional leading `:emoji:` then the text.
    pub fn parse(line: &str) -> Self {
        let line = line.trim();
        let (first, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        if is_shortcode(first) {
            Status {
                emoji: first.to_string(),
                text: rest.trim().to_string(),
            }
        } else {
            Status {
                emoji: String::new(),
                text: line.to_string(),
            }
        }
    }

    /// Why this status can't be published as is, if it can't.
    pub fn problem(&self, emojis: &Emojis) -> Option<String> {
        if self.text.is_empty() {
            return Some("empty text".into());
        }
        if self.text.chars().count() > MAX_TEXT_CHARS {
            return Some(format!("text over {MAX_TEXT_CHARS} characters"));
        }
        if !self.emoji.is_empty() && !emojis.exists(&self.emoji) {
            return Some(format!("unknown emoji {}", self.emoji));
        }
        None
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.emoji.is_empty() {
            write!(f, "{}", self.text)
        } else {
            write!(f, "{} {}", self.emoji, self.text)
        }
    }
}

fn is_shortcode(s: &str) -> bool {
    s.len() > 2
        && s.starts_with(':')
        && s.ends_with(':')
        && !s[1..s.len() - 1].contains(char::is_whitespace)
}
