use std::fmt;

use anyhow::{Context, Result, bail};
use jiff::civil::Time;
use jiff::{Span, Timestamp, ZonedDateTime};

#[derive(Debug, Clone, Copy)]
pub enum Expiry {
    For(Span),
    Until(Time),
    Never,
}

impl Expiry {
    /// Any of the CLI syntaxes: `2h`, `19:00` or `never`.
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("never") {
            Ok(Self::Never)
        } else if s.contains(':') {
            Self::parse_until(s)
        } else {
            Self::parse_for(s)
        }
    }

    pub fn parse_for(s: &str) -> Result<Self> {
        let span: Span = s
            .parse()
            .with_context(|| format!("invalid duration `{s}` (try 2h, 30m, 1h30m)"))?;
        if !span.is_positive() {
            bail!("the duration must be positive");
        }
        Ok(Self::For(span))
    }

    pub fn parse_until(s: &str) -> Result<Self> {
        let time: Time = s
            .parse()
            .with_context(|| format!("invalid time `{s}` (try 19:00)"))?;
        Ok(Self::Until(time))
    }

    /// None when the status never expires.
    pub fn at(&self, now: &ZonedDateTime) -> Result<Option<Timestamp>> {
        let when = match self {
            Self::Never => return Ok(None),
            Self::For(span) => now.checked_add(*span)?,
            // The next occurrence: today if still ahead, tomorrow otherwise.
            Self::Until(time) => {
                let today = now.with().time(*time).build()?;
                if today > *now {
                    today
                } else {
                    today.tomorrow()?
                }
            }
        };
        Ok(Some(when.timestamp()))
    }
}

impl fmt::Display for Expiry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::For(span) => write!(f, "{span:#}"),
            Self::Until(time) => write!(f, "{}", time.strftime("%H:%M")),
            Self::Never => write!(f, "never"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> ZonedDateTime {
        "2026-12-14T10:00:00[Europe/Paris]".parse().unwrap()
    }

    fn at(input: &str) -> Option<String> {
        Expiry::parse(input).unwrap().at(&now()).unwrap().map(|t| {
            t.to_zoned_datetime(now().time_zone().clone())
                .strftime("%a %H:%M")
                .to_string()
        })
    }

    #[test]
    fn parses_the_cli_syntaxes() {
        assert_eq!(at("2h"), Some("Mon 12:00".into()));
        assert_eq!(at("19:00"), Some("Mon 19:00".into()));
        assert_eq!(at("09:00"), Some("Tue 09:00".into()));
        assert_eq!(at("never"), None);
        assert_eq!(at(" Never "), None);
    }

    #[test]
    fn rejects_garbage() {
        assert!(Expiry::parse("soon").is_err());
        assert!(Expiry::parse("").is_err());
        assert!(Expiry::parse("25:00").is_err());
    }

    #[test]
    fn displays_back_in_the_cli_syntax() {
        for input in ["2h", "1h 30m", "19:00", "never"] {
            assert_eq!(Expiry::parse(input).unwrap().to_string(), input);
        }
        assert_eq!(Expiry::For(Span::new().hours(24)).to_string(), "24h");
    }
}
