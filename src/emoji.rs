use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use tracing::{info, warn};

use crate::slack;

const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

/// Emojis Slack will accept: the standard set plus the workspace's custom ones.
pub struct Emojis {
    pub custom: BTreeSet<String>,
}

impl Emojis {
    /// Uses the cache while fresh, refreshes it otherwise. A failed refresh
    /// falls back on the stale cache, or on standard emojis only, with a warning.
    #[tracing::instrument(name = "emojis", skip_all)]
    pub fn load(token: &str, cache: &Path) -> Self {
        let cached = read_cache(cache);
        if let Some((names, age)) = &cached
            && *age < CACHE_TTL
        {
            info!(
                custom = names.len(),
                age_s = age.as_secs(),
                "emoji cache fresh"
            );
            return Self {
                custom: names.clone(),
            };
        }
        match slack::emoji_list(token) {
            Ok(names) => {
                if let Err(e) = write_cache(cache, &names) {
                    warn!("can't write the emoji cache: {e:#}");
                }
                info!(custom = names.len(), "emoji cache refreshed");
                Self { custom: names }
            }
            Err(e) => {
                let custom = match cached {
                    Some((names, _)) => {
                        warn!(
                            custom = names.len(),
                            "can't refresh custom emojis ({e:#}), using the old cache"
                        );
                        names
                    }
                    None => {
                        warn!("can't fetch custom emojis ({e:#}), standard ones only");
                        BTreeSet::new()
                    }
                };
                Self { custom }
            }
        }
    }

    pub fn exists(&self, shortcode: &str) -> bool {
        let name = shortcode.trim_matches(':');
        // Skin tones: `:wave::skin-tone-3:`
        let name = name.split("::").next().unwrap_or(name);
        emojis::get_by_shortcode(name).is_some() || self.custom.contains(name)
    }

    /// The glyph of a standard emoji, for display.
    pub fn glyph(shortcode: &str) -> Option<&'static str> {
        let name = shortcode.trim_matches(':');
        let name = name.split("::").next().unwrap_or(name);
        emojis::get_by_shortcode(name).map(|e| e.as_str())
    }
}

fn read_cache(path: &Path) -> Option<(BTreeSet<String>, Duration)> {
    let age = std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .unwrap_or(Duration::MAX);
    let names = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some((names, age))
}

fn write_cache(path: &Path, names: &BTreeSet<String>) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_vec(names)?)?;
    Ok(())
}
