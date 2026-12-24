/*! Which words follow which: data/words/pairs.txt (tools/gen-pairs.py).
 *
 * The text stays as it is in memory, one line for each first word, sorted; a
 * line is read when its word is needed.
 */

use std::collections::HashMap;

/// The start of a sentence, as if it were a word
pub const START: &str = "^";

#[derive(Default)]
pub struct Pairs {
    text: String,
    /// Where each line begins, in the order of their first words
    lines: Vec<u32>,
}

/// What came after one word
#[derive(Default, Clone, Debug)]
pub struct After {
    /// How often the word was followed by any word
    pub total: u32,
    pub words: HashMap<String, u32>,
    /// The most frequent first
    pub order: Vec<String>,
}

impl Pairs {
    pub fn parse(text: String) -> Pairs {
        let mut lines = Vec::new();
        let mut at = 0;
        for l in text.split_inclusive('\n') {
            if !l.starts_with('#') && l.len() > 1 { lines.push(at as u32); }
            at += l.len();
        }
        let key = |i: &u32| text[*i as usize..].split(' ').next().unwrap_or("");
        lines.sort_by(|a, b| key(a).cmp(key(b)));
        Pairs { text, lines }
    }

    pub fn is_empty(&self) -> bool { self.lines.is_empty() }

    /// `prev` in lower case
    pub fn after(&self, prev: &str) -> Option<After> {
        let line = |i: &u32| self.text[*i as usize..].split('\n').next().unwrap_or("");
        let i = self.lines.binary_search_by(|i| line(i).split(' ').next().unwrap_or("").cmp(prev)).ok()?;
        let mut it = line(&self.lines[i]).split(' ').skip(1);
        let mut out = After { total: it.next()?.parse().ok()?, ..After::default() };
        while let (Some(w), Some(c)) = (it.next(), it.next()) {
            out.words.insert(w.to_string(), c.parse().ok()?);
            out.order.push(w.to_string());
        }
        Some(out)
    }
}

/// A pair has to be seen this often to outweigh how common its second word is
pub const PRIOR: f32 = 60.0;

impl After {
    /// How much more likely `word` is after this one than anywhere (natural
    /// log; below 0: less likely). `share`: its share of all words.
    pub fn gain(&self, word: &str, share: f32) -> f32 {
        let share = share.max(1e-9);
        // a pair that is missing came twice at most: no news for a rare word
        let c = self.words.get(word).map(|c| *c as f32).unwrap_or_else(|| (self.total as f32 * share).min(2.0));
        (((c + PRIOR * share) / (self.total as f32 + PRIOR)) / share).ln()
    }
}

/// How much the one word before weighs next to the two before (in times those two came)
const ONE: f32 = 5.0;

impl After {
    /// What comes after two words, and where those say little, after the second one alone
    pub fn with_two(mut self, two: &After) -> After {
        let part = two.total as f32 / (two.total as f32 + ONE);
        for c in self.words.values_mut() { *c = (*c as f32 * (1.0 - part)).round() as u32; }
        for (w, c) in &two.words {
            *self.words.entry(w.clone()).or_insert(0) += (part * *c as f32 / two.total as f32 * self.total as f32).round() as u32;
            if !self.order.contains(w) { self.order.push(w.clone()); }
        }
        let words = &self.words;
        self.order.sort_by(|a, b| words[b].cmp(&words[a]));
        self
    }
}

/// The two words that the next one follows, as triples.txt has them: "in_the", "^_this"
pub fn previous_two(before: &str) -> Option<String> {
    let last = previous(before).filter(|w| w != START)?;
    let t = before.trim_end_matches(' ');
    let start = t.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
    // (a quote or bracket opened in between: another thought)
    if t[start..].chars().next().map(|c| !super::engine::is_word_char(c)).unwrap_or(true) { return None; }
    Some(format!("{}_{}", previous(&t[..start])?, last))
}

/// The word that the next one follows: the last of `before` if nothing but
/// spaces stands after it, or the start of a sentence. None after a comma, a
/// number or anything else.
pub fn previous(before: &str) -> Option<String> {
    let t = before.trim_end_matches(' ');
    if t.is_empty() || t.ends_with(['.', '!', '?', '\n']) { return Some(START.to_string()); }
    let w = t.rsplit(|c: char| c.is_whitespace()).next()?.trim_start_matches(['"', '\'', '(', '\u{201c}', '\u{2018}']);
    if w.is_empty() || !w.chars().all(super::engine::is_word_char) { return None; }
    Some(w.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup() {
        let p = Pairs::parse("# note\n^ 100 I 40 the 30\non 50 my 20 the 20\na 9 lot 5\n".into());
        assert_eq!(p.after("a").unwrap().order, ["lot"]);
        let on = p.after("on").unwrap();
        assert_eq!((on.total, on.words["my"]), (50, 20));
        assert!(p.after("zebra").is_none() && p.after("# note").is_none());
        assert!(on.gain("my", 0.01) > 2.0 && on.gain("way", 0.2) < 0.0 && on.gain("rare", 0.001).abs() < 0.01);
    }

    #[test]
    fn two_words() {
        for (b, w) in [("on my ", Some("on_my")), ("This ", Some("^_this")), ("so. This ", Some("^_this")), ("", None), ("so. ", None), ("oh, this ", None), ("at (the ", None), ("in 3 days ", None)] {
            assert_eq!(previous_two(b).as_deref(), w, "{:?}", b);
        }
        let p = Pairs::parse("the 1000 same 50 way 40 end 30\n".into()).after("the").unwrap();
        let t = Pairs::parse("in_the 200 end 60 morning 40\n".into()).after("in_the").unwrap();
        assert_eq!(p.with_two(&t).order[..2], ["end", "morning"]);
    }

    #[test]
    fn previous_words() {
        for (b, w) in [("", Some("^")), ("on my ", Some("my")), ("so. ", Some("^")), ("so, ", None), ("(On ", Some("on")), ("in 3 ", None), ("a/b ", None), ("don't ", Some("don't"))] {
            assert_eq!(previous(b).as_deref(), w, "{:?}", b);
        }
    }
}
