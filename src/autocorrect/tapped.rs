/*! A word already in the text that the owner tapped: the strip offers what it
 * may have been meant to be, and a tap there replaces all of it.
 *
 * Only where text follows the cursor. At the end of the text the word is the
 * one being typed, and the tracker has it.
 */

use super::engine::{is_word_char, Context, Engine, Pick, Strip};

#[derive(Clone, Debug, PartialEq)]
pub struct Tapped {
    /// All the text the app told of, before and after the cursor
    left: String,
    right: String,
    /// How much of the word stands on either side of the cursor, in bytes
    pub before: usize,
    pub after: usize,
}

impl Tapped {
    pub fn new(left: &str, right: &str) -> Option<Tapped> {
        if right.is_empty() { return None; }
        let before = left.len() - left.trim_end_matches(is_word_char).len();
        let after = right.len() - right.trim_start_matches(is_word_char).len();
        let t = Tapped { left: left.into(), right: right.into(), before, after };
        // (a part of an address, a path or a number is no word)
        let alone = |c: Option<char>| c.map(|c| c.is_whitespace() || ".,!?;:()\"\u{201c}\u{201d}-".contains(c)).unwrap_or(true);
        let around = (left[..left.len() - before].chars().last(), right[after..].chars().next());
        let joined = |c: Option<char>, next: Option<char>| matches!(c, Some('.' | ':' | '-')) && next.map(|n| !n.is_whitespace()).unwrap_or(false);
        let mut rest = right[after..].chars();
        let (r0, r1) = (rest.next(), rest.next());
        let mut back = left[..left.len() - before].chars().rev();
        let (l0, l1) = (back.next(), back.next());
        let ok = t.word().chars().count() >= 2 && alone(around.0) && alone(around.1) && !joined(r0, r1) && !joined(l0, l1);
        if ok { Some(t) } else { None }
    }

    pub fn word(&self) -> String { format!("{}{}", &self.left[self.left.len() - self.before..], &self.right[..self.after]) }

    /// Is this still what the app shows?
    pub fn stands(&self, left: &str, right: &str) -> bool { self.left == left && self.right == right }

    pub fn strip(&self, engine: &Engine) -> Strip {
        let word = self.word();
        let text = &self.left[..self.left.len() - self.before];
        let ctx = Context { before: Some(text), prev: super::pairs::previous(text), ..Context::bare(&word) };
        let mut w = engine.instead_of(&word, &ctx).into_iter().map(Pick::Whole);
        let best = w.next();
        [w.next(), best, w.next()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_word_under_the_cursor() {
        let t = Tapped::new("ok so wie", "rd one").unwrap();
        assert_eq!((t.word().as_str(), t.before, t.after), ("wierd", 3, 2));
        assert_eq!(Tapped::new("ok so ", "wierd one").unwrap().after, 5, "right before it");
        assert_eq!(Tapped::new("ok so wierd", " one").unwrap().before, 5, "right after it");
        assert_eq!(Tapped::new("ok so wierd", ""), None, "still being typed");
        assert_eq!(Tapped::new("ok ", " so"), None, "between two spaces");
        assert_eq!(Tapped::new("so I", " am"), None, "a single letter");
        assert!(Tapped::new("so wie", "rd.").is_some());
        assert!(Tapped::new("do", "nt, ok").is_some());
    }

    #[test]
    fn not_in_an_address() {
        assert_eq!(Tapped::new("see exam", "ple.org now"), None);
        assert_eq!(Tapped::new("see example.or", "g now"), None);
        assert_eq!(Tapped::new("me@exam", "ple now"), None);
        assert_eq!(Tapped::new("/usr/lo", "cal/bin"), None);
    }

    #[test]
    fn only_while_the_text_is_the_same() {
        let t = Tapped::new("ok wie", "rd one").unwrap();
        assert!(t.stands("ok wie", "rd one"));
        assert!(!t.stands("ok wi", "erd one"), "the cursor moved");
        assert!(!t.stands("", ""), "another box");
    }

    #[test]
    fn offers_the_right_word_first() {
        let e = Engine::new(super::super::engine::Lexicon::parse("weird 200000\nwired 90000\nthe 9000000\n"), None, super::super::engine::Personal::load(None));
        let s = Tapped::new("ok so wie", "rd one").unwrap().strip(&e);
        assert_eq!(s[1], Some(Pick::Whole("weird".into())));
        assert_eq!(Tapped::new("Wie", "rd one").unwrap().strip(&e)[1], Some(Pick::Whole("Weird".into())));
        assert!(!s.iter().flatten().any(|p| *p == Pick::Whole("wierd".into())), "not the word itself");
    }
}
