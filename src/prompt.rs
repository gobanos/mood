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
}

pub fn system(count: usize) -> String {
    format!(
        "You write Slack statuses for one person.\n\
         Each status is short (a few words) with exactly one emoji, as a Slack :shortcode:. Light, fun tone.\n\
         Write in English, unless the person's past published statuses are mostly in another language: then use that one. \
         Moods may be in any language: they never decide the status language.\n\
         Learn the person's taste from their history. What they picked matters; how they edited it matters most, \
         since the edit is what they really wanted. Steer away from the kind of suggestions they did not pick.\n\
         Return exactly {count} different suggestions as strict JSON, nothing else:\n\
         {{\"suggestions\":[{{\"emoji\":\":shortcode:\",\"text\":\"...\"}}]}}\n\
         The text has no emoji and at most {MAX_TEXT_CHARS} characters."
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
        let names: Vec<&str> = req.emojis.custom.iter().map(String::as_str).collect();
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
                let _ = writeln!(
                    out,
                    "suggested `{}`, edited to `{}`",
                    entry.chosen, entry.published
                );
            } else {
                let _ = writeln!(out, "picked `{}`", entry.published);
            }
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
    out
}
