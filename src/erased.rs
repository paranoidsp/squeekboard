/* SPDX-License-Identifier: GPL-3.0-or-later */

//! squeekboard-omamobile: a finger that slides left from Backspace takes whole
//! words, and what Backspace took can be put back.
//!
//! Nothing goes while the finger is down: the strip shows what will, sliding
//! back takes less, and one deletion is sent when it lifts. What went is kept
//! in memory only, until the next key, another field or half a minute.

use std::time::{Duration, Instant};

pub const KEPT_FOR: Duration = Duration::from_secs(30);
/// Less than this is not worth a button
const LETTERS: usize = 3;
/// (a Wayland message ends at 4096)
const MOST_BYTES: usize = 3000;
/// More is a slip of the finger
pub const MOST_WORDS: usize = 30;

/// The text around the cursor when Backspace went down
pub struct Erased {
    pub field: u32,
    pub left: String,
    pub right: String,
    pub since: Instant,
    /// Going down, Backspace took a correction back: `left` is from after that,
    /// this from before it
    pub was: Option<String>,
    /// ... and that edit went out at this report of the app
    pub undone: Option<u32>,
    /// The finger is up and the strip may offer it
    pub offered: bool,
    /// Our deletion went out, at this report of the app, and left this. (Qt 6
    /// says nothing of it until the next change.)
    pub ours: Option<(u32, String)>,
    /// Whole words went while it was held. Qt 6 tells of the word being
    /// selected, not that it is gone; text put there would replace it anyway.
    pub words: bool,
    /// What went, once the app has told: a field emptied later (a message
    /// sent) is not Backspace's work
    pub settled: Option<String>,
}

impl Erased {
    /// What has gone since, if the text is otherwise the same
    pub fn gone(&self, left: &str, right: &str) -> Option<&str> {
        if right != self.right { return None; }
        // (what went comes back as it was: with the correction)
        let was = self.was.as_ref().and_then(|w| w.strip_prefix(left));
        self.left.strip_prefix(left).map(|t| was.unwrap_or(t)).filter(|t| t.chars().count() >= LETTERS && t.len() <= MOST_BYTES)
            .filter(|t| self.settled.as_ref().map(|s| s == t).unwrap_or(true))
    }

    /// Is this still the text, less what Backspace took?
    pub fn follows(&self, left: &str, right: &str) -> bool { right == self.right && (self.left.starts_with(left) || self.was.as_deref() == Some(left)) }

    /// The app's last word is from before that edit, or from between its two
    /// halves (the key, then the word)
    pub fn told_before_edit(&self, left: &str, serial: u32) -> bool {
        self.undone == Some(serial) && self.was.as_ref().and_then(|w| w.strip_prefix(left)).map(|rest| rest.chars().count() <= 1).unwrap_or(false)
    }

    /// Backspace took back a correction: `deleted` became `insert`
    pub fn taken_back(&mut self, deleted: &str, insert: &str) {
        if insert.is_empty() { return; }
        if let Some(l) = self.left.strip_suffix(deleted) {
            let left = format!("{}{}", l, insert);
            self.was = Some(std::mem::replace(&mut self.left, left));
        } else if let Some(l) = self.left.strip_suffix(insert) {
            // (Qt 6 had not told of the correction either)
            self.was = Some(format!("{}{}", l, deleted));
        }
    }
}

/// The last `words` words of a text, with the spaces between and after them
pub fn last_words(text: &str, words: usize) -> &str {
    let mut rest = text;
    for _ in 0..words.min(MOST_WORDS) {
        rest = rest.trim_end().trim_end_matches(|c: char| !c.is_whitespace());
    }
    let from = rest.len().max(text.len().saturating_sub(MOST_BYTES));
    text.get(from..).unwrap_or("")
}

/// A finger that went down on Backspace. In layout units: a letter key is 36 wide.
pub struct EraseSlide { x: f64, pub words: usize, pub sliding: bool }

const STARTS: f64 = 30.0;
const WORD: f64 = 22.0;

impl EraseSlide {
    pub fn new(x: f64) -> Self { EraseSlide { x, words: 0, sliding: false } }

    /// True if there are now other words to take
    pub fn drag(&mut self, x: f64) -> bool {
        let far = self.x - x;
        let words = if far < STARTS { 0 } else { 1 + ((far - STARTS) / WORD) as usize };
        let other = words != self.words;
        self.words = words;
        self.sliding |= words > 0;
        other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_from_the_end() {
        assert_eq!(last_words("ok so weird one", 1), "one");
        assert_eq!(last_words("ok so weird one ", 2), "weird one ");
        assert_eq!(last_words("ok so", 9), "ok so");
        assert_eq!(last_words("ok so", 0), "");
        assert_eq!(last_words("", 1), "");
        assert_eq!(last_words("caf\u{e9} \u{1f355}", 1), "\u{1f355}");
        assert!(last_words(&"\u{e9}".repeat(3000), 1).len() <= MOST_BYTES);
    }

    #[test]
    fn a_finger_that_comes_back_takes_nothing() {
        let mut s = EraseSlide::new(330.0);
        assert!(!s.drag(310.0) && !s.sliding, "a rolling thumb");
        assert!(s.drag(299.0) && s.words == 1);
        assert!(s.drag(270.0) && s.words == 2);
        assert!(s.drag(325.0) && s.words == 0 && s.sliding);
        assert!(!s.drag(400.0));
    }

    #[test]
    fn what_can_come_back() {
        let mut e = Erased { field: 1, left: "ok so weird one".into(), right: " now".into(), since: Instant::now(), was: None, undone: None, offered: true, ours: None, words: false, settled: None };
        assert_eq!(e.gone("ok so ", " now"), Some("weird one"));
        assert_eq!(e.gone("ok so weird on", " now"), None, "one letter");
        assert_eq!(e.gone("ok so ", ""), None, "the text after it is another");
        assert_eq!(e.gone("ok no ", " now"), None);
        assert_eq!(e.gone("ok so weird one more", " now"), None);
        e.settled = Some("weird one".into());
        assert_eq!(e.gone("ok so ", " now"), Some("weird one"));
        assert_eq!(e.gone("", " now"), None, "emptied by the app since");
    }

    #[test]
    fn a_correction_taken_back_on_the_way() {
        let mut e = Erased { field: 1, left: "ok one two because ".into(), right: "".into(), since: Instant::now(), was: None, undone: None, offered: true, ours: None, words: false, settled: None };
        e.taken_back("because ", "becuase ");
        assert!(e.follows("ok one two becuase ", "") && e.follows("ok one two because ", "") && !e.follows("ok one two bec", " x"));
        assert_eq!(e.gone("ok one ", ""), Some("two because "), "it comes back mended");
        assert!(!e.told_before_edit("ok one two because ", 7), "not sent yet");
        let mut silent = Erased { left: "ok one two becuase ".into(), was: None, right: "".into(), ..e };
        silent.taken_back("because ", "becuase ");
        assert_eq!((silent.left.as_str(), silent.was.as_deref()), ("ok one two becuase ", Some("ok one two because ")));
        let mut e = silent;
        e.undone = Some(7);
        assert!(e.told_before_edit("ok one two because ", 7) && e.told_before_edit("ok one two because", 7) && !e.told_before_edit("ok one two becuase ", 7) && !e.told_before_edit("ok one two because ", 8));
    }
}
