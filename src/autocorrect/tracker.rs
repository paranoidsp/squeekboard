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
    /// Capitalise the first word of the field / after . ! ? and a newline
    caps_first: bool,
    caps_after: bool,
    /// The next letter starts a sentence: Some(true) after the field start
    /// or a sentence end, Some(false) in a sentence, None when unknown
    at_start: Option<bool>,
    /// . ! or ? was typed and a space may follow
    pending_end: bool,
    /// The sentence start is the field's first word (not after a stop)
    start_is_field: bool,
}

/// Where the text before the cursor leaves the next letter: Some(true) at
/// the field start (`first`) or after a sentence end or newline (`after`).
pub fn sentence_start(before: &str, first: bool, after: bool) -> Option<bool> {
    if before.is_empty() { return Some(first); }
    if before.ends_with('\n') { return Some(after); }
    let trimmed = before.trim_end_matches([' ', '\t']);
    if trimmed.len() == before.len() { return Some(false); }   // inside a word or after a mark
    if trimmed.is_empty() { return Some(first); }
    if trimmed.ends_with('\n') { return Some(after); }
    Some(after && trimmed.ends_with(['.', '!', '?']))
}

/// In a field that sends no surrounding text a tap can move the cursor
/// unseen. A pause this long between keys makes the tracked word suspect:
/// forget it rather than delete text elsewhere with BackSpace.
pub const BLIND_IDLE_MS: u32 = 2500;

/// Should the tracker take the app's text as the truth at this key?
/// `cause_other`: the app said the last change was not ours. GTK3 never
/// says so for its own edits, and does not even report them until the
/// next commit: after `gtk_entry_set_text("")` (an app clearing its field
/// after sending) the keyboard still saw the old text, and the next word
/// was followed as old-word + new letters ('E' + 'hi' -> corrected to
/// 'Who'; 'E' + 'teh' never corrected). The first surrounding text after
/// our next commit shows it: it ends with what we just committed
/// (`has_our_commit`) but not with the word we follow. That is an app
/// edit, so adopt it. Text that still lacks our commit, or whose last
/// token is a shorter prefix of ours (`lags`), is a stale report (Chromium)
/// and is left alone.
pub fn app_changed_text(
    same_serial: bool,
    cause_other: bool,
    agrees: bool,
    has_our_commit: bool,
    lags: bool,
) -> bool {
    if same_serial { return false; }    // nothing new since our commit
    if cause_other { return true; }
    !agrees && has_our_commit && !lags
}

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

    pub fn set_caps(&mut self, first: bool, after: bool) {
        self.caps_first = first;
        self.caps_after = after;
    }

    pub fn reset(&mut self) {
        self.at_start = None;
        self.pending_end = false;
        self.word.clear();
        self.token.clear();
        self.last = None;
    }

    /// True when the app's text before the cursor ends with the word and
    /// token we are following (so it agrees with what we typed)
    pub fn agrees_with(&self, before_cursor: &str) -> bool {
        let (w, t) = split_tail(before_cursor);
        w == self.word && t == self.token
    }

    /// The app's last token is a shorter prefix of ours: its report
    /// predates our latest letters
    pub fn lags(&self, before_cursor: &str) -> bool {
        let (_, t) = split_tail(before_cursor);
        t.len() < self.token.len() && self.token.starts_with(t)
    }

    /// Takes the app's text before the cursor as the truth
    /// (cursor moved, text changed by the app, field focused).
    pub fn adopt(&mut self, before_cursor: &str) {
        self.at_start = sentence_start(before_cursor, self.caps_first, self.caps_after);
        self.pending_end = false;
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
        let mut cap = None;
        if self.at_start == Some(true) && self.word.is_empty() && text.chars().count() == 1 {
            let c = text.chars().next().unwrap();
            if c.is_lowercase() {
                let up: String = c.to_uppercase().collect();
                cap = Some(Edit { delete_bytes: 0, insert: up, deleted: String::new() });
            }
        }
        // follow sentence boundaries
        match text {
            "." | "!" | "?" => { self.pending_end = true; self.at_start = Some(false); }
            " " => {
                if self.pending_end && self.caps_after { self.at_start = Some(true); }
                self.pending_end = false;
            }
            "\n" => { self.at_start = Some(self.caps_after); self.pending_end = false; }
            _ => {
                self.pending_end = false;
                // a sentence start survives spaces only; anything else ends it
                if self.at_start.is_some() { self.at_start = Some(false); }
            }
        }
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
        // follow the text (as shown: a capital we made counts as typed)
        let shown: String = cap.as_ref().map(|e| e.insert.clone()).unwrap_or_else(|| text.to_string());
        let text = shown.as_str();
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
        if edit.is_none() { edit = cap; }
        edit
    }

    /// Backspace. Right after a correction it reverts it (and the engine
    /// learns the original); otherwise None and the key goes out as usual.
    pub fn on_erase(&mut self, engine: &mut Engine) -> Option<Edit> {
        self.forget_start();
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

    /// Backspace: a capital we made stays as the owner wants it (lower case),
    /// and after any erase the sentence start is no longer known
    fn forget_start(&mut self) {
        self.at_start = if self.at_start.is_some() { Some(false) } else { None };
        self.pending_end = false;
    }

    /// Backspace with autocorrect off: just follow it
    pub fn on_erase_plain(&mut self) {
        self.forget_start();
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

    #[test]
    fn app_change_decision() {
        assert!(!app_changed_text(true, true, false, true, false), "same serial: nothing new");
        assert!(app_changed_text(false, true, true, false, false), "cause other is believed");
        assert!(app_changed_text(false, false, false, true, false), "our commit is in, the rest disagrees: the app edited");
        assert!(!app_changed_text(false, false, false, false, false), "our commit not in yet: stale report");
        assert!(!app_changed_text(false, false, false, true, true), "a lagging prefix of our token is stale");
        assert!(!app_changed_text(false, false, true, true, false), "agreeing text changes nothing");
    }

    #[test]
    fn field_cleared_by_the_app_is_noticed_at_the_next_letter() {
        // osk-autocorrect-stale-word (7T 2026-12-22, GTK3 trace): 'E' was
        // typed, the app cleared the field without telling us, then 't':
        // the next surrounding text is "t", not "Et"
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        let _ = type_str(&mut t, &e, "e");
        let _ = type_str(&mut t, &e, "t");
        assert_eq!(t.word(), "Et");
        assert!(!t.agrees_with("t"));
        assert!(!t.lags("t"));
        assert!(app_changed_text(false, false, t.agrees_with("t"), "t".ends_with("t"), t.lags("t")));
        t.adopt("t");
        let edits = type_str(&mut t, &e, "eh ");
        let last = edits.last().expect("a correction on Space");
        assert_eq!(last.insert, "the ");
        assert_eq!(last.deleted, "teh");
    }

    #[test]
    fn a_stale_report_is_not_adopted() {
        // Chromium: the report after 'free' still says 'fre'
        let e = engine();
        let mut t = Tracker::new();
        t.adopt("");
        let _ = type_str(&mut t, &e, "free");
        assert!(t.lags("fre"));
        assert!(!app_changed_text(false, false, t.agrees_with("fre"), "fre".ends_with("e"), t.lags("fre")));
    }

    #[test]
    fn without_the_reset_the_stale_prefix_spoils_the_word() {
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        let _ = type_str(&mut t, &e, "e");
        let _ = type_str(&mut t, &e, "teh");
        assert_eq!(t.word(), "Eteh");
    }

    fn engine() -> Engine {
        let lex = Lexicon::parse("the 100\nyou 90\nhello 50\nhelp 60\nkeyboard 10\n");
        Engine::new(lex, None, Personal::load(None))
    }

    fn type_str(t: &mut Tracker, e: &Engine, s: &str) -> Vec<Edit> {
        s.chars().filter_map(|c| t.on_text(&c.to_string(), e, true, None)).collect()
    }

    /// Types `s` key by key; returns what the app would show
    fn shown(t: &mut Tracker, e: &Engine, s: &str) -> String {
        let mut out = String::new();
        for c in s.chars() {
            let k = c.to_string();
            match t.on_text(&k, e, false, None) {
                Some(ed) => { assert_eq!(ed.delete_bytes, 0); out.push_str(&ed.insert) }
                None => out.push(c),
            }
        }
        out
    }

    #[test]
    fn sentence_starts() {
        assert_eq!(sentence_start("", true, true), Some(true));
        assert_eq!(sentence_start("", false, true), Some(false));
        assert_eq!(sentence_start("Hi. ", true, true), Some(true));
        assert_eq!(sentence_start("Hi. ", true, false), Some(false));
        assert_eq!(sentence_start("Hi!  ", true, true), Some(true));
        assert_eq!(sentence_start("Really? ", true, true), Some(true));
        assert_eq!(sentence_start("Hi.", true, true), Some(false));
        assert_eq!(sentence_start("Hi, ", true, true), Some(false));
        assert_eq!(sentence_start("Hi there", true, true), Some(false));
        assert_eq!(sentence_start("one\n", true, true), Some(true));
        assert_eq!(sentence_start("e.g. ", true, true), Some(true)); // known limit: abbreviations
    }

    #[test]
    fn capitalises_first_word_and_after_stops() {
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        assert_eq!(shown(&mut t, &e, "hello world. it is ok! sure? yes"), "Hello world. It is ok! Sure? Yes");
        // a comma or a second space does not start a sentence; extra spaces keep it
        assert_eq!(shown(&mut t, &e, ", and so.  ok"), ", and so.  Ok");
    }

    #[test]
    fn caps_toggles_are_independent() {
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, false);
        t.adopt("");
        assert_eq!(shown(&mut t, &e, "a b. c"), "A b. c");
        let mut t = Tracker::new();
        t.set_caps(false, true);
        t.adopt("");
        assert_eq!(shown(&mut t, &e, "a b. c"), "a b. C");
        let mut t = Tracker::new();
        t.set_caps(false, false);
        t.adopt("");
        assert_eq!(shown(&mut t, &e, "a b. c"), "a b. c");
    }

    #[test]
    fn backspace_keeps_the_lower_case() {
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        assert_eq!(shown(&mut t, &e, "h"), "H");
        t.on_erase_plain();
        assert_eq!(shown(&mut t, &e, "h"), "h"); // not capitalised again
        assert_eq!(shown(&mut t, &e, "i. x"), "i. X"); // the next sentence is
    }

    #[test]
    fn unknown_position_does_not_capitalise() {
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        // no surrounding text, nothing adopted (a blind field after focus)
        assert_eq!(shown(&mut t, &e, "abc"), "abc");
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
