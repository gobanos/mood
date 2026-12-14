use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use serde::Deserialize;
use tracing::{info, warn};

use crate::slack;

const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

/// Slack aliases can point to aliases: give up past this many hops.
const MAX_ALIAS_HOPS: usize = 4;

/// Standard emojis with Slack's names, from iamcal/emoji-data
/// (`mise run emoji-data`). gemoji's names differ: `snowman_with_snow` is
/// Slack's `snowman`.
static STANDARD: LazyLock<HashMap<&'static str, String>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct Entry<'a> {
        #[serde(borrow)]
        names: Vec<&'a str>,
        unified: &'a str,
    }
    let entries: Vec<Entry<'static>> =
        serde_json::from_str(include_str!("../data/emoji.json")).expect("data/emoji.json is valid");
    entries
        .into_iter()
        .flat_map(|e| {
            let glyph = glyph_of(e.unified);
            e.names.into_iter().map(move |n| (n, glyph.clone()))
        })
        .collect()
});

/// The emoji-data images matching `data/emoji.json`'s Unicode version.
const GOOGLE_PICTURES: &str =
    "https://cdn.jsdelivr.net/npm/emoji-datasource-google@16.0.0/img/google/64";

/// ☃️ → `…/2603-fe0f.png`
fn google_picture(glyph: &str) -> String {
    let unified: Vec<String> = glyph.chars().map(|c| format!("{:x}", c as u32)).collect();
    format!("{GOOGLE_PICTURES}/{}.png", unified.join("-"))
}

/// `1F44D-1F3FB` → 👍🏻
fn glyph_of(unified: &str) -> String {
    unified
        .split('-')
        .filter_map(|cp| u32::from_str_radix(cp, 16).ok().and_then(char::from_u32))
        .collect()
}

/// What a shortcode stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Standard,
    Custom,
    Unknown,
}

/// Emojis Slack will accept: the standard set plus the workspace's custom ones.
pub struct Emojis {
    /// As `emoji.list` gives them: name → image URL, or `alias:<name>`.
    pub custom: BTreeMap<String, String>,
}

impl Emojis {
    /// Uses the cache while fresh, refreshes it otherwise. A failed refresh
    /// falls back on the stale cache, or on standard emojis only, with a warning.
    #[tracing::instrument(name = "emojis", skip_all)]
    pub fn load(token: &str, cache: &Path) -> Self {
        let cached = read_cache(cache);
        if let Some((custom, age)) = &cached
            && *age < CACHE_TTL
        {
            info!(
                custom = custom.len(),
                age_s = age.as_secs(),
                "emoji cache fresh"
            );
            return Self {
                custom: custom.clone(),
            };
        }
        match slack::emoji_list(token) {
            Ok(custom) => {
                if let Err(e) = write_cache(cache, &custom) {
                    warn!("can't write the emoji cache: {e:#}");
                }
                info!(custom = custom.len(), "emoji cache refreshed");
                Self { custom }
            }
            Err(e) => {
                let custom = match cached {
                    Some((custom, _)) => {
                        warn!(
                            custom = custom.len(),
                            "can't refresh custom emojis ({e:#}), using the old cache"
                        );
                        custom
                    }
                    None => {
                        warn!("can't fetch custom emojis ({e:#}), standard ones only");
                        BTreeMap::new()
                    }
                };
                Self { custom }
            }
        }
    }

    pub fn kind(&self, shortcode: &str) -> Kind {
        let name = base_name(shortcode);
        if STANDARD.contains_key(name) {
            Kind::Standard
        } else if self.custom.contains_key(name) {
            Kind::Custom
        } else {
            Kind::Unknown
        }
    }

    pub fn exists(&self, shortcode: &str) -> bool {
        self.kind(shortcode) != Kind::Unknown
    }

    /// The glyph of a standard emoji, or of a custom alias to one.
    pub fn glyph(&self, shortcode: &str) -> Option<&str> {
        match self.resolve(base_name(shortcode))? {
            Resolved::Standard(glyph) => Some(glyph),
            Resolved::Image(_) => None,
        }
    }

    /// An image of the emoji: a custom one's own, aliases followed, or the
    /// Google drawing of a standard one.
    pub fn picture_url(&self, shortcode: &str) -> Option<String> {
        match self.resolve(base_name(shortcode))? {
            Resolved::Image(url) => Some(url.to_string()),
            Resolved::Standard(glyph) => Some(google_picture(glyph)),
        }
    }

    /// Names matching `query`, without colons: prefix matches first, then
    /// the ones containing it, shortest first in each group.
    pub fn complete(&self, query: &str, limit: usize) -> Vec<String> {
        let query = query.to_lowercase();
        let names = STANDARD
            .keys()
            .copied()
            .chain(self.custom.keys().map(String::as_str));
        let (mut prefix, mut inner) = (Vec::new(), Vec::new());
        for name in names {
            if name.starts_with(&query) {
                prefix.push(name);
            } else if name.contains(&query) {
                inner.push(name);
            }
        }
        let by_length = |a: &&str, b: &&str| a.len().cmp(&b.len()).then(a.cmp(b));
        prefix.sort_by(by_length);
        inner.sort_by(by_length);
        prefix
            .into_iter()
            .chain(inner)
            .take(limit)
            .map(String::from)
            .collect()
    }

    fn resolve<'a>(&'a self, name: &str) -> Option<Resolved<'a>> {
        if let Some(glyph) = STANDARD.get(name) {
            return Some(Resolved::Standard(glyph));
        }
        let mut value = self.custom.get(name)?;
        for _ in 0..MAX_ALIAS_HOPS {
            let Some(target) = value.strip_prefix("alias:") else {
                return Some(Resolved::Image(value));
            };
            if let Some(glyph) = STANDARD.get(target) {
                return Some(Resolved::Standard(glyph));
            }
            value = self.custom.get(target)?;
        }
        None
    }
}

enum Resolved<'a> {
    Standard(&'a str),
    Image(&'a str),
}

/// `:wave::skin-tone-3:` → `wave`
fn base_name(shortcode: &str) -> &str {
    let name = shortcode.trim_matches(':');
    name.split("::").next().unwrap_or(name)
}

/// The old cache held names only: it doesn't parse, and gets refetched.
fn read_cache(path: &Path) -> Option<(BTreeMap<String, String>, Duration)> {
    let age = std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .unwrap_or(Duration::MAX);
    let custom = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some((custom, age))
}

fn write_cache(path: &Path, custom: &BTreeMap<String, String>) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_vec(custom)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emojis() -> Emojis {
        Emojis {
            custom: BTreeMap::from([
                (
                    "partyparrot".into(),
                    "https://emoji.slack-edge.com/p.gif".into(),
                ),
                ("pp".into(), "alias:partyparrot".into()),
                ("yes".into(), "alias:+1".into()),
                ("selfie-loop".into(), "alias:selfie-loop".into()),
            ]),
        }
    }

    /// Names Slack uses and gemoji doesn't, or the other way around.
    #[test]
    fn knows_slack_names_not_gemoji_ones() {
        let e = emojis();
        assert_eq!(e.kind(":snowman:"), Kind::Standard);
        assert_eq!(e.kind(":snowman_without_snow:"), Kind::Standard);
        assert_eq!(e.kind(":man-facepalming:"), Kind::Standard);
        assert_eq!(e.kind(":snowman_with_snow:"), Kind::Unknown);
        assert_eq!(e.glyph(":snowman:"), Some("\u{2603}\u{FE0F}"));
        assert_eq!(e.glyph(":snowman_without_snow:"), Some("\u{26C4}"));
    }

    #[test]
    fn standard_pictures_come_from_google() {
        let e = emojis();
        assert_eq!(
            e.picture_url(":snowman:").as_deref(),
            Some(
                "https://cdn.jsdelivr.net/npm/emoji-datasource-google@16.0.0/img/google/64/2603-fe0f.png"
            )
        );
        assert!(
            e.picture_url(":man-facepalming:")
                .unwrap()
                .ends_with("/1f926-200d-2642-fe0f.png")
        );
    }

    #[test]
    fn handles_skin_tones() {
        let e = emojis();
        assert_eq!(e.kind(":wave::skin-tone-3:"), Kind::Standard);
        assert_eq!(e.glyph(":+1::skin-tone-2:"), Some("👍"));
    }

    #[test]
    fn follows_aliases() {
        let e = emojis();
        assert_eq!(e.kind(":pp:"), Kind::Custom);
        assert_eq!(
            e.picture_url(":pp:").as_deref(),
            Some("https://emoji.slack-edge.com/p.gif")
        );
        assert_eq!(e.glyph(":pp:"), None);
        assert_eq!(e.glyph(":yes:"), Some("👍"));
        assert!(e.picture_url(":yes:").unwrap().ends_with("/1f44d.png"));
        assert_eq!(e.glyph(":selfie-loop:"), None);
        assert_eq!(e.picture_url(":selfie-loop:"), None);
    }

    #[test]
    fn completes_prefix_first_then_substring() {
        let e = emojis();
        let names = e.complete("snowm", 8);
        assert_eq!(names[0], "snowman");
        assert!(names.contains(&"snowman_without_snow".to_string()));
        let names = e.complete("PARROT", 8);
        assert_eq!(names[0], "parrot");
        assert!(names.contains(&"partyparrot".to_string()));
        assert_eq!(e.complete("a", 8).len(), 8);
        assert!(e.complete("zzzzzz", 8).is_empty());
    }

    #[test]
    fn unknown_is_unknown() {
        let e = emojis();
        assert_eq!(e.kind(":nope:"), Kind::Unknown);
        assert_eq!(e.glyph(":nope:"), None);
        assert_eq!(e.picture_url(":nope:"), None);
    }
}
