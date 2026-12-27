//! Emoji and symbols for Quick Open, as Raycast's picker: found by their
//! names and the words Unicode gives them ("thumbs", "+1", "check"), the
//! ones used lately first. The table (`assets/emoji.tsv`) is made from
//! Unicode's emoji list and CLDR's annotations, plus arrows, keys, math,
//! typography and currency.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const TABLE: &str = include_str!("../assets/emoji.tsv");
/// How many lately used are kept.
const KEPT: usize = 27;

pub struct Emoji {
    pub text: &'static str,
    pub name: &'static str,
    pub group: &'static str,
    words: &'static str,
}

pub fn all() -> &'static [Emoji] {
    static ALL: OnceLock<Vec<Emoji>> = OnceLock::new();
    ALL.get_or_init(|| {
        TABLE
            .lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|line| {
                let mut f = line.split('\t');
                Some(Emoji { text: f.next()?, name: f.next()?, group: f.next()?, words: f.next().unwrap_or("") })
            })
            .collect()
    })
}

/// Those matching `query`, best first.
pub fn find(query: &str) -> Vec<&'static Emoji> {
    let query = query.trim().to_lowercase();
    let mut found: Vec<(f32, usize, &Emoji)> = all()
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let named = crate::apps::name_score(e.name, &query);
            // (Any word of its, or any of its keywords: "+1", "thumbs up".)
            // (One of a single word, once.)
            let worded = e.words.split(" | ").flat_map(|w| std::iter::once(w).chain(w.split(' ').filter(move |one| one.len() < w.len()))).filter_map(|w| crate::apps::name_score(w, &query)).fold(None, |b: Option<f32>, s| Some(b.map_or(s, |b| b.max(s))));
            // (Its name counts most: "thumbs" is 👍's name's start, and only a
            // word of 👎's.)
            let score = match (named.map(|s| s + 20.), worded.map(|s| s - 2.)) {
                (Some(a), Some(b)) => a.max(b),
                (a, b) => a.or(b)?,
            };
            // (Good matches only: subsequences find too much here.)
            (score >= 40.).then_some((score, i, e))
        })
        .collect();
    found.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    found.into_iter().map(|(_, _, e)| e).collect()
}

/// The groups, in Unicode's order, with what's in each.
pub fn groups() -> Vec<(&'static str, Vec<&'static Emoji>)> {
    let mut groups: Vec<(&'static str, Vec<&'static Emoji>)> = Vec::new();
    for e in all() {
        match groups.last_mut() {
            Some((group, list)) if *group == e.group => list.push(e),
            _ => groups.push((e.group, vec![e])),
        }
    }
    groups
}

fn file() -> PathBuf {
    crate::settings::data_dir().join("emoji-lately.json")
}

static LATELY: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// Those used lately, newest first.
pub fn lately() -> Vec<&'static Emoji> {
    let mut lately = LATELY.lock().unwrap();
    let list = lately.get_or_insert_with(|| std::fs::read(file()).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default());
    list.iter().filter_map(|text| all().iter().find(|e| e.text == text)).collect()
}

/// Remember that `text` was used.
pub fn used(text: &str) {
    let mut lately = LATELY.lock().unwrap();
    let list = lately.get_or_insert_with(|| std::fs::read(file()).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default());
    list.retain(|t| t != text);
    list.insert(0, text.to_string());
    list.truncate(KEPT);
    if let Ok(json) = serde_json::to_vec(&*list) {
        let _ = std::fs::write(file(), json);
    }
}

#[cfg(test)]
mod tests {
    use super::{Emoji, all, find, groups};

    /// `find` as it was, each name and word copied to be matched: the order
    /// it gives is the one to keep.
    fn found_before(query: &str) -> Vec<&'static Emoji> {
        fn fold(text: &str) -> String {
            crate::apps::plain_width(text).chars().map(|c| if ('ァ'..='ヶ').contains(&c) { char::from_u32(c as u32 - 0x60).unwrap_or(c) } else { c }).flat_map(char::to_lowercase).collect()
        }
        fn name_score(name: &str, query: &str) -> Option<f32> {
            let (name, query) = (fold(name), fold(query));
            let (name, query) = (name.as_str(), query.as_str());
            let initials: String = name.split(|c: char| !c.is_alphanumeric()).filter_map(|w| w.chars().next()).collect();
            if name == query {
                return Some(100.);
            }
            if name.starts_with(query) {
                return Some(80.);
            }
            if name.split(|c: char| !c.is_alphanumeric()).any(|w| w.starts_with(query)) {
                return Some(60.);
            }
            if initials.starts_with(query) && query.len() > 1 {
                return Some(55.);
            }
            // (Its letters in order, apart: under the 40 wanted, even with
            // a name's 20 more.)
            name.contains(query).then_some(40.)
        }
        let query = query.trim().to_lowercase();
        let mut found: Vec<(f32, usize, &Emoji)> = all()
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let named = name_score(e.name, &query);
                let worded = e.words.split(" | ").flat_map(|w| std::iter::once(w).chain(w.split(' '))).filter_map(|w| name_score(w, &query)).fold(None, |b: Option<f32>, s| Some(b.map_or(s, |b| b.max(s))));
                let score = match (named.map(|s| s + 20.), worded.map(|s| s - 2.)) {
                    (Some(a), Some(b)) => a.max(b),
                    (a, b) => a.or(b)?,
                };
                (score >= 40.).then_some((score, i, e))
            })
            .collect();
        found.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        found.into_iter().map(|(_, _, e)| e).collect()
    }

    #[test]
    fn same_order_as_before() {
        // (What's typed on the way to a name or a word, here and there in
        // the list; and what's not plain lowercase letters.)
        let typed = all().iter().step_by(340).filter_map(|e| e.words.split(" | ").last()).chain(all().iter().step_by(460).map(|e| e.name));
        let mut queries: Vec<String> = typed.flat_map(|w| [1, 2, 4, 9].map(|n| w.chars().take(n).collect::<String>())).collect();
        queries.extend(["+1", "thumbs up", "FLAG: ic", "ｓｍｉｌｅ", "メモ", "côte", "é", "u.s", "tu", "a b", "o'", "zzqqxx"].map(String::from));
        queries.sort();
        queries.dedup();
        for q in &queries {
            let texts = |found: Vec<&Emoji>| found.iter().map(|e| e.text).collect::<Vec<_>>();
            assert_eq!(texts(find(q)), texts(found_before(q)), "for “{q}”");
        }
    }

    #[test]
    fn finds_by_name_and_word() {
        assert!(all().len() > 1900);
        assert_eq!(find("thumbs up").first().map(|e| e.text), Some("👍"));
        assert_eq!(find("thumbs").first().map(|e| e.text), Some("👍"), "Unicode's order when names tie");
        assert!(find("+1").iter().any(|e| e.text == "👍"), "by a keyword");
        assert!(find("check").iter().take(6).any(|e| e.text == "✓" || e.text == "✅"));
        assert!(find("command").iter().any(|e| e.text == "⌘"));
        assert!(find("zzqqxx").is_empty());
        assert_eq!(groups().first().map(|g| g.0), Some("Smileys & Emotion"));
        assert_eq!(groups().last().map(|g| g.0), Some("Text Symbols"));
    }
}
