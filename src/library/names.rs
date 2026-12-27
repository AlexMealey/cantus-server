//! Finds the artists that a name in a file means, among those in the library.

use std::collections::HashMap;

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// Only letters and digits, without case and accents.
pub fn plain(text: &str) -> String {
    text.nfkd()
        .filter(|c| !is_combining_mark(*c) && c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Between two artists, if those are not part of a name
const SEPARATORS: &[&str] = &[
    ", ", " & ", " x ", " X ", " × ", " and ", " vs. ", " vs ", " / ", " + ",
];
/// Longer ones are left alone.
const MAX_PARTS: usize = 12;

#[derive(Debug, Default, PartialEq)]
pub struct Meaning {
    /// Certain, because all of these are in the library
    pub split: Option<Vec<String>>,
    /// For a person to decide, best first
    pub suggestions: Vec<Vec<String>>,
}

/// A name that may stand for several artists, such as "Ana & Ben feat. Cleo"
#[derive(Debug, PartialEq)]
pub struct Joint {
    pub main: String,
    /// One for each "feat."; these can be joint names too
    pub guests: Vec<String>,
}

impl Joint {
    /// `None` if it can only be one artist.
    pub fn new(name: &str) -> Option<Self> {
        let words: Vec<&str> = name.split_whitespace().collect();
        let mut sides: Vec<Vec<&str>> = vec![vec![]];
        let mut brackets = false;
        for (index, word) in words.iter().enumerate() {
            let plain = word.trim_start_matches(['(', '[']);
            let featured = ["feat.", "feat", "ft.", "ft", "featuring"]
                .iter()
                .any(|feat| plain.eq_ignore_ascii_case(feat));
            // "Little Feat" and "Ft. Worth" are names.
            if featured && index + 1 < words.len() && sides.last().is_some_and(|s| !s.is_empty()) {
                brackets |= plain != *word;
                sides.push(vec![]);
            } else {
                sides.last_mut()?.push(word);
            }
        }
        let mut sides = sides.into_iter().map(|side| side.join(" "));
        let main = sides.next()?;
        let guests: Vec<String> = sides
            .map(|side| match brackets {
                true => side.trim_end_matches([')', ']']).to_owned(),
                false => side,
            })
            .collect();
        (!guests.is_empty() || Names::has_parts(&main)).then_some(Self { main, guests })
    }
}

pub struct Names {
    /// Names and aliases as they are matched when saving, with what the artist is called
    exact: HashMap<String, String>,
    /// The same, but in plain form
    alike: HashMap<String, String>,
}

impl Names {
    /// Takes pairs of a key and the artist's name.
    pub fn new(known: Vec<(String, String)>) -> Self {
        let alike = known.iter().map(|(key, name)| (plain(key), name.clone()));
        Self {
            alike: alike.filter(|(key, _)| !key.is_empty()).collect(),
            exact: known.into_iter().collect(),
        }
    }

    /// Takes only what the artists are called.
    pub fn called(names: Vec<String>) -> Self {
        let pairs = names.into_iter().map(|name| (name.to_lowercase(), name));
        Self::new(pairs.collect())
    }

    /// Whether a name could be several, going by what stands between them
    pub fn has_parts(name: &str) -> bool {
        (2..=MAX_PARTS).contains(&parts(name).len())
    }

    /// The artists that a name consists of, if all of them are known.
    pub fn split(&self, name: &str) -> Option<Vec<String>> {
        self.meaning(name)?.split
    }

    pub fn known(&self, name: &str) -> Option<&String> {
        let exact = self.exact.get(&name.trim().to_lowercase());
        exact.or_else(|| self.alike.get(&plain(name)))
    }

    /// `None` if there is nothing to say about a name.
    pub fn meaning(&self, name: &str) -> Option<Meaning> {
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if self.exact.contains_key(&name.to_lowercase()) {
            return None;
        }
        let mut found = Meaning::default();
        if let Some(known) = self.alike.get(&plain(&name)) {
            found.suggestions.push(vec![known.clone()]);
            return Some(found);
        }
        let parts = parts(&name);
        if (2..=MAX_PARTS).contains(&parts.len()) {
            if let Some(split) = self.all_known(&name, &parts) {
                found.split = Some(split);
                return Some(found);
            }
            // "Bob Marley & The Wailers" are one band.
            let band = parts[1..].iter().any(|(start, end)| {
                let part = name[*start..*end].to_lowercase();
                part.starts_with("the ") || part.starts_with("his ") || part.starts_with("her ")
            });
            if !band {
                let split = parts.iter().map(|(start, end)| {
                    let part = &name[*start..*end];
                    self.known(part).cloned().unwrap_or(part.to_owned())
                });
                found.suggestions.push(split.collect());
            }
        }
        if let Some(known) = self.typo(&plain(&name)) {
            found.suggestions.push(vec![known]);
        }
        (!found.suggestions.is_empty()).then_some(found)
    }

    /// Artists that together make up the name. They can contain separators themselves.
    fn all_known(&self, name: &str, parts: &[(usize, usize)]) -> Option<Vec<String>> {
        if parts.is_empty() {
            return Some(vec![]);
        }
        (1..=parts.len()).rev().find_map(|count| {
            let known = self.known(&name[parts[0].0..parts[count - 1].1])?;
            let rest = self.all_known(name, &parts[count..])?;
            Some([vec![known.clone()], rest].concat())
        })
    }

    fn typo(&self, name: &str) -> Option<String> {
        let length = name.chars().count();
        let allowed = match length {
            0..5 => return None,
            5..10 => 1,
            _ => 2,
        };
        let near = self.alike.iter().filter_map(|(key, known)| {
            let distance = distance(name, key, allowed)?;
            (key.chars().count() >= 5).then_some((distance, key, known))
        });
        near.min().map(|(.., known)| known.clone())
    }
}

/// Where the parts of a name start and end
fn parts(name: &str) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    let (mut start, mut at) = (0, 0);
    while at < name.len() {
        let found = SEPARATORS.iter().find(|s| name[at..].starts_with(**s));
        match found {
            Some(separator) => {
                parts.push((start, at));
                at += separator.len();
                // "A, B, and C"
                at += if name[at..].starts_with("and ") { 4 } else { 0 };
                at += if name[at..].starts_with("& ") { 2 } else { 0 };
                start = at;
            }
            None => at += name[at..].chars().next().map_or(1, char::len_utf8),
        }
    }
    parts.push((start, name.len()));
    parts.retain(|(start, end)| !name[*start..*end].trim().is_empty());
    parts
}

/// How many letters differ, unless there are more than `most`.
fn distance(a: &str, b: &str, most: usize) -> Option<usize> {
    let b: Vec<char> = b.chars().collect();
    if a.chars().count().abs_diff(b.len()) > most {
        return None;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let replaced = diagonal + usize::from(x != *y);
            diagonal = row[j + 1];
            row[j + 1] = replaced.min(row[j] + 1).min(diagonal + 1);
        }
    }
    Some(row[b.len()]).filter(|distance| *distance <= most)
}

/// Whether two plain names probably mean the same thing, such as one with an addition.
pub fn similar(a: &str, b: &str) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let length = short.chars().count();
    a == b && !a.is_empty()
        || length >= 3 && long.contains(short)
        || length >= 5 && distance(a, b, 2).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(known: &[&str]) -> Names {
        let pair = |name: &&str| (name.to_lowercase(), name.to_string());
        Names::new(known.iter().map(pair).collect())
    }

    fn split(names: &Names, name: &str) -> Vec<String> {
        names.meaning(name).unwrap().split.unwrap()
    }

    fn suggested(names: &Names, name: &str) -> Vec<Vec<String>> {
        let meaning = names.meaning(name).unwrap_or_default();
        assert_eq!(meaning.split, None, "{name}");
        meaning.suggestions
    }

    #[test]
    fn finds_other_spellings() {
        let names = names(&["Tristam", "Beyoncé", "AC/DC", "!!!", "Mo"]);
        for (spelling, name) in [
            ("Tristam,", "Tristam"),
            ("BEYONCE", "Beyoncé"),
            ("ACDC", "AC/DC"),
            ("Tristan", "Tristam"),
        ] {
            assert_eq!(suggested(&names, spelling), [[name]], "{spelling}");
        }
        // Known already, too different, too short, or nothing but signs
        for name in ["tristam", " Tristam ", "Tristania", "Moe", "???"] {
            assert_eq!(names.meaning(name), None, "{name}");
        }
    }

    #[test]
    fn notices_joint_names() {
        let joint = |name| Joint::new(name).map(|joint| (joint.main, joint.guests));
        let both = |main: &str, guest: &str| Some((main.into(), vec![guest.into()]));
        assert_eq!(joint("A & B feat. C, D"), both("A & B", "C, D"));
        assert_eq!(joint("A (Ft. B)"), both("A", "B"));
        assert_eq!(joint("Ána [featuring Bén]"), both("Ána", "Bén"));
        assert_eq!(joint("A x B"), Some(("A x B".into(), vec![])));
        assert_eq!(
            joint("A feat. B ft C"),
            Some(("A".into(), vec!["B".into(), "C".into()]))
        );
        for name in ["Little Feat", "Ft. Worth", "Max X", "Conqueror's Blade", ""] {
            assert_eq!(joint(name), None, "{name}");
        }
    }

    #[test]
    fn splits_only_when_everyone_is_known() {
        let names = names(&["Tristam", "Braken", "Earth, Wind & Fire"]);
        let both = ["Tristam", "Braken"];
        for name in [
            "Tristam & braken",
            "Tristam, Braken",
            "Tristam x Braken",
            "Tristam and Braken",
        ] {
            assert_eq!(split(&names, name), both, "{name}");
        }
        assert_eq!(names.meaning("Earth, Wind & Fire"), None);
        assert_eq!(
            split(&names, "Earth, Wind & Fire & Tristam"),
            ["Earth, Wind & Fire", "Tristam"]
        );
        assert_eq!(
            suggested(&names, "tristam & Somebody"),
            [["Tristam", "Somebody"]]
        );
        assert_eq!(suggested(&names, "A, B, and C"), [["A", "B", "C"]]);
        for band in ["Florence & The Machine", "Simon Andx", "Max X", "Ana,"] {
            assert_eq!(names.meaning(band), None, "{band}");
        }
    }
}
