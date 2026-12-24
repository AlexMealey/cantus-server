//! Which words are useful as tags, and what kind they are.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema, sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum TagKind {
    Genre,
    Mood,
    #[default]
    Other,
}

/// "Hip-Hop" and "hip hop" are the same tag.
pub fn key(name: &str) -> String {
    let name = name.to_lowercase().replace(['-', '_'], " ");
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

const MOODS: &[&str] = &[
    "aggressive",
    "angry",
    "atmospheric",
    "beautiful",
    "bittersweet",
    "calm",
    "cheerful",
    "chill",
    "chillout",
    "cozy",
    "dark",
    "dreamy",
    "energetic",
    "epic",
    "ethereal",
    "feel good",
    "fun",
    "gloomy",
    "happy",
    "haunting",
    "hopeful",
    "hypnotic",
    "intense",
    "intimate",
    "laid back",
    "love",
    "melancholic",
    "melancholy",
    "mellow",
    "nostalgic",
    "party",
    "peaceful",
    "playful",
    "quirky",
    "relaxed",
    "relaxing",
    "romantic",
    "sad",
    "sentimental",
    "sexy",
    "sleep",
    "sombre",
    "soothing",
    "summer",
    "triumphant",
    "upbeat",
    "uplifting",
    "warm",
    "whimsical",
];

/// About the listener instead of the music
const NOISE: &[&str] = &[
    "albums i own",
    "all",
    "amazing",
    "awesome",
    "best",
    "check out",
    "cool",
    "cover",
    "covers",
    "favorite",
    "favorite songs",
    "favorites",
    "favourite",
    "favourite songs",
    "favourites",
    "good",
    "great",
    "i love",
    "listen",
    "loved",
    "music",
    "my music",
    "new",
    "other",
    "seen live",
    "songs",
    "spotify",
    "to listen",
    "under 2000 listeners",
    "unknown",
    "various artists",
];

/// `None` for words that say nothing about the music.
pub fn sort(name: &str, artists: &HashSet<String>) -> Option<TagKind> {
    let key = key(name);
    let useless = !(2..=30).contains(&key.chars().count())
        || key.chars().all(|c| c.is_ascii_digit())
        || artists.contains(&key)
        || NOISE.contains(&key.as_str())
        || key.starts_with("my ");
    (!useless).then(|| match MOODS.contains(&key.as_str()) {
        true => TagKind::Mood,
        false => TagKind::Other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_describes_music() {
        let artists = HashSet::from(["miles davis".to_owned()]);
        assert_eq!(sort("Melancholic", &artists), Some(TagKind::Mood));
        assert_eq!(sort("trumpet", &artists), Some(TagKind::Other));
        assert_eq!(sort("90s", &artists), Some(TagKind::Other));
        for noise in ["seen live", "Miles Davis", "1959", "x", "My favourites"] {
            assert_eq!(sort(noise, &artists), None, "{noise}");
        }
        assert_eq!(key(" Hip-Hop "), key("hip  hop"));
    }
}
