use anyhow::{Context, Result, bail};
use jiff::civil::Time;
use jiff::{Span, Timestamp, ZonedDateTime};

pub enum Expiry {
    For(Span),
    Until(Time),
    Never,
}

impl Expiry {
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
