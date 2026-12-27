//! What kinds of tags there are, and which are the same.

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_are_the_same_tag() {
        assert_eq!(key(" Hip-Hop "), key("hip  hop"));
    }
}
