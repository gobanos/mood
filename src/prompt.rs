use std::fmt::Write;

use jiff::ZonedDateTime;

use crate::emoji::Emojis;
use crate::history::{self, Entry};
use crate::status::{MAX_TEXT_CHARS, Status};

pub struct Request<'a> {
    pub now: &'a ZonedDateTime,
    pub mood: Option<&'a str>,
    pub history: &'a [Entry],
    pub selected: usize,
    pub unselected: usize,
    pub emojis: &'a Emojis,
    /// Suggestions already shown in this session, to avoid on regenerate.
    pub session: &'a [Status],
    /// A one-off instruction for this batch.
    pub hint: Option<&'a str>,
}

pub fn system(count: usize) -> String {
    format!(
        "You write Slack statuses for one person.\n\
         Each status is short (a few words) with exactly one emoji, as a Slack :shortcode:. Light, fun tone.\n\
         Write in English, unless the person's past published statuses are mostly in another language: then use that one. \
         Moods may be in any language: they never decide the status language.\n\
         Learn the person's taste from their history. What they picked matters; how they edited it matters most, \
         since the edit is what they really wanted. What they asked for while regenerating tells their taste too. Steer away from the kind of suggestions they did not pick.\n\
         Return exactly {count} different suggestions as strict JSON, nothing else:\n\
         {{\"suggestions\":[{{\"emoji\":\":shortcode:\",\"text\":\"...\",\"note\":\"...\"}}]}}\n\
         The text has no emoji and at most {MAX_TEXT_CHARS} characters.\n\
         The note is for the person only, never published: one line, at most 100 characters. \
         It names the reference behind the status (film, song, meme...) when there is one, \
         and may add in a few words why it fits the mood or their taste. \
         Write the note in the language of today's mood; with no mood, in the language of the status."
    )
}

pub fn user(req: &Request) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Now: {}", req.now.strftime("%A %d %B %Y, %H:%M"));
    match req.mood {
        Some(mood) => {
            let _ = writeln!(out, "Today's mood: {mood}");
        }
        None => {
            let _ = writeln!(
                out,
                "No mood given today: guess from the history, the day and the time."
            );
        }
    }

    if !req.emojis.custom.is_empty() {
        let names: Vec<&str> = req.emojis.custom.keys().map(String::as_str).collect();
        let _ = writeln!(
            out,
            "\nCustom emojis of the workspace, usable too: {}",
            names.join(", ")
        );
    }

    let picks = history::recent(req.history, req.selected);
    if picks.is_empty() {
        let _ = writeln!(out, "\nNo history yet.");
    } else {
        let _ = writeln!(out, "\nPast picks, oldest first:");
        for entry in picks {
            let mood = entry.mood.as_deref().unwrap_or("-");
            let _ = write!(
                out,
                "- {} | mood: {mood} | ",
                entry.at.strftime("%a %Y-%m-%d %H:%M")
            );
            if entry.edited() {
                let _ = write!(
                    out,
                    "suggested `{}`, edited to `{}`",
                    entry.chosen, entry.published
                );
            } else {
                let _ = write!(out, "picked `{}`", entry.published);
            }
            if !entry.hints.is_empty() {
                let _ = write!(out, " | asked for: {}", entry.hints.join("; "));
            }
            let _ = writeln!(out);
        }
    }

    let skipped = history::unselected(req.history, req.unselected);
    if !skipped.is_empty() {
        let _ = writeln!(out, "\nSuggested before but not picked, most recent first:");
        for status in skipped {
            let _ = writeln!(out, "- `{status}`");
        }
    }

    if !req.session.is_empty() {
        let _ = writeln!(
            out,
            "\nAlready shown right now and not wanted, write different ones:"
        );
        for status in req.session {
            let _ = writeln!(out, "- `{status}`");
        }
    }
    if let Some(hint) = req.hint {
        let _ = writeln!(out, "\nFor this batch: {hint}");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn entry(hints: &[&str]) -> Entry {
        Entry {
            at: "2026-12-14T10:00:00[Europe/Paris]".parse().unwrap(),
            mood: Some("tired".into()),
            shown: vec![],
            chosen: Status::parse(":zzz: Nap"),
            published: Status::parse(":zzz: Nap"),
            expires_at: None,
            hints: hints.iter().map(|h| h.to_string()).collect(),
        }
    }

    fn user_prompt(history: &[Entry], hint: Option<&str>) -> String {
        let emojis = Emojis {
            custom: BTreeMap::new(),
        };
        user(&Request {
            now: &"2026-12-14T10:00:00[Europe/Paris]".parse().unwrap(),
            mood: None,
            history,
            selected: 10,
            unselected: 10,
            emojis: &emojis,
            session: &[],
            hint,
        })
    }

    #[test]
    fn passes_the_hint_for_this_batch() {
        assert!(user_prompt(&[], Some("funnier")).contains("For this batch: funnier"));
        assert!(!user_prompt(&[], None).contains("For this batch"));
    }

    #[test]
    fn shows_past_hints() {
        let prompt = user_prompt(&[entry(&["funnier", "no food"])], None);
        assert!(prompt.contains("picked `:zzz: Nap` | asked for: funnier; no food"));
        let prompt = user_prompt(&[entry(&[])], None);
        assert!(!prompt.contains("asked for"));
    }
}
