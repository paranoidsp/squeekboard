/*! Follows the word being typed and turns engine decisions into edits.
 *
 * Pure state: the caller (submission.rs) feeds key events and the
 * app's surrounding text, and applies the returned edits through
 * input-method-v2 (delete_surrounding_text + commit_string, one commit).
 */

use super::engine::{is_word_char, Context, Engine, Pick, Strip};
use super::split_tail;

/// Replace `delete_bytes` before the cursor with `insert`
#[derive(Debug, Clone, PartialEq)]
pub struct Edit {
    pub delete_bytes: u32,
    pub insert: String,
    /// The text the deletion is expected to remove (for checking the
    /// app's surrounding text, and for BackSpace fallback counts)
    pub deleted: String,
}

#[derive(Debug, Clone)]
struct LastCorrection {
    original: String,
    /// What was committed: the correction and its separator
    committed: String,
    sep: String,
}

/// Separators that trigger autocorrect
fn is_trigger(text: &str) -> bool {
    matches!(text, " " | "." | "," | "!" | "?" | ";" | ":")
}

#[derive(Default)]
pub struct Tracker {
    /// The word before the cursor, as far as we know
    word: String,
    /// The token (since the last whitespace) holding it
    token: String,
    last: Option<LastCorrection>,
    /// Time (ms) of the last key we saw, for fields without surrounding text
    last_key_ms: Option<u32>,
}

/// In a field that sends no surrounding text a tap can move the cursor
/// unseen. A pause this long between keys makes the tracked word suspect:
/// forget it rather than delete text elsewhere with BackSpace.
pub const BLIND_IDLE_MS: u32 = 2500;

impl Tracker {
    pub fn new() -> Tracker { Tracker::default() }

    pub fn word(&self) -> &str { &self.word }

    /// Call before each key. `surrounding_known`: the app reports the text
    /// before the cursor (so adopt() sees cursor moves). Without it, a long
    /// pause since the last key drops the word and any pending undo, since a
    /// tap may have moved the cursor.
    pub fn on_key_time(&mut self, now_ms: u32, surrounding_known: bool) {
        if !surrounding_known {
            if let Some(prev) = self.last_key_ms {
                if now_ms.wrapping_sub(prev) > BLIND_IDLE_MS { self.reset(); }
            }
        }
        self.last_key_ms = Some(now_ms);
    }

    pub fn reset(&mut self) {
        self.word.clear();
        self.token.clear();
        self.last = None;
    }

    /// Takes the app's text before the cursor as the truth
    /// (cursor moved, text changed by the app, field focused).
    pub fn adopt(&mut self, before_cursor: &str) {
        let (w, t) = split_tail(before_cursor);
        if w != self.word || t != self.token {
            self.word = w.to_string();
            self.token = t.to_string();
            self.last = None;
        }
    }

    /// Text before the token, from the app's surrounding text, for the
    /// typed-twice rule. None when the app's text doesn't end with our token.
    fn before<'a>(&self, surrounding_before: Option<&'a str>) -> Option<&'a str> {
        surrounding_before.and_then(|s| s.strip_suffix(self.token.as_str()))
    }

    /// The app is about to get `text`. Returns an edit to send instead.
    pub fn on_text(
        &mut self,
        text: &str,
        engine: &Engine,
        autocorrect: bool,
        surrounding_before: Option<&str>,
    ) -> Option<Edit> {
        let mut edit = None;
        if is_trigger(text) && autocorrect && !self.word.is_empty() {
            let ctx = Context { token: &self.token, before: self.before(surrounding_before) };
            if let Some(c) = engine.correction(&self.word, &ctx) {
                let committed = format!("{}{}", c, text);
                edit = Some(Edit { delete_bytes: self.word.len() as u32, insert: committed.clone(), deleted: self.word.clone() });
                self.last = Some(LastCorrection {
                    original: self.word.clone(),
                    committed,
                    sep: text.to_string(),
                });
            } else {
                self.last = None;
            }
        } else {
            self.last = None;
        }
        // follow the text
        let chars: Vec<char> = text.chars().collect();
        if chars.len() == 1 && is_word_char(chars[0]) {
            self.word.push(chars[0]);
            self.token.push(chars[0]);
        } else if text.chars().any(char::is_whitespace) {
            self.word.clear();
            self.token = text.rsplit(char::is_whitespace).next().unwrap_or("").to_string();
        } else {
            self.word.clear();
            self.token.push_str(text);
        }
        if edit.is_some() {
            self.word.clear();
            if text == " " { self.token.clear(); }
        }
        edit
    }

    /// Backspace. Right after a correction it reverts it (and the engine
    /// learns the original); otherwise None and the key goes out as usual.
    pub fn on_erase(&mut self, engine: &mut Engine) -> Option<Edit> {
        if let Some(l) = self.last.take() {
            engine.personal.add(&l.original);
            self.word.clear();
            self.token.clear();
            if l.sep != " " {
                self.token = format!("{}{}", l.original, l.sep);
            }
            return Some(Edit {
                delete_bytes: l.committed.len() as u32,
                insert: format!("{}{}", l.original, l.sep),
                deleted: l.committed.clone(),
            });
        }
        self.word.pop();
        self.token.pop();
        None
    }

    /// Backspace with autocorrect off: just follow it
    pub fn on_erase_plain(&mut self) {
        self.last = None;
        self.word.pop();
        self.token.pop();
    }

    /// A tap on the strip
    pub fn pick(&mut self, pick: &Pick, engine: &mut Engine) -> Option<Edit> {
        match pick {
            Pick::Undo(_) => self.on_erase(engine),
            Pick::Verbatim(w) | Pick::Word(w) => {
                if let Pick::Verbatim(_) = pick { engine.personal.add(w); }
                if self.word.is_empty() { return None; }
                let e = Edit { delete_bytes: self.word.len() as u32, insert: format!("{} ", w), deleted: self.word.clone() };
                self.word.clear();
                self.token.clear();
                self.last = None;
                Some(e)
            }
        }
    }

    pub fn strip(&self, engine: &Engine, autocorrect: bool, surrounding_before: Option<&str>) -> Strip {
        if let Some(l) = &self.last {
            return [Some(Pick::Undo(l.original.clone())), None, None];
        }
        let ctx = Context { token: &self.token, before: self.before(surrounding_before) };
        engine.strip(&self.word, &ctx, autocorrect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autocorrect::engine::{Lexicon, Personal};

    fn engine() -> Engine {
        let lex = Lexicon::parse("the 100\nyou 90\nhello 50\nhelp 60\nkeyboard 10\n");
        Engine::new(lex, None, Personal::load(None))
    }

    fn type_str(t: &mut Tracker, e: &Engine, s: &str) -> Vec<Edit> {
        s.chars().filter_map(|c| t.on_text(&c.to_string(), e, true, None)).collect()
    }

    #[test]
    fn blind_field_forgets_word_after_a_pause() {
        let e = engine();
        let mut t = Tracker::new();
        t.on_key_time(1000, false);
        type_str(&mut t, &e, "tei");
        t.on_key_time(1200, false);
        assert_eq!(t.word(), "tei");
        // a pause longer than BLIND_IDLE_MS with no surrounding text: the
        // cursor may have moved, so no correction is built from the old word
        t.on_key_time(1200 + BLIND_IDLE_MS + 1, false);
        assert_eq!(t.word(), "");
        assert!(t.on_text(" ", &e, true, None).is_none());
        // with surrounding text the app tells us, so a pause changes nothing
        let mut t = Tracker::new();
        t.on_key_time(1000, true);
        type_str(&mut t, &e, "tei");
        t.on_key_time(60000, true);
        assert_eq!(t.word(), "tei");
    }

    #[test]
    fn corrects_on_space_and_undoes() {
        let mut e = engine();
        let mut t = Tracker::new();
        assert!(type_str(&mut t, &e, "teh").is_empty());
        assert_eq!(t.word(), "teh");
        let edit = t.on_text(" ", &e, true, None);
        assert_eq!(edit, Some(Edit { delete_bytes: 3, insert: "the ".into(), deleted: "teh".into() }));
        assert_eq!(t.strip(&e, true, None)[0], Some(Pick::Undo("teh".into())));
        let undo = t.on_erase(&mut e);
        assert_eq!(undo, Some(Edit { delete_bytes: 4, insert: "teh ".into(), deleted: "the ".into() }));
        type_str(&mut t, &e, "teh");
        assert_eq!(t.on_text(" ", &e, true, None), None);
    }

    #[test]
    fn punctuation_and_off() {
        let e = engine();
        let mut t = Tracker::new();
        type_str(&mut t, &e, "yuo");
        assert_eq!(t.on_text(",", &e, true, None), Some(Edit { delete_bytes: 3, insert: "you,".into(), deleted: "yuo".into() }));
        type_str(&mut t, &e, " teh");
        assert_eq!(t.on_text(" ", &e, false, None), None);
    }

    #[test]
    fn backspace_edits_word() {
        let mut e = engine();
        let mut t = Tracker::new();
        type_str(&mut t, &e, "helo");
        t.on_erase(&mut e);
        assert_eq!(t.word(), "hel");
        type_str(&mut t, &e, "lo");
        assert_eq!(t.on_text(" ", &e, true, None), None);
    }

    #[test]
    fn url_token_left_alone() {
        let e = engine();
        let mut t = Tracker::new();
        type_str(&mut t, &e, "example.teh");
        assert_eq!(t.on_text(" ", &e, true, None), None);
    }

    #[test]
    fn typed_twice_with_surrounding() {
        let e = engine();
        let mut t = Tracker::new();
        type_str(&mut t, &e, "teh");
        assert_eq!(t.on_text(" ", &e, true, Some("I said teh and teh")), None);
    }

    #[test]
    fn adopt_and_pick() {
        let mut e = engine();
        let mut t = Tracker::new();
        t.adopt("say hel");
        assert_eq!(t.word(), "hel");
        let s = t.strip(&e, true, None);
        assert!(s.iter().flatten().any(|p| *p == Pick::Word("help".into())), "{:?}", s);
        let edit = t.pick(&Pick::Word("hello".into()), &mut e);
        assert_eq!(edit, Some(Edit { delete_bytes: 3, insert: "hello ".into(), deleted: "hel".into() }));
        assert_eq!(t.word(), "");
    }
}
