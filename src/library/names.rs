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

    fn known(&self, name: &str) -> Option<&String> {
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
