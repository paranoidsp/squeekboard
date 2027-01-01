/*! Follows the word being typed and turns engine decisions into edits.
 *
 * Pure state: the caller (submission.rs) feeds key events and the
 * app's surrounding text, and applies the returned edits through
 * input-method-v2 (delete_surrounding_text + commit_string, one commit).
 */

use super::contractions;
use super::engine::{is_word_char, Context, Engine, Pick, Strip, Tap};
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
    /// Undoing it teaches the original word for good; otherwise it is only
    /// left alone until the next field (contractions, "i": Backspace may
    /// just have been meant for the space)
    learn: bool,
}

/// The word a swipe put in, until the next key
#[derive(Debug, Clone)]
struct Swiped {
    /// As inserted: the word and the space before it, if we added one
    inserted: String,
    /// What else the path could mean, best first
    others: Vec<String>,
}

fn first_upper(w: &str) -> String {
    let mut c = w.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// Separators that trigger autocorrect
fn is_trigger(text: &str) -> bool {
    matches!(text, " " | "." | "," | "!" | "?" | ";" | ":")
}

/// What the text before the cursor should read once the app has applied all
/// we sent, and how it read after each of the last few keys. Reports come
/// late: Chromium 159 by one commit always, by two or more when typing runs
/// at 8-10 keys a second. A report is either one of these states (just late)
/// or the app changed its text.
#[derive(Default)]
struct Sent {
    text: String,
    states: std::collections::VecDeque<String>,
    /// The newest of `states` a report has shown. Reports come in order: one
    /// that fits only an older state is news (the app went back to it, or
    /// emptied the field)
    seen: usize,
    /// What stands before `text` is not known
    open: bool,
    /// `text` is only the end of what we sent
    cut: bool,
}

/// Keys a report can be late by, and letters worth remembering
const SENT_STATES: usize = 12;
const SENT_CHARS: usize = 64;

impl Sent {
    fn restart(&mut self, text: Option<&str>) {
        self.states.clear();
        self.seen = 0;
        self.open = text.is_none();
        self.cut = false;
        self.text = text.unwrap_or("").to_string();
        if text.is_some() { self.remember(); }
    }

    fn remember(&mut self) {
        let n = self.text.chars().count();
        if n > SENT_CHARS { self.cut = true; self.text = self.text.chars().skip(n - SENT_CHARS).collect(); }
        if self.states.len() == SENT_STATES { self.states.pop_front(); self.seen = self.seen.saturating_sub(1); }
        self.states.push_back(self.text.clone());
    }

    fn replace(&mut self, deleted: &str, insert: &str) {
        match self.text.strip_suffix(deleted) {
            Some(rest) => self.text = format!("{}{}", rest, insert),
            None => { self.restart(None); self.text = insert.to_string(); },
        }
        self.remember();
    }

    fn erase(&mut self) {
        // (an empty text says nothing about what BackSpace took)
        if self.text.pop().is_none() { self.restart(None); } else { self.remember(); }
    }

    fn shows(&self, report: &str, state: &str) -> bool { shows(self.open || self.cut, report, state) }

    /// The report is how the text read a few keys ago: the first state it fits
    fn late(&self, report: &str) -> Option<usize> {
        (self.seen..self.states.len()).find(|i| self.shows(report, &self.states[*i]))
    }

    /// The report plus the keys it does not show yet: finds the place in
    /// what we sent where the report stops. None when that is not clear.
    fn complete(&self, report: &str) -> Option<String> {
        let sent: Vec<char> = self.text.chars().collect();
        let rep: Vec<char> = report.chars().rev().take(SENT_CHARS).collect();
        let token = split_tail(report).1.chars().count();
        let same = |a: &char, b: &char| a == b || a.to_lowercase().eq(b.to_lowercase());
        let (mut best, mut at, mut tie) = (0, 0, false);
        for m in 1..=sent.len() {
            let n = sent[..m].iter().rev().zip(rep.iter()).take_while(|(a, b)| same(a, b)).count();
            if n == 0 || (n < token && !(self.open && n == m)) { continue; }
            if n > best { best = n; at = m; tie = false; } else if n == best { tie = true; }
        }
        if best == 0 {
            // everything we know of came after this report
            if !self.open || sent.is_empty() { return None; }
            at = 0;
        } else if tie { return None; }
        Some(report.chars().chain(sent[at..].iter().copied()).collect())
    }
}

/// `state` is what the report shows. The report may be only the current line
/// (GTK3), and we may know only the end of the text (`partly`).
fn shows(partly: bool, report: &str, state: &str) -> bool {
    let line = |t: &str| t.rsplit('\n').next().unwrap_or("").to_string();
    let (r, s) = (line(report), line(state));
    if r == s { return true; }
    // (with a line break in it we know the whole line: only that one fits)
    partly && !state.contains('\n') && !r.is_empty() && !s.is_empty() && split_tail(&r) == split_tail(&s) && (r.ends_with(&s) || s.ends_with(&r))
}

/// The text an edit was made for: everything we sent before it. A report that
/// only ends with the same word may be an old one: "ok i" while the app has
/// "ok i think i" became "ok i think iI" in Chromium, which deletes from the
/// text it last reported (2026-12-23).
#[derive(Debug, Clone, PartialEq)]
pub struct Expected {
    text: String,
    partly: bool,
    /// The edit replaces the end of a word, not all of it
    pub letter: bool,
}

impl Expected {
    pub fn shown_in(&self, report: &str) -> bool { shows(self.partly, report, &self.text) }
}

/// What is known about a report besides its text
#[derive(Default, Clone, Copy)]
pub struct How {
    /// The app says the change was not ours
    pub other: bool,
    /// It has reported more than once since our last text went out. One
    /// report may be the answer to that text, and Chromium answers with what
    /// stood there before.
    pub settled: bool,
    /// No key for REST_MS
    pub rested: bool,
    /// No key for LONG_REST_MS: one report is enough, unless it is empty
    pub long_rested: bool,
}

/// Does `text` end with `deleted`, and is that a whole word there? Replacing
/// the end of a longer word is never meant ("act" + "ive" -> "actI've").
pub fn whole_word_before(text: &str, deleted: &str) -> bool {
    text.strip_suffix(deleted).map(|rest| !deleted.starts_with(char::is_alphabetic) || !rest.ends_with(char::is_alphabetic)).unwrap_or(false)
}

/// Longer than any report takes, shorter than reaching for another place
const REST_MS: u32 = 300;
const LONG_REST_MS: u32 = 1000;

/// Sentences, but in a place where commands and addresses are typed too. A word
/// is judged only once its Space is there, and only if it is nothing but a word
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Careful {
    /// The prompt of an agent in a terminal, which tells nothing of its text:
    /// only letters we sent one after the other since the last doubt are ever
    /// taken back
    Agent,
    /// The address bar of a browser: with a Space in it, it is a search
    Address,
}

/// How the line in an agent's prompt begins
#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Head {
    /// Nothing typed yet
    Empty,
    /// Ordinary text
    Text,
    /// "/", "!" or "#": not for sentences
    Command,
    /// It came from the history: may be a command
    #[default]
    Unknown,
}

/// The keys of an agent's prompt that say something about its line
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LineKey {
    Enter,
    /// Ctrl+C: the line is empty
    Clears,
    /// Ctrl+U and the like, a long BackSpace, Esc: it may be
    MayClear,
    /// Up, Down, Ctrl+R: another line may stand there
    History,
    /// The cursor may be anywhere now
    Moves,
}

/// How many agents' lines are remembered
const LINES: usize = 8;

/// Marks that may end a word in a sentence, before the Space
fn closes_word(c: char) -> bool { ".,!?;:)\"\u{201d}\u{2019}\u{2026}".contains(c) }

/// Host names without a dot
const HOSTS: &[&str] = &["localhost"];

fn first_lower(w: &str) -> String {
    let mut c = w.chars();
    c.next().map(|f| f.to_lowercase().chain(c).collect()).unwrap_or_default()
}

#[derive(Default)]
pub struct Tracker {
    /// Set before each key: is this such a place?
    pub careful: Option<Careful>,
    head: Head,
    /// The line may have been emptied without our knowing: the next sign says
    /// what it is
    may_be_empty: bool,
    /// What we follow may be the rest of a longer word (an agent's prompt)
    loose: bool,
    /// Is the first letter of this line a capital? Not after a command: that
    /// may have opened a menu, where letters are keys
    line_capital: bool,
    /// The capital of the word being typed is ours
    our_capital: bool,
    /// The agent whose line this is, and how the others' lines began
    who: Option<crate::front::Who>,
    lines: Vec<(crate::front::Who, Head, bool)>,
    sent: Sent,
    /// The word before the cursor, as far as we know
    word: String,
    /// The token (since the last whitespace) holding it
    token: String,
    last: Option<LastCorrection>,
    /// Time (ms) of the last key we saw, for fields without surrounding text
    last_key_ms: Option<u32>,
    last_sent_ms: Option<u32>,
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
    /// The text of our last commit, to complete a report one commit behind
    last_commit: Option<String>,
    /// Lower case originals whose correction was undone in this field
    declined: Vec<String>,
    /// Letters typed one after the other since the last separator, all as
    /// plain keys that we did not capitalise; None after a BackSpace (the
    /// owner may have taken a capital back)
    run: Option<String>,
    /// Where the next letter was hit; where each letter of `word` was
    tap: Option<Tap>,
    taps: Vec<Option<Tap>>,
    /// `word` starts with a capital that we did not make
    own_capital: bool,
    at_start_was: Option<bool>,
    /// The Enter key was pressed and no word since has had its turn
    entered: bool,
    /// The word we put in with a space of our own after it (a tap on the
    /// strip), while that space is still the last thing in the text. The
    /// owner's own Space is then swallowed, a stop takes our space's place.
    auto_space: Option<String>,
    /// The last word we corrected, and how often BackSpace came since: typed
    /// again after erasing our word, it is what the owner wants
    corrected: Option<(String, u32)>,
    learned: Vec<String>,
    swiped: Option<Swiped>,
    /// The last finished word and the one before it, until the owner has gone
    /// on to the next: then it stays, and is learned from (`written`)
    last_word: Option<(Option<String>, String)>,
    written: Vec<(Option<String>, String)>,
    /// How they were tapped
    last_touch: Option<Touch>,
    touches: Vec<Touch>,
    /// The word being typed has keys from a private field in it
    private: bool,
    /// ... or the word before it had
    after_private: bool,
    /// Setting: offer the next word
    pub next_words: bool,
    /// Offer the picture for a word that has one
    pub emoji: bool,
    /// The owner's short forms give way to what they stand for
    pub short_forms: bool,
    /// The key just typed made one do so
    expanded: bool,
    /// Setting: two spaces after a word make a full stop
    pub two_spaces_stop: bool,
    /// When the last space was typed, if nothing came after it
    space_ms: Option<u32>,
    /// A letter of this word was taken back
    retyped: bool,
}

/// Two spaces further apart than this are two spaces
const TWO_SPACES_MS: u32 = 1100;

/// Marks written right after a word
fn closes(text: &str) -> bool { matches!(text, "." | "," | "!" | "?" | ";" | ":" | ")" | "]" | "}" | "%" | "\u{2019}" | "\u{201d}" | "\u{2026}") }

/// A word that was left standing, the letters hit for it, and where
#[derive(Clone, Debug)]
pub struct Touch { pub typed: String, pub meant: String, pub taps: Vec<Option<Tap>> }

/// "i.e." "e.g." "a.m." "etc.": a stop that rarely ends a sentence. A missing
/// capital is easier to live with than a wrong one ("i.e. This").
pub fn is_abbreviation(token: &str) -> bool {
    let t = match token.trim_start_matches(['(', '"', '\'', '[']).strip_suffix('.') { Some(t) => t, None => return false };
    if ["etc", "vs", "ie", "eg", "approx", "incl"].contains(&t.to_lowercase().as_str()) { return true; }
    t.contains('.') && t.split('.').all(|p| p.chars().count() == 1 && p.chars().all(char::is_alphabetic))
}

/// A field that holds nothing but this many letters of ours at most still
/// gets its first letter capitalised (late_capital)
const LATE_CAPITAL_MAX: usize = 4;

/// Where the text before the cursor leaves the next letter: Some(true) at
/// the field start (`first`) or after a sentence end or newline (`after`).
pub fn sentence_start(before: &str, first: bool, after: bool) -> Option<bool> {
    if before.is_empty() { return Some(first); }
    if before.ends_with('\n') { return Some(after); }
    let trimmed = before.trim_end_matches([' ', '\t']);
    if trimmed.len() == before.len() { return Some(false); }   // inside a word or after a mark
    if trimmed.is_empty() { return Some(first); }
    if trimmed.ends_with('\n') { return Some(after); }
    let last = trimmed.rsplit(char::is_whitespace).next().unwrap_or("");
    Some(after && trimmed.ends_with(['.', '!', '?']) && !is_abbreviation(last))
}

/// In a field that sends no surrounding text a tap can move the cursor
/// unseen. A pause this long between keys makes the tracked word suspect:
/// forget it rather than delete text elsewhere with BackSpace.
pub const BLIND_IDLE_MS: u32 = 2500;

impl Tracker {
    pub fn new() -> Tracker { Tracker { run: Some(String::new()), ..Tracker::default() } }

    /// The app reported its text, and it is news since our last commit.
    /// `other`: the app says the change was not ours (a moved cursor): believe
    /// it. GTK3 and Chromium do not say so when a page or app clears its field
    /// after sending (7T traces 2026-12-22: 'E', cleared, 'hi' was followed as
    /// "Ehi"); there the text gives it away: it is no state the field should
    /// have been in. It may still lack our latest keys, which `complete` adds.
    /// True if the app's text replaced what we followed.
    pub fn follow(&mut self, report: &str, how: How) -> bool {
        let newest = self.sent.states.len().saturating_sub(1);
        // just what we expect is no news, whoever changed it (Qt6 says `other`
        // of our own edits): the space we brought stays ours
        if how.other && !self.sent.open && self.sent.states.back().map(|s| self.sent.shows(report, s)).unwrap_or(false) && self.agrees_with(report) {
            self.sent.seen = newest;
            return false;
        }
        // (Chromium says so of our BackSpace key, with the text from before it)
        let erased = newest > 0 && self.sent.states[newest].len() < self.sent.states[newest - 1].len();
        if how.other && (how.rested || !erased || self.sent.late(report) != Some(newest - 1)) { return self.take(report); }
        if let Some(i) = self.sent.late(report) {
            // at rest only our last key can be missing (Chromium)
            if !how.rested || i + 1 >= newest {
                self.sent.seen = i;
                // our own account of the newest text was off
                if i == newest && !self.sent.open && !self.agrees_with(report) { return self.take(report); }
                return false;
            }
        } else if self.agrees_with(report) && !(how.rested && how.settled) { return false; }
        if report.is_empty() {
            // emptied by the app. Unless settled, what we typed since is on its
            // way: likely the last key only; the next reports complete it if
            // it was more
            if how.settled { return self.take(report); }
            let last = self.sent.text.chars().last().filter(|c| !c.is_whitespace()).map(String::from).unwrap_or_default();
            self.take(&last);
            self.sent.open = true;
            return true;
        }
        let at_rest = how.long_rested || (how.rested && how.settled);
        match self.sent.complete(report) {
            // The start of what we sent, and the rest is not on its way any
            // more: the owner went back in the text (a tap, BackSpace held down)
            Some(text) if at_rest && split_tail(&text) == split_tail(&self.sent.text) && text != report => self.take(report),
            // (a field that shows what is typed in capitals is no news)
            Some(text) if split_tail(&text).1.to_lowercase() != self.token.to_lowercase() => self.take(&text),
            None if at_rest => self.take(report),
            _ => false,
        }
    }

    /// The app's text, for good: what we could undo or join was elsewhere
    fn take(&mut self, text: &str) -> bool {
        self.last = None;
        self.auto_space = None;
        self.adopt(text);
        true
    }

    /// The space after a picked word is no longer ours to take back
    /// A key in a private field: never learned from, not even when the field
    /// turns into an ordinary one ("show password")
    pub fn private_key(&mut self) {
        self.auto_space = None;
        self.swiped = None;
        self.last_word = None;
        self.written.clear();
        self.touches.clear();
        self.private = true;
    }

    /// A key in a terminal: nothing is learned there either, but Backspace
    /// still takes a swiped word back
    pub fn terminal_key(&mut self) {
        let swiped = self.swiped.take();
        self.private_key();
        self.swiped = swiped;
    }

    /// A line that is no sentence, or may be none: every key is meant
    pub fn hands_off(&self) -> bool { self.careful == Some(Careful::Agent) && matches!(self.head, Head::Command | Head::Unknown) }

    /// Which agent reads the keys from here on. One not seen before has an
    /// empty prompt; one we come back to has its line as it was.
    pub fn at_agent(&mut self, who: Option<crate::front::Who>) {
        if who == self.who { return; }
        if let Some(w) = self.who { self.lines.push((w, self.head, self.line_capital)); if self.lines.len() > LINES { self.lines.remove(0); } }
        self.who = who;
        let known = who.and_then(|w| self.lines.iter().position(|l| l.0 == w)).map(|i| self.lines.remove(i));
        let (head, capital) = known.map(|l| (l.1, l.2)).unwrap_or((Head::Empty, true));
        self.head = head;
        self.line_capital = capital;
        self.may_be_empty = false;
        self.declined.clear();
        self.corrected = None;
        self.reset();
    }

    /// A key of an agent's prompt that is no letter
    pub fn line_key(&mut self, key: LineKey) {
        if self.careful != Some(Careful::Agent) { return; }
        match key {
            // (a backslash before it: the message goes on in a new line)
            LineKey::Enter if self.token.ends_with('\\') => {
                self.reset();
                self.loose = false;
                self.at_start = Some(self.caps_after && !self.hands_off());
            },
            LineKey::Enter | LineKey::Clears => {
                self.line_capital = self.head != Head::Command;
                self.head = Head::Empty;
                self.may_be_empty = false;
                self.reset();
            },
            LineKey::MayClear => { self.may_be_empty |= self.head != Head::Empty; self.reset(); },
            LineKey::History => { self.head = Head::Unknown; self.may_be_empty = false; self.reset(); },
            LineKey::Moves => self.reset(),
        }
    }

    /// Voice typing or a paste wrote into the prompt. `text`: if we know it
    pub fn outside_text(&mut self, text: Option<&str>) {
        if self.careful == Some(Careful::Agent) { self.note_head(text.and_then(|t| t.chars().next()).unwrap_or('a')); }
        self.reset();
    }

    /// The first sign of a line says what it is
    fn note_head(&mut self, first: char) {
        if self.careful != Some(Careful::Agent) { return; }
        let maybe = std::mem::take(&mut self.may_be_empty);
        if self.head != Head::Empty && !maybe { return; }
        if matches!(first, '/' | '!' | '#') { self.head = Head::Command; }
        else if self.head == Head::Empty { self.head = Head::Text; }
    }

    /// ... and again after a BackSpace, while we know all of the line
    fn see_head(&mut self) {
        if self.careful != Some(Careful::Agent) || self.sent.open || self.sent.cut { return; }
        self.head = Head::Empty;
        if let Some(c) = self.sent.text.chars().next() { self.note_head(c); }
    }

    /// An agent's prompt after a pause. Nobody tells whether the cursor was
    /// moved, so what stands there is not taken back any more; a new word
    /// begins as it would have.
    fn pause(&mut self) {
        if self.sent.text.is_empty() { self.last = None; return; }
        let (between, start) = (!self.loose && self.token.is_empty(), self.at_start);
        self.reset();
        if between { self.loose = false; self.at_start = start; }
    }

    /// The letters we sent one after the other, up to the cursor
    pub fn sent_text(&self) -> &str { &self.sent.text }

    /// Something of ours went out: a key, a tap on the strip, an edit that waited
    pub fn note_sent(&mut self, now_ms: u32) { self.last_sent_ms = Some(now_ms); }

    /// No key for a while: nothing but a last key (Chromium) is on its way
    pub fn rested(&self, now_ms: u32) -> bool { self.idle(now_ms, REST_MS) }

    /// So long that every report is in, even from a busy phone
    pub fn long_rested(&self, now_ms: u32) -> bool { self.idle(now_ms, LONG_REST_MS) }

    fn idle(&self, now_ms: u32, ms: u32) -> bool { self.last_sent_ms.map(|t| now_ms.wrapping_sub(t) as i32 > ms as i32).unwrap_or(true) }

    /// The app's text cannot be what we followed, however late it is: an edit
    /// made for our idea of the word would hit other letters
    pub fn contradicts(&self, report: &str) -> bool {
        !self.agrees_with(report) && self.sent.late(report).is_none()
            && self.sent.complete(report).map(|t| !self.agrees_with(&t)).unwrap_or(true)
    }

    /// Does `text` end with a word the owner gave a capital (a name)? At the
    /// start of a sentence the capital may be ours.
    fn capital_in(&self, text: &str) -> bool {
        let (w, t) = split_tail(text);
        w.chars().next().map(char::is_uppercase).unwrap_or(false)
            && sentence_start(&text[..text.len() - t.len()], self.caps_first, self.caps_after) != Some(true)
    }

    /// The text before the cursor: the app's last report and the keys it does
    /// not show yet. None when that is not clear.
    pub fn text_now(&self, report: &str) -> Option<String> {
        if self.sent.text.is_empty() { return Some(report.to_string()); }
        // (Qt 6 does not tell of a word that took another's place: its report is
        // then all of the text as it was before that, and the key that did it)
        let n = self.sent.states.len();
        let earlier = || n > 1 && !self.sent.open && !self.sent.cut && report.strip_prefix(self.sent.states[n - 2].as_str()).map(|k| k.chars().count() <= 1).unwrap_or(false);
        self.sent.complete(report).or_else(|| if earlier() { Some(self.sent.text.clone()) } else { None })
    }

    /// The text before the edit just made, as we know it
    pub fn expected(&self) -> Option<Expected> {
        let n = self.sent.states.len();
        if n < 2 { None } else { Some(Expected { text: self.sent.states[n - 2].clone(), partly: self.sent.open || self.sent.cut, letter: false }) }
    }

    /// Is there a correction to take back?
    pub fn can_undo(&self) -> bool { self.last.is_some() }

    /// The word before the cursor as the text we sent has it
    fn resync(&mut self) {
        if self.sent.open { return; }
        let (w, t) = split_tail(&self.sent.text);
        if w != self.word { self.own_capital = self.capital_in(&self.sent.text); self.word = w.to_string(); self.taps.clear(); }
        if t != self.token { self.token = t.to_string(); }
    }

    pub fn word(&self) -> &str { &self.word }

    /// Call before each key. `surrounding_known`: the app reports the text
    /// before the cursor (so adopt() sees cursor moves). Without it, a long
    /// pause since the last key drops the word and any pending undo, since a
    /// tap may have moved the cursor.
    pub fn on_key_time(&mut self, now_ms: u32, surrounding_known: bool) {
        if !surrounding_known {
            if let Some(prev) = self.last_key_ms {
                if now_ms.wrapping_sub(prev) > BLIND_IDLE_MS {
                    if self.careful == Some(Careful::Agent) { self.pause(); } else { self.reset(); }
                }
            }
        }
        self.last_key_ms = Some(now_ms);
        self.last_sent_ms = Some(now_ms);
    }

    pub fn set_caps(&mut self, first: bool, after: bool) {
        self.caps_first = first;
        self.caps_after = after;
    }

    /// Another field: forget what was declined in the last one too
    pub fn new_field(&mut self) {
        self.retyped = false;
        self.reset();
        self.corrected = None;
        self.declined.clear();
        self.last_commit = None;
    }

    /// Where on its key the letter about to be typed was hit
    pub fn note_tap(&mut self, tap: Option<Tap>) { self.tap = tap; }

    /// The word's taps, if we saw all of it being typed
    fn word_taps(&self) -> &[Option<Tap>] { if self.taps.len() == self.word.chars().count() { &self.taps } else { &[] } }

    /// Words to remember for good
    pub fn take_learned(&mut self) -> Vec<String> { std::mem::take(&mut self.learned) }

    fn note_erase(&mut self) { if let Some(c) = &mut self.corrected { c.1 += 1; } }

    pub fn note_commit(&mut self, text: Option<&str>) {
        self.last_commit = text.map(String::from);
    }

    /// An "I" taken back with BackSpace stays "i", and so does the next one
    /// right after it. With another word in between it is over: one BackSpace
    /// too many must not leave every "i" small in a chat's box
    fn forgive_i(&mut self) {
        if !contractions::is_first_person(&self.word.to_lowercase()) { self.declined.retain(|d| !contractions::is_first_person(d)); }
    }

    fn is_declined(&self, text: &str) -> bool {
        !self.declined.is_empty() && self.declined.contains(&text.to_lowercase())
    }

    /// An "i" that stands alone so far, or "i." after a word, and what it is
    /// if nothing is added to it
    pub fn lone_i(&self, engine: &Engine, text: &str) -> Option<String> {
        if self.is_declined("i") || self.is_declined("i.") || self.swiped.is_some() { return None; }
        match self.token.as_str() {
            "i" => engine.first_person("i", &Context::bare("i")),
            "i." => self.lone_i_with_stop(engine, text),
            _ => None,
        }
    }

    /// The same at Enter in an agent's prompt: what goes, and what comes
    pub fn lone_i_in_prompt(&self, engine: &Engine) -> Option<(String, String)> {
        if self.loose || self.hands_off() || self.token != "i" { return None; }
        self.lone_i(engine, self.sent_text()).map(|n| (self.token.clone(), n))
    }

    /// "i." at the end of `text`, after a word: a list begins with it otherwise
    pub fn lone_i_with_stop(&self, engine: &Engine, text: &str) -> Option<String> {
        if self.is_declined("i") || self.is_declined("i.") { return None; }
        engine.first_person("i", &Context::bare("i"))?;
        contractions::with_next_word(text).filter(|(old, _)| old == "i.").map(|(_, new)| new)
    }

    /// Space after the word that shows what the ambiguous one before it was
    /// ("its a" -> "it's a"). This edits a word finished earlier, so it needs
    /// the app's own text to end with both words: no text, no change.
    fn earlier_word_edit(&self, engine: &Engine, autocorrect: bool, surrounding: Option<&str>) -> Option<(String, String)> {
        let wanted = if self.token == "i." { engine.fix_i } else { autocorrect && engine.fix_contractions };
        if !wanted { return None; }
        let report = surrounding?;
        // (is the word before a whole one?)
        if self.careful == Some(Careful::Agent) && (self.loose || (self.sent.open && !self.sent.text.trim_start().trim_end_matches(' ').rsplit(' ').nth(2).is_some())) { return None; }
        let text = if self.agrees_with(report) {
            report.to_string()
        } else {
            // Chromium, one commit behind. "se" + "e" ends
            // with our commit already, yet the word we follow is "see"
            let c = self.last_commit.as_deref().filter(|c| c.chars().count() == 1)?;
            Some(format!("{}{}", report, c)).filter(|t| self.agrees_with(t))?
        };
        contractions::with_next_word(&text).filter(|(old, new)| !self.is_declined(old) && !engine.own.hides(new))
    }

    /// The short form before the cursor, and what it stands for
    pub fn short_form(&self, engine: &Engine) -> Option<(String, String)> {
        if self.swiped.is_some() { return None; }
        engine.own.expand(&self.token).filter(|(typed, _)| !self.is_declined(typed))
    }

    /// The whole text before the cursor is a few letters we have just typed,
    /// and they began in lower case: the field was emptied without a word to
    /// us (a chat app after Send; GTK3 and Chromium report it only with a
    /// later commit), so its first word started in lower case. The edit
    /// replaces them and brings `next` along.
    fn late_capital(&mut self, next: &str, before: Option<&str>) -> Option<Edit> {
        // (GTK3's text view reports only the current line, hence caps_after too)
        if !self.caps_first || !self.caps_after || next.chars().count() != 1 { return None; }
        let run = self.run.as_deref()?;
        // After Enter the new line shows in the report. What we typed on it
        // is the run, not the word, which may still hold the word before Enter.
        if self.entered {
            let line = before.and_then(|b| b.rsplit_once('\n')).map(|(_, line)| line);
            if let Some(line) = line {
                let n = run.chars().count();
                if n == 0 || n > LATE_CAPITAL_MAX || !run.starts_with(line) || !run.chars().next().map(char::is_lowercase).unwrap_or(false) { return None; }
                let up: String = run.chars().next().unwrap().to_uppercase().chain(run.chars().skip(1)).collect();
                return Some(Edit { delete_bytes: run.len() as u32, insert: format!("{}{}", up, next), deleted: run.to_string() });
            }
        }
        let word = self.word.clone();
        let n = word.chars().count();
        if n == 0 || n > LATE_CAPITAL_MAX || self.token != word || !run.ends_with(word.as_str()) { return None; }
        let before = before?;
        // the report, or (Chromium, one commit behind) the report and our last letter
        // or it is a few letters behind: the field held only the start of our word
        let whole = (!before.is_empty() && word.starts_with(before)) || self.last_commit.as_deref()
            .map(|c| c.chars().count() == 1 && format!("{}{}", before, c) == word).unwrap_or(false);
        if !whole || !word.chars().next().map(char::is_lowercase).unwrap_or(false) { return None; }
        let up: String = word.chars().next().unwrap().to_uppercase().chain(word.chars().skip(1)).collect();
        Some(Edit { delete_bytes: word.len() as u32, insert: format!("{}{}", up, next), deleted: word })
    }

    /// A swiped word: `words` best first. It gets a space before it when it
    /// follows a word or a stop, and a capital at a sentence start or with
    /// shift. Backspace right after takes the whole word away.
    /// `engine`: a tapped "i" or "im" before it becomes "I" or "I'm", as with
    /// the Space that the swipe stands for. With it: is autocorrect on?
    pub fn swipe(&mut self, words: &[String], shifted: bool, engine: Option<(&Engine, bool)>, surrounding_before: Option<&str>) -> Option<Edit> {
        let best = words.first()?;
        let space = self.token.chars().last().map(|c| c.is_alphanumeric() || ".,!?;:)'\"%".contains(c)).unwrap_or(false);
        let starts = self.at_start == Some(true)
            || (space && self.pending_end && self.caps_after && !is_abbreviation(&self.token));
        let case = |w: &String| if starts || shifted { first_upper(w) } else { w.clone() };
        let word = case(best);
        let inserted = format!("{}{}", if space { " " } else { "" }, word);
        let before = engine.filter(|_| space).and_then(|(e, autocorrect)| self.first_person_before_swipe(e, autocorrect, surrounding_before));
        self.note_head('a');
        if space { self.token.clear(); self.loose = false; }
        self.our_capital = starts && !shifted && self.token.is_empty();
        self.token.push_str(&word);
        self.word = word;
        self.forgive_i();
        self.last = None;
        self.pending_end = false;
        self.at_start = Some(false);
        self.run = Some(String::new());
        self.auto_space = None;
        self.taps.clear();
        let edit = match before {
            Some((old, new)) => Edit { delete_bytes: old.len() as u32, insert: format!("{}{}", new, inserted), deleted: old },
            None => Edit { delete_bytes: 0, insert: inserted.clone(), deleted: String::new() },
        };
        self.sent.replace(&edit.deleted, &edit.insert);
        self.swiped = Some(Swiped { inserted: inserted.clone(), others: words[1..].iter().take(2).map(case).collect() });
        Some(edit)
    }

    /// A tapped "i", "im", "ill" (with its stop, if it has one) that a swipe
    /// leaves behind, and what it should read
    fn first_person_before_swipe(&self, engine: &Engine, autocorrect: bool, surrounding_before: Option<&str>) -> Option<(String, String)> {
        if self.swiped.is_some() { return None; }
        let word = self.token.trim_end_matches(['.', ',', '!', '?']);
        if word.is_empty() || !word.chars().all(is_word_char) || self.is_declined(word) { return None; }
        let before = self.before(surrounding_before);
        let ctx = Context { before, prev: self.previous(), ..Context::bare(word) };
        let new = engine.first_person(word, &ctx).or_else(|| if autocorrect { engine.correction(word, &ctx) } else { None })?;
        if new != "I" && !new.starts_with("I'") { return None; }
        let stop = &self.token[word.len()..];
        Some((self.token.clone(), format!("{}{}", new, stop)))
    }

    pub fn reset(&mut self) {
        self.our_capital = false;
        let empty = self.careful == Some(Careful::Agent) && self.head == Head::Empty;
        self.sent.restart(if empty { Some("") } else { None });
        self.auto_space = None;
        self.swiped = None;
        self.space_ms = None;
        self.last_word = None;
        self.run = Some(String::new());
        self.at_start = if empty { Some(self.caps_first && self.line_capital) } else { None };
        self.loose = self.careful == Some(Careful::Agent) && !empty;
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

    /// Takes the app's text before the cursor as the truth
    /// (cursor moved, text changed by the app, field focused).
    pub fn adopt(&mut self, before_cursor: &str) {
        self.sent.restart(Some(before_cursor));
        if self.auto_space.as_deref().map(|w| !before_cursor.ends_with(&format!("{} ", w))).unwrap_or(false) { self.auto_space = None; }
        self.at_start = sentence_start(before_cursor, self.caps_first, self.caps_after);
        // (the next Space begins a sentence after "word.", whoever wrote it)
        self.pending_end = before_cursor.ends_with(['.', '!', '?']);
        let (w, t) = split_tail(before_cursor);
        if w != self.word || t != self.token {
            self.own_capital = self.capital_in(before_cursor);
            self.swiped = None;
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

    /// The word before the token, from what we know of the text ourselves: the
    /// app's report may be a key behind
    fn previous(&self) -> Option<String> {
        let before = self.sent.text.strip_suffix(self.token.as_str())?;
        if self.sent.open && !before.contains(is_word_char) { return None; }
        super::pairs::previous(before)
    }

    /// What the last swipe put in, with its space
    pub fn swiped_text(&self) -> Option<String> { self.swiped.as_ref().map(|s| s.inserted.clone()) }

    /// The word a swiped one comes after: it starts a new word
    pub fn previous_for_swipe(&self) -> Option<String> {
        if self.sent.open && !self.sent.text.contains(is_word_char) { return None; }
        super::pairs::previous(&self.sent.text)
    }

    /// The word a letter would go on with, and the one before it, to tell which
    /// key a tap was meant for. None in an address or the like, and in a word
    /// with a letter taken back: there the owner means what the taps say.
    pub fn going_on(&self) -> Option<(&str, Option<String>)> {
        if self.retyped || self.token != self.word { return None; }
        Some((&self.word, self.previous()))
    }

    /// The app is about to get `text`. Returns an edit to send instead.
    pub fn on_text(&mut self, text: &str, engine: &Engine, autocorrect: bool, surrounding_before: Option<&str>) -> Option<Edit> {
        if !text.chars().all(is_word_char) { self.retyped = false; }
        if let Some(c) = text.chars().next() { self.note_head(c); }
        let ends = !text.chars().all(is_word_char) && !self.word.is_empty() && self.token == self.word && !self.loose;
        let (typed, prev) = if ends { (self.word.clone(), self.previous()) } else { Default::default() };
        let (hit, taps) = if ends { (typed.clone(), self.word_taps().to_vec()) } else { Default::default() };
        let edit = match self.full_stop(text) {
            Some(e) => Some(e),
            None => self.text_key(text, engine, autocorrect, surrounding_before),
        };
        self.space_ms = self.last_key_ms.filter(|_| text == " " && edit.as_ref().map(|e| e.deleted != " ").unwrap_or(true));
        match &edit {
            Some(e) => self.sent.replace(&e.deleted, &e.insert),
            None => self.sent.replace("", text),
        }
        self.resync();
        let short = std::mem::take(&mut self.expanded);
        if ends {
            let word = match &edit {
                // (what a short form stands for is not learned)
                _ if short => String::new(),
                // ("its a" made "it's a": the word before was another one)
                Some(e) if e.deleted == typed => e.insert.trim_end_matches(|c: char| !is_word_char(c)).to_string(),
                Some(_) => String::new(),
                None => typed,
            };
            let meant = word.clone();
            self.finished(prev, word);
            if self.last_word.is_some() && !taps.is_empty() { self.last_touch = Some(Touch { typed: hit, meant, taps }); }
        }
        edit
    }

    fn finished(&mut self, prev: Option<String>, word: String) {
        let touch = self.last_touch.take();
        if let Some(w) = self.last_word.take() { self.written.push(w); self.touches.extend(touch); }
        let after = std::mem::replace(&mut self.after_private, self.private);
        if std::mem::take(&mut self.private) { return; }
        let prev = if after { None } else { prev };
        if !word.is_empty() && !word.contains(' ') { self.last_word = Some((prev, word)); }
    }

    /// Words the owner has written and left standing: (the one before, the word)
    pub fn take_written(&mut self) -> Vec<(Option<String>, String)> { std::mem::take(&mut self.written) }

    /// ... and how they were tapped
    pub fn take_touches(&mut self) -> Vec<Touch> { std::mem::take(&mut self.touches) }

    /// The second of two quick spaces after a word turns both into ". ".
    /// Backspace right after gives the two spaces back, for this field.
    fn full_stop(&mut self, text: &str) -> Option<Edit> {
        if text != " " || !self.two_spaces_stop || self.is_declined(" ") { return None; }
        if self.last_key_ms?.wrapping_sub(self.space_ms?) > TWO_SPACES_MS { return None; }
        let before = self.sent.text.strip_suffix(' ')?.chars().last()?;
        if !before.is_alphanumeric() && !")]\"'\u{2019}\u{201d}%".contains(before) { return None; }
        self.auto_space = None;
        self.swiped = None;
        self.tap = None;
        self.corrected = None;
        self.word.clear();
        self.token.clear();
        self.pending_end = false;
        self.at_start = Some(self.caps_after);
        self.run = Some(String::new());
        self.last = Some(LastCorrection { original: " ".into(), committed: ". ".into(), sep: " ".into(), learn: false });
        Some(Edit { delete_bytes: 1, insert: ". ".into(), deleted: " ".into() })
    }

    fn text_key(
        &mut self,
        text: &str,
        engine: &Engine,
        autocorrect: bool,
        surrounding_before: Option<&str>,
    ) -> Option<Edit> {
        if let Some(word) = self.auto_space.take() {
            if text == " " {
                self.tap = None;
                return Some(Edit { delete_bytes: 0, insert: String::new(), deleted: String::new() });
            }
            if closes(text) {
                self.tap = None;
                self.token = format!("{}{}", word, text);
                self.pending_end = matches!(text, "." | "!" | "?");
                self.at_start = Some(false);
                return Some(Edit { delete_bytes: 1, insert: text.to_string(), deleted: " ".into() });
            }
        }
        // a letter tapped after a swiped word starts the next word
        // (and what a Space or a stop ends is what the owner swiped or picked:
        // never corrected)
        let chosen = self.swiped.is_some();
        if self.swiped.take().is_some() && text.chars().count() == 1 && text.chars().all(char::is_alphabetic) {
            self.our_capital = false;
            self.loose = false;
            self.word = text.to_string();
            self.token = text.to_string();
            self.taps = vec![self.tap.take()];
            self.own_capital = false;
            return Some(Edit { delete_bytes: 0, insert: format!(" {}", text), deleted: String::new() });
        }
        if let Some(e) = self.no_sentence(text) { return Some(e); }
        let mut edit = None;
        let mut cap = None;
        let late = if self.careful.is_none() && text.chars().all(is_word_char) { self.late_capital(text, surrounding_before) } else { None };
        if self.at_start == Some(true) && self.word.is_empty() && text.chars().count() == 1 && self.careful != Some(Careful::Address) {
            let c = text.chars().next().unwrap();
            if c.is_lowercase() {
                let up: String = c.to_uppercase().collect();
                cap = Some(Edit { delete_bytes: 0, insert: up, deleted: String::new() });
            }
        }
        self.at_start_was = self.at_start;
        // follow sentence boundaries
        match text {
            "." | "!" | "?" => { self.pending_end = true; self.at_start = Some(false); }
            " " => {
                if self.pending_end && self.caps_after && !is_abbreviation(&self.token) { self.at_start = Some(true); }
                self.pending_end = false;
            }
            "\n" => { self.at_start = Some(self.caps_after); self.pending_end = false; }
            _ => {
                self.pending_end = false;
                // a sentence start survives spaces only; anything else ends it
                if self.at_start.is_some() { self.at_start = Some(false); }
            }
        }
        if self.careful.is_some() && text.chars().any(char::is_whitespace) { self.our_capital = false; }
        if self.careful.is_some() {
            self.last = None;
            if text == " " && !self.token.is_empty() && !chosen {
                if let Some((e, l)) = self.careful_change(engine, autocorrect, surrounding_before) { edit = Some(e); self.last = l; }
            }
            if text.chars().any(char::is_whitespace) { self.loose = false; }
        } else if is_trigger(text) && !self.token.is_empty() {
            let kept = self.corrected.as_ref().map(|(w, n)| *n >= 2 && *w == self.word.to_lowercase()).unwrap_or(false);
            if kept {
                self.corrected = None;
                self.declined.push(self.word.to_lowercase());
                self.learned.push(self.word.clone());
            }
            // another word since: BackSpaces from here on are not about ours
            if !self.word.is_empty() && self.corrected.as_ref().map(|(w, _)| *w != self.word.to_lowercase()).unwrap_or(false) { self.corrected = None; }
            if !self.word.is_empty() { self.forgive_i(); }
            let ctx = Context { token: &self.token, before: self.before(surrounding_before), taps: self.word_taps(), own_capital: self.own_capital, prev: self.previous() };
            // "i." may become "i.e." (earlier_word_edit decides at the space);
            // "i:" and "i;" are more likely a variable
            let skip = chosen || self.word.is_empty() || self.is_declined(&self.word)
                || (self.word == "i" && matches!(text, "." | ":" | ";"));
            let change = if skip { None } else {
                let c = if autocorrect { engine.correction(&self.word, &ctx) } else { engine.first_person(&self.word, &ctx) };
                c.map(|c| (self.word.clone(), c))
            };
            let own = if self.short_forms { self.short_form(engine) } else { None };
            self.expanded = own.is_some();
            let change = match own.or(change) {
                None if text == " " && !chosen => self.earlier_word_edit(engine, autocorrect, surrounding_before),
                c => c,
            };
            self.last = change.map(|(original, new)| {
                let committed = format!("{}{}", new, text);
                edit = Some(Edit { delete_bytes: original.len() as u32, insert: committed.clone(), deleted: original.clone() });
                let learn = !self.expanded && !original.contains([' ', '.']) && !contractions::is_ours(&original.to_lowercase());
                if learn { self.corrected = Some((original.to_lowercase(), 0)); }
                LastCorrection { original, committed, sep: text.to_string(), learn }
            });
        } else {
            self.last = None;
        }
        // letters typed in a row, for late_capital
        if cap.is_some() {
            self.run = Some(String::new());
        } else if !text.is_empty() && text.chars().all(is_word_char) {
            if let Some(r) = &mut self.run { r.push_str(text); }
        } else {
            self.run = Some(String::new());
        }
        let tap = self.tap.take();
        if self.word.is_empty() {
            self.taps.clear();
            self.own_capital = cap.is_none() && self.at_start_was == Some(false) && text.chars().next().map(char::is_uppercase).unwrap_or(false);
        }
        // follow the text (as shown: a capital we made counts as typed)
        let shown: String = cap.as_ref().map(|e| e.insert.clone()).unwrap_or_else(|| text.to_string());
        let text = shown.as_str();
        let chars: Vec<char> = text.chars().collect();
        if chars.len() == 1 && is_word_char(chars[0]) {
            self.word.push(chars[0]);
            self.token.push(chars[0]);
            self.taps.push(tap);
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
        if edit.is_none() { self.our_capital |= cap.is_some(); edit = cap; }
        if edit.is_some() || text.chars().any(char::is_whitespace) { self.entered = false; }
        if let (None, Some(l)) = (&edit, late) {
            self.entered = false;
            // the word in front of the cursor now reads as the edit leaves it
            self.word = l.insert.clone();
            self.token = l.insert.clone();
            self.run = Some(String::new());
            edit = Some(l);
        }
        edit
    }

    /// The capital we gave a word goes when the word turns out to be a path, a
    /// name of a file or a piece of code. ("." and ":" may still end a sentence:
    /// only what follows tells.)
    fn no_sentence(&mut self, text: &str) -> Option<Edit> {
        if !self.our_capital || self.careful != Some(Careful::Agent) { return None; }
        let c = text.chars().next().filter(|_| text.chars().count() == 1)?;
        let goes_on = self.token.ends_with(['.', ':']) && !c.is_whitespace() && !closes_word(c);
        if c.is_whitespace() || (!goes_on && (c.is_alphabetic() || c == '\'' || closes_word(c))) { return None; }
        self.our_capital = false;
        self.tap = None;
        self.last = None;
        self.pending_end = false;
        self.at_start = Some(false);
        self.run = Some(String::new());
        let deleted = std::mem::take(&mut self.token);
        self.token = format!("{}{}", first_lower(&deleted), text);
        self.word = split_tail(&self.token).0.to_string();
        self.taps.clear();
        Some(Edit { delete_bytes: deleted.len() as u32, insert: self.token.clone(), deleted })
    }

    /// The word and the marks behind it, if what stands before the Space is
    /// one: an address, a path, an option or a name with a digit is none
    fn plain_word(&self) -> Option<(&str, &str, &str)> {
        let core = self.token.trim_end_matches(closes_word);
        let (word, token) = split_tail(core);
        if self.loose || self.hands_off() || word.is_empty() { return None; }
        Some((word, token, &self.token[core.len()..]))
    }

    /// The Space after a word in a careful place
    fn careful_change(&mut self, engine: &Engine, autocorrect: bool, surrounding: Option<&str>) -> Option<(Edit, Option<LastCorrection>)> {
        let own = if self.short_forms && !self.loose && !self.hands_off() { self.short_form(engine) } else { None };
        self.expanded = own.is_some();
        let kept = self.corrected.as_ref().map(|(w, n)| *n >= 2 && *w == self.word.to_lowercase()).unwrap_or(false);
        if kept {
            self.corrected = None;
            self.declined.push(self.word.to_lowercase());
            self.learned.push(self.word.clone());
        }
        if !self.word.is_empty() {
            if self.corrected.as_ref().map(|(w, _)| *w != self.word.to_lowercase()).unwrap_or(false) { self.corrected = None; }
            self.forgive_i();
        }
        let first = self.careful == Some(Careful::Address) && !self.sent.open && self.sent.text.trim_start() == self.token;
        let mut capital_only = false;
        let change = own.or_else(|| {
            let (word, token, marks) = self.plain_word()?;
            // ("i." may be the start of "i.e.", "i:" a name in a program)
            if self.is_declined(word) || (word == "i" && !marks.is_empty()) { return None; }
            // the first word of an address bar: is it a host, or one of the
            // owner's own short words (a search engine's, a machine's)?
            if first && (HOSTS.contains(&word.to_lowercase().as_str()) || engine.personal.contains(&word.to_lowercase())) { return None; }
            let taps = if marks.is_empty() { self.word_taps() } else { &[] };
            let ctx = Context { token, before: self.before(surrounding), taps, own_capital: self.own_capital, prev: self.previous() };
            let mut new = if autocorrect { engine.correction(word, &ctx) } else { engine.first_person(word, &ctx) };
            if first && self.caps_first && token == word {
                let up = first_upper(new.as_deref().unwrap_or(word));
                capital_only = new.is_none();
                new = Some(up).filter(|u| u != word);
            }
            new.map(|n| (format!("{}{}", word, marks), format!("{}{}", n, marks)))
        }).or_else(|| if self.loose || self.hands_off() { None } else { self.earlier_word_edit(engine, autocorrect, surrounding) });
        let (original, new) = change?;
        let committed = format!("{} ", new);
        let edit = Edit { delete_bytes: original.len() as u32, insert: committed.clone(), deleted: original.clone() };
        // (a capital alone is no correction: BackSpace takes the Space)
        if capital_only { return Some((edit, None)); }
        let learn = !self.expanded && original.chars().all(is_word_char) && !contractions::is_ours(&original.to_lowercase());
        if learn { self.corrected = Some((original.to_lowercase(), 0)); }
        Some((edit, Some(LastCorrection { original, committed, sep: " ".into(), learn })))
    }

    /// Backspace. Right after a correction it reverts it (and the engine
    /// learns the original); otherwise None and the key goes out as usual.
    pub fn on_erase(&mut self, engine: &mut Engine) -> Option<Edit> {
        self.entered = false;
        self.retyped = true;
        self.space_ms = None;
        self.last_word = None;
        self.auto_space = None;
        if let Some(e) = self.erase_swiped() { return Some(e); }
        self.forget_start();
        self.note_erase();
        if let Some(l) = self.last.take() {
            engine.personal.newest_is_old();
            if l.learn { engine.personal.add(&l.original); } else { self.declined.push(l.original.to_lowercase()); }
            self.word.clear();
            self.token.clear();
            if l.sep != " " {
                self.token = format!("{}{}", l.original, l.sep);
            }
            self.sent.replace(&l.committed, &format!("{}{}", l.original, l.sep));
            return Some(Edit {
                delete_bytes: l.committed.len() as u32,
                insert: format!("{}{}", l.original, l.sep),
                deleted: l.committed.clone(),
            });
        }
        self.word.pop();
        self.taps.pop();
        self.token.pop();
        self.sent.erase();
        self.resync();
        self.erased_in_prompt();
        None
    }

    /// An agent's prompt tells nothing: with the word all gone, what stands
    /// before it is known only as far as we sent it
    fn erased_in_prompt(&mut self) {
        if self.token.is_empty() { self.our_capital = false; }
        if self.careful != Some(Careful::Agent) { return; }
        if self.sent.open && self.token.is_empty() {
            self.loose = !self.sent.text.contains(char::is_whitespace);
            if !self.loose {
                let (w, t) = split_tail(&self.sent.text);
                let (w, t) = (w.to_string(), t.to_string());
                self.word = w;
                self.token = t;
                self.taps.clear();
            }
        }
        self.see_head();
    }

    /// Backspace right after a swipe takes the word (and its space) back
    pub fn erase_swiped(&mut self) -> Option<Edit> {
        let s = self.swiped.take()?;
        self.word.clear();
        self.token.clear();
        self.at_start = None;
        self.sent.replace(&s.inserted, "");
        self.see_head();
        Some(Edit { delete_bytes: s.inserted.len() as u32, insert: String::new(), deleted: s.inserted })
    }

    /// Backspace: a capital we made stays as the owner wants it (lower case),
    /// and after any erase the sentence start is no longer known
    fn forget_start(&mut self) {
        self.at_start = if self.at_start.is_some() { Some(false) } else { None };
        self.pending_end = false;
        self.run = None;
    }

    /// Backspace with autocorrect off: just follow it
    pub fn on_erase_plain(&mut self) {
        self.retyped = true;
        self.space_ms = None;
        self.last_word = None;
        self.note_erase();
        self.auto_space = None;
        self.forget_start();
        self.last = None;
        self.word.pop();
        self.taps.pop();
        self.token.pop();
        self.sent.erase();
        self.resync();
        self.erased_in_prompt();
    }

    /// The Enter key. It goes out as a key, not as text, and nothing says
    /// whether the box keeps a new line (Chromium does not call its text
    /// areas multiline). So the word ends here, and if the app's next report
    /// shows the new line, the word begun on it gets its capital then
    /// (late_capital). A box of one line never shows one.
    pub fn entered(&mut self) {
        self.entered = true;
        self.space_ms = None;
        self.last = None;
        self.last_word = None;
        self.auto_space = None;
        self.swiped = None;
        self.word.clear();
        self.token.clear();
        self.taps.clear();
        self.run = Some(String::new());
    }

    /// A sign chosen on a letter that was never typed (swiping: a letter types
    /// only when the finger lifts). As after hold_symbol: the word before is
    /// not corrected for it.
    pub fn sign(&mut self, symbol: &str) -> Edit {
        // (where a capital would have been put on the letter, so on its accent)
        let capital = symbol.to_uppercase();
        let accent = symbol.chars().all(|c| ('\u{e0}'..='\u{ff}').contains(&c)) && capital.chars().count() == 1;
        let symbol = if accent && self.at_start == Some(true) && self.word.is_empty() { capital } else { symbol.to_string() };
        self.space_ms = None;
        self.last_word = None;
        self.last = None;
        self.auto_space = None;
        self.run = Some(String::new());
        self.swiped = None;
        self.entered = false;
        self.token.push_str(&symbol);
        self.word.clear();
        self.taps.clear();
        if let Some(c) = symbol.chars().next() { self.note_head(c); }
        self.sent.replace("", &symbol);
        self.at_start = Some(false);
        self.pending_end = matches!(symbol.as_str(), "!" | "?");
        self.resync();
        Edit { delete_bytes: 0, insert: symbol, deleted: String::new() }
    }

    /// The letter just typed was held: `symbol` goes in its place
    pub fn hold_symbol(&mut self, letter: &str, symbol: &str) -> Option<Edit> {
        // (as it stands in the text: a capital was put there for us)
        let was = self.sent.text.chars().last()?.to_string();
        if was.to_lowercase() != letter.to_lowercase() { return None; }
        // (the capital was put there for us: so is the accented one)
        let capital = symbol.to_uppercase();
        let symbol = if was != was.to_lowercase() && symbol.chars().all(|c| ('\u{e0}'..='\u{ff}').contains(&c)) && capital.chars().count() == 1 { &capital[..] } else { symbol };
        self.space_ms = None;
        self.last_word = None;
        self.last = None;
        self.auto_space = None;
        self.run = None;
        self.token.pop();
        self.token.push_str(symbol);
        self.word.clear();
        self.taps.clear();
        self.sent.replace(&was, symbol);
        self.see_head();
        self.at_start = Some(false);
        self.pending_end = matches!(symbol, "!" | "?");
        self.resync();
        Some(Edit { delete_bytes: was.len() as u32, insert: symbol.to_string(), deleted: was })
    }

    /// A tap on the strip
    pub fn pick(&mut self, pick: &Pick, engine: &mut Engine) -> Option<Edit> {
        match pick {
            Pick::Undo(_) => self.on_erase(engine),
            Pick::Code(_) | Pick::Copied(_) | Pick::Restore(_) | Pick::Deleting(_) | Pick::Whole(_) | Pick::Hide(_) | Pick::Unlearn(_) | Pick::Keep => None,      // submission.rs sends these
            Pick::Short(_) | Pick::AsTyped(_) => {
                let (typed, text) = self.short_form(engine)?;
                // (no space after an address in its own box)
                let space = if self.short_forms { " " } else { "" };
                let e = match pick {
                    Pick::Short(_) => Edit { delete_bytes: typed.len() as u32, insert: format!("{}{}", text, space), deleted: typed },
                    _ => Edit { delete_bytes: 0, insert: " ".into(), deleted: String::new() },
                };
                let word = if let Pick::Short(_) = pick { text } else { self.token.clone() };
                self.finished(None, String::new());
                self.word.clear();
                self.token.clear();
                self.last = None;
                self.auto_space = if e.insert.ends_with(' ') { word.rsplit(' ').next().map(String::from) } else { None };
                self.sent.replace(&e.deleted, &e.insert);
                self.resync();
                Some(e)
            }
            Pick::Rescue(w) => {
                self.word.clear();
                self.token.clear();
                self.last = None;
                self.auto_space = w.strip_suffix(' ').map(String::from);
                self.sent.replace("", w);
                Some(Edit { delete_bytes: 0, insert: w.clone(), deleted: String::new() })
            }
            Pick::Next(w) => {
                if !self.token.is_empty() { return None; }
                let prev = self.previous();
                self.finished(prev, w.clone());
                self.last = None;
                self.at_start = Some(false);
                self.pending_end = false;
                self.run = Some(String::new());
                self.auto_space = Some(w.clone());
                let insert = format!("{} ", w);
                self.sent.replace("", &insert);
                Some(Edit { delete_bytes: 0, insert, deleted: String::new() })
            }
            Pick::Emoji(e) => {
                if self.word.is_empty() { return None; }
                let e = Edit { delete_bytes: self.word.len() as u32, insert: format!("{} ", e), deleted: self.word.clone() };
                // (a picture is no word to learn, nor is the one it takes the place of)
                self.finished(None, String::new());
                self.word.clear();
                self.token.clear();
                self.swiped = None;
                self.last = None;
                self.auto_space = e.insert.strip_suffix(' ').map(String::from);
                self.sent.replace(&e.deleted, &e.insert);
                Some(e)
            }
            Pick::Verbatim(w) | Pick::Word(w) => {
                if let Pick::Verbatim(_) = pick { engine.personal.add(w); }
                if self.word.is_empty() { return None; }
                if let Some(s) = &mut self.swiped {
                    // another reading of the swipe: swap it, the one replaced stays on offer
                    let old = std::mem::replace(&mut self.word, w.clone());
                    if let Some(o) = s.others.iter_mut().find(|o| *o == w) { *o = old.clone(); }
                    s.inserted = format!("{}{}", s.inserted.strip_suffix(old.as_str()).unwrap_or(""), w);
                    self.token = format!("{}{}", self.token.strip_suffix(old.as_str()).unwrap_or(""), w);
                    self.sent.replace(&old, w);
                    return Some(Edit { delete_bytes: old.len() as u32, insert: w.clone(), deleted: old });
                }
                let e = Edit { delete_bytes: self.word.len() as u32, insert: format!("{} ", w), deleted: self.word.clone() };
                let prev = if self.token == self.word { self.previous() } else { None };
                self.finished(prev, w.clone());
                self.word.clear();
                self.token.clear();
                self.last = None;
                self.auto_space = Some(w.clone());
                self.sent.replace(&e.deleted, &e.insert);
                Some(e)
            }
        }
    }

    /// What may come next, the likeliest in the middle
    fn next_strip(&self, engine: &Engine) -> Strip {
        if !self.next_words || !self.token.is_empty() { return [None, None, None]; }
        let up = self.at_start == Some(true);
        let mut w = self.previous().map(|p| engine.next_words(&p, super::pairs::previous_two(&self.sent.text).as_deref())).unwrap_or_default().into_iter()
            .map(|w| Pick::Next(if up { first_upper(&w) } else { w }));
        let best = w.next();
        [w.next(), best, w.next()]
    }

    pub fn strip(&self, engine: &Engine, autocorrect: bool, surrounding_before: Option<&str>) -> Strip {
        if let Some(s) = self.swiped.as_ref().filter(|_| !self.hands_off()) {
            let mut other = s.others.iter().filter(|w| !engine.own.hides(w)).cloned().map(Pick::Word);
            return [other.next(), Some(Pick::Word(self.word.clone())), other.next()];
        }
        if self.hands_off() || self.loose { return [None, None, None]; }
        if let Some(l) = &self.last {
            let [_, best, second] = self.next_strip(engine);
            return if l.original == " " { self.next_strip(engine) } else { [Some(Pick::Undo(l.original.clone())), best, second] };
        }
        if self.token.is_empty() { return self.next_strip(engine); }
        if let (true, Some((typed, text))) = (self.short_forms, self.short_form(engine)) { return [Some(Pick::AsTyped(typed)), Some(Pick::Short(text)), None]; }
        // (a path or an address: no word of it is offered)
        if self.careful.is_some() && self.plain_word().map(|(_, token, marks)| !marks.is_empty() || !token.trim_start_matches(['(', '"', '[', '{', '\'']).chars().all(is_word_char)).unwrap_or(true) { return [None, None, None]; }
        let ctx = Context { token: &self.token, before: self.before(surrounding_before), taps: self.word_taps(), own_capital: self.own_capital, prev: self.previous() };
        let mut strip = engine.strip(&self.word, &ctx, autocorrect && !self.is_declined(&self.word));
        // (not in an address or the like, where the word is only a part)
        if let (true, Some(e)) = (self.emoji && self.token == self.word, super::emoji::for_word(&self.word).filter(|e| !engine.own.hides(e))) { strip[2] = Some(Pick::Emoji(e)); }
        strip
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autocorrect::engine::{Lexicon, Personal};

    fn sent(text: &str) -> Sent {
        let mut s = Sent::default();
        s.restart(Some(""));
        for c in text.chars() { s.replace("", &c.to_string()); }
        s
    }

    #[test]
    fn a_short_form_gives_way_to_what_it_stands_for() {
        let mut e = engine();
        e.own = crate::autocorrect::own::Own::of(&[], &[("omw", "on my way"), ("gr8", "great"), ("k", "s3cret")]);
        let mut t = Tracker::new();
        t.adopt("");
        t.short_forms = true;
        let typed = |t: &mut Tracker, s: &str, e: &Engine| s.chars().map(|c| t.on_text(&c.to_string(), e, false, None)).last().unwrap();
        assert_eq!(typed(&mut t, "ok omw", &e), None);
        assert_eq!(t.strip(&e, true, None), [Some(Pick::AsTyped("omw".into())), Some(Pick::Short("on my way".into())), None]);
        let ed = typed(&mut t, ",", &e).unwrap();
        assert_eq!((ed.deleted.as_str(), ed.insert.as_str()), ("omw", "on my way,"));
        assert_eq!(t.text_now("ok omw,").as_deref(), Some("ok on my way,"), "an app that has not told");
        let ed = t.on_erase(&mut e).unwrap();
        assert_eq!((ed.deleted.as_str(), ed.insert.as_str()), ("on my way,", "omw,"));
        assert!(!e.personal.contains("omw"), "nothing is learned of it");
        assert_eq!(typed(&mut t, " omw ", &e), None, "left alone in this field from now on");
        assert_eq!(typed(&mut t, "gr8 ", &e).unwrap().insert, "great ");
        let ed = typed(&mut t, "k ", &e).unwrap();
        assert_eq!(ed.insert, "s3cret ");
        let _ = typed(&mut t, "ok ok ", &e);
        assert!(t.take_written().iter().all(|(_, w)| !["s3cret", "great", "k"].contains(&w.as_str())));
        assert_eq!(typed(&mut t, "gr8", &e), None);
        assert_eq!(t.pick(&Pick::Short("great".into()), &mut e).unwrap().insert, "great ");
        // in a box for an address: only for a tap, and no space
        t.short_forms = false;
        assert_eq!(typed(&mut t, "gr8 ", &e), None);
        assert_eq!(typed(&mut t, "gr8", &e), None);
        assert_eq!(t.pick(&Pick::Short("great".into()), &mut e).unwrap().insert, "great");
    }

    #[test]
    fn a_hidden_word_is_never_offered() {
        let mut e = engine();
        let shown = |t: &Tracker, e: &Engine| t.strip(e, true, None).iter().flatten().map(|p| p.label()).collect::<Vec<_>>();
        let mut t = Tracker::new();
        t.adopt("");
        for c in "ok teh".chars() { let _ = t.on_text(&c.to_string(), &e, true, None); }
        assert!(shown(&t, &e).contains(&"the".to_string()));
        e.own = crate::autocorrect::own::Own::of(&["the"], &[]);
        assert!(!shown(&t, &e).contains(&"the".to_string()));
        assert_eq!(t.on_text(" ", &e, true, None), None, "nor put in");
        for c in "the".chars() { assert_eq!(t.on_text(&c.to_string(), &e, true, None), None); }
        assert_eq!(t.on_text(" ", &e, true, None), None, "typed, it stays");
    }

    #[test]
    fn a_word_gives_way_to_its_picture() {
        let mut e = engine();
        let mut t = Tracker::new();
        t.adopt("");
        t.emoji = true;
        for c in "ok pizza".chars() { let _ = t.on_text(&c.to_string(), &e, true, None); }
        let s = t.strip(&e, true, None);
        assert_eq!(s[2], Some(Pick::Emoji("🍕")));
        let ed = t.pick(&Pick::Emoji("🍕"), &mut e).unwrap();
        assert_eq!((ed.deleted.as_str(), ed.insert.as_str()), ("pizza", "🍕 "));
        assert_eq!(t.word(), "");
        assert!(t.take_written().iter().all(|(_, w)| w != "pizza" && w != "🍕"));
        t.emoji = false;
        for c in "pizza".chars() { let _ = t.on_text(&c.to_string(), &e, true, None); }
        assert!(!t.strip(&e, true, None).iter().flatten().any(|p| matches!(p, Pick::Emoji(_))));
    }

    #[test]
    fn a_report_is_completed_with_the_keys_it_lacks() {
        let s = sent("Eteh");
        assert_eq!(s.complete("t").as_deref(), Some("teh"), "cleared after 'E', two keys behind");
        assert_eq!(s.complete("teh").as_deref(), Some("teh"), "not behind");
        assert_eq!(s.complete("Hello te").as_deref(), Some("Hello teh"), "the app put its own text before ours");
        assert_eq!(s.complete("word"), None, "nothing of ours in it");
        let long = "one two and more of the same thing as it was, and then some more words after it";
        let mut t = sent(""); for c in long.chars() { t.replace("", &c.to_string()); }
        assert_eq!(t.complete("one two and more of the same thing as it").as_deref(), Some(long), "a full one-line box in Qt");
        assert_eq!(sent("Ett").complete("t"), None, "either t: wait for the next report");
        assert_eq!(sent("Ett").complete("tt").as_deref(), Some("tt"));
        // where the text before our keys is unknown (arrow keys)
        let mut o = Sent::default();
        o.restart(None);
        o.replace("", "x");
        assert_eq!(o.complete("foo").as_deref(), Some("foox"));
        assert_eq!(o.complete("foox").as_deref(), Some("foox"));
    }

    #[test]
    fn an_old_report_with_the_same_word_is_not_the_one_we_wait_for() {
        let e = engine();
        let mut t = Tracker::new();
        t.adopt("");
        for c in "ok teh thing teh".chars() { let _ = t.on_text(&c.to_string(), &e, false, None); }
        let _ = t.on_text(" ", &e, true, None);
        let x = t.expected().unwrap();
        assert!(!x.shown_in("ok teh"), "the first one");
        assert!(!x.shown_in("ok teh thing te"));
        assert!(x.shown_in("ok teh thing teh"));
        assert!(x.shown_in("a line\nok teh thing teh"));
        // in a text we know only the end of
        let mut t = Tracker::new();
        for c in "thing teh".chars() { let _ = t.on_text(&c.to_string(), &e, false, None); }
        t.sent.open = true;
        let _ = t.on_text(" ", &e, true, None);
        let x = t.expected().unwrap();
        assert!(x.shown_in("ok teh thing teh") && !x.shown_in("ok teh"));
    }

    #[test]
    fn gal_an_old_report_in_a_later_paragraph() {
        // review: the first word of a paragraph again, in a text of 64 letters or more
        let e = engine();
        let long = "a first paragraph that is quite a bit longer than sixty-four letters, really";
        let mut t = Tracker::new();
        t.adopt(&format!("{}\n", long));
        for c in "teh cat teh".chars() { let _ = t.on_text(&c.to_string(), &e, false, None); }
        let _ = t.on_text(" ", &e, true, None);
        let x = t.expected().unwrap();
        assert!(x.shown_in(&format!("{}\nteh cat teh", long)));
        assert!(!x.shown_in(&format!("{}\nteh", long)), "the first one, 8 keys ago");
    }

    #[test]
    fn gal_a_shorter_word_typed_again_in_a_long_text() {
        // review: after 64 letters the text is cut; BackSpaces make it shorter, and then nothing fits any more
        let mut e = engine();
        let long = "a first sentence that is quite a bit longer than sixty-four letters, really ";
        let mut t = Tracker::new();
        t.adopt(&format!("{}something", long));
        for _ in 0.."something".len() { t.on_erase(&mut e); }
        for c in "teh".chars() { let _ = t.on_text(&c.to_string(), &e, false, None); }
        assert!(t.on_text(" ", &e, true, None).is_some());
        assert!(t.expected().unwrap().shown_in(&format!("{}teh", long)));
    }

    #[test]
    fn late_reports_change_nothing() {
        // host, Chromium, 9 keys a second (2026-12-22): the report was two
        // keys behind, "so th" + 's' was followed as "ths" and "this" became
        // "tthe"
        let e = engine();
        for behind in 0..6 {
            let mut t = Tracker::new();
            t.adopt("");
            let text = "ok so this is good and that is all this";
            for (i, c) in text.char_indices() {
                let report = &text[..i.saturating_sub(behind)];
                assert!(!t.follow(report, How::default()), "{} behind at {:?}", behind, &text[..i]);
                assert!(!t.contradicts(report));
                assert!(t.on_text(&c.to_string(), &e, true, Some(report)).is_none());
            }
            assert_eq!(t.word(), "this");
        }
    }

    #[test]
    fn a_field_emptied_after_it_was_seen_full() {
        // host, Chromium: "ok", the page clears the field, "so"; the report
        // is one key behind ("" at the 'o')
        let e = engine();
        for behind in 1..3 {
            let mut t = Tracker::new();
            t.set_caps(true, true);
            t.adopt("");
            let _ = type_str(&mut t, &e, "o");
            assert!(!t.follow("", How::default()));
            let _ = type_str(&mut t, &e, "k");
            assert!(!t.follow("O", How::default()));
            let mut states = vec!["O".to_string(), "".to_string()];
            for c in "some".chars() {
                let report = states[states.len().saturating_sub(behind).max(if c == 's' { 0 } else { 1 })].clone();
                if c != 's' || behind == 2 { t.follow(if c == 's' { "O" } else { &report }, How::default()); }
                let mut now = states.last().unwrap().clone();
                match t.on_text(&c.to_string(), &e, true, Some(&report)) {
                    Some(ed) => { assert!(now.ends_with(&ed.deleted), "{:?} {:?}", now, ed); now = format!("{}{}", &now[..now.len() - ed.deleted.len()], ed.insert); },
                    None => now.push(c),
                }
                states.push(now);
            }
            assert_eq!(states.last().unwrap(), "Some", "{} behind", behind);
            assert_eq!(t.word(), "Some");
        }
    }

    #[test]
    fn a_prompt_app_that_empties_its_field_starts_afresh() {
        // host, Qt6: "ok", the app clears the field and says so at once; the
        // 'k' was taken to be on its way still and "so" became "Kso"
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        for (report, key) in [("", "o"), ("O", "k"), ("", "s"), ("S", "o")] {
            t.follow(report, How { settled: true, rested: true, ..How::default() });
            let ed = t.on_text(key, &e, true, Some(report));
            if key == "s" { assert_eq!(ed.map(|e| (e.deleted, e.insert)), Some(("".into(), "S".into()))); }
        }
        assert_eq!(t.word(), "So");
    }

    /// Reports late by any number of keys, changing as we type, around a
    /// correction: the text always comes out right
    #[test]
    fn late_by_any_number_of_keys() {
        let e = &mut engine();
        let mut seed = 7u32;
        for _ in 0..300 {
            let mut t = Tracker::new();
            t.adopt("");
            let mut states = vec![String::new()];
            let mut seen = 0;
            for c in "so teh free teh that is free ".chars() {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                let last = states.len() - 1;
                seen = seen.max(last.saturating_sub((seed >> 16) as usize % 6));
                let report = states[seen].clone();
                assert!(!t.follow(&report, How::default()), "{:?} after {:?}", report, states[last]);
                let mut now = states[last].clone();
                match t.on_text(&c.to_string(), e, true, Some(&report)) {
                    Some(ed) => { now = format!("{}{}", now.strip_suffix(ed.deleted.as_str()).expect("the word is there"), ed.insert); },
                    None => now.push(c),
                }
                states.push(now);
            }
            assert_eq!(states.last().unwrap(), "so the free the that is free ");
        }
    }

    const AT_REST: How = How { other: false, settled: true, rested: true, long_rested: false };

    /// The next keys, into an app that shows `text` and reports at once.
    /// Panics where an edit would hit other text than it was made for.
    fn then(t: &mut Tracker, e: &mut Engine, text: &mut String, keys: &str) {
        for (i, c) in keys.chars().enumerate() {
            let before = text.clone();
            t.follow(&before, if i == 0 { AT_REST } else { How::default() });
            match if c == '<' { t.on_erase(e) } else { t.on_text(&c.to_string(), e, true, Some(before.as_str())) } {
                Some(ed) => *text = format!("{}{}", text.strip_suffix(ed.deleted.as_str()).unwrap_or_else(|| panic!("{:?} is not at the end of {:?}", ed.deleted, before)), ed.insert),
                None if c == '<' => { text.pop(); },
                None => text.push(c),
            }
        }
    }

    // Review of 31bbfd6, 2026-12-22: the app reports a moved
    // cursor as if it were our own change (GTK3)
    #[test]
    fn backspace_held_down_takes_the_word_with_it() {
        let e = &mut engine();
        let mut t = Tracker::new();
        let mut text = String::new();
        then(&mut t, e, &mut text, "the free teh<");
        assert_eq!(text, "the free te");
        text = "the fre".into();        // the key repeats in the app
        then(&mut t, e, &mut text, "e ");
        assert_eq!(text, "the free ");
        then(&mut t, e, &mut text, "helo");
        text = "the".into();
        then(&mut t, e, &mut text, " ");
        assert_eq!(text, "the ");
    }

    #[test]
    fn a_tap_further_back_moves_us_there() {
        let e = &mut engine();
        for (typed, back, keys, want) in [
            ("hello free teh", "hello", ", ", "hello, "),
            ("hello free teh ", "hello", "<", "hell"),       // not our undo
            ("teh free teh", "teh"  , " ", "the "),
        ] {
            let mut t = Tracker::new();
            let mut text = String::new();
            t.adopt("");
            // (as typed: "teh" at the start is corrected only at the end)
            for c in typed.chars() {
                let r = text.clone();
                t.follow(&r, How::default());
                let auto = typed.ends_with(' ') && !typed.starts_with("teh");
                match t.on_text(&c.to_string(), e, auto, Some(&r)) {
                    Some(ed) => text = format!("{}{}", text.strip_suffix(ed.deleted.as_str()).unwrap(), ed.insert),
                    None => text.push(c),
                }
            }
            text = back.into();
            then(&mut t, e, &mut text, keys);
            assert_eq!(text, want, "{:?} back to {:?}", typed, back);
        }
    }

    #[test]
    fn a_space_taken_back_joins_the_word_again() {
        let mut e = contraction_engine();
        for late in 0..3 {
            let mut t = Tracker::new();
            t.adopt("");
            let mut states = vec![String::new()];
            for c in "act <ive ".chars() {
                let r = states[states.len().saturating_sub(1 + late)].clone();
                t.follow(&r, How::default());
                let mut now = states.last().unwrap().clone();
                match if c == '<' { t.on_erase(&mut e) } else { t.on_text(&c.to_string(), &e, true, Some(&r)) } {
                    Some(ed) => now = format!("{}{}", now.strip_suffix(ed.deleted.as_str()).unwrap(), ed.insert),
                    None if c == '<' => { now.pop(); },
                    None => now.push(c),
                }
                if c == 'e' { assert_eq!(t.word(), "active", "{} late", late); }
                states.push(now);
            }
            assert_eq!(states.last().unwrap(), "active ", "{} late", late);
        }
    }

    #[test]
    fn a_name_keeps_its_capital_when_we_come_back_to_it() {
        let e = &mut engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        let mut text = String::new();
        then(&mut t, e, &mut text, "so Zyqx i");
        assert!(!t.own_capital);
        then(&mut t, e, &mut text, "<<");
        assert_eq!((t.word(), t.own_capital), ("Zyqx", true));
        t.adopt("So. Zyqxa");
        assert!(!t.own_capital, "that capital may be ours");
    }

    #[test]
    fn our_own_edit_reported_by_others_in_a_long_text() {
        // (Galadriel, 2026-12-23) once the field holds more than SENT_CHARS
        let mut e = engine();
        let long = "ok so this is a longer message than sixty-four letters, as most messages are. so ";
        let mut t = Tracker::new();
        t.adopt(&format!("{}hel", long));
        t.pick(&Pick::Word("hello".into()), &mut e).unwrap();
        t.follow(&format!("{}hello ", long), How { other: true, ..How::default() });
        let ed = t.on_text(" ", &e, true, Some(&format!("{}hello ", long)));
        assert_eq!(ed.map(|e| (e.deleted, e.insert)), Some((String::new(), String::new())), "a double space");
    }

    #[test]
    fn a_space_in_a_password_is_not_swallowed() {
        // (Galadriel, 2026-12-23) a field that turned private, whatever was picked before
        let mut e = engine();
        for key in [" ", "!"] {
            let mut t = Tracker::new();
            t.adopt("ok hel");
            t.pick(&Pick::Word("hello".into()), &mut e).unwrap();
            t.private_key();
            assert!(t.on_text(key, &e, false, None).is_none());
        }
    }

    #[test]
    fn our_own_edit_reported_as_a_change_by_others() {
        let mut e = engine();
        let mut t = Tracker::new();
        t.adopt("ok so hel");
        t.pick(&Pick::Word("hello".into()), &mut e).unwrap();
        assert!(!t.follow("ok so hello ", How { other: true, ..How::default() }));
        let ed = t.on_text(".", &e, true, Some("ok so hello ")).unwrap();
        assert_eq!((ed.deleted.as_str(), ed.insert.as_str()), (" ", "."));
    }

    #[test]
    fn a_strip_tap_is_no_rest() {
        // Qt6 reports the deletion before the insertion: "ok so " right after
        // the pick is no moved cursor
        let mut e = engine();
        let mut t = Tracker::new();
        t.adopt("ok so hel");
        t.on_key_time(1000, true);
        t.pick(&Pick::Word("hello".into()), &mut e).unwrap();
        t.note_sent(1700);
        assert!(!t.rested(1850) && !t.rested(1690) && t.rested(2100));
        assert!(!t.follow("ok so ", How { settled: true, rested: t.rested(1850), ..How::default() }));
        let ed = t.on_text(".", &e, true, Some("ok so ")).unwrap();
        assert_eq!((ed.deleted.as_str(), ed.insert.as_str()), (" ", "."));
    }

    #[test]
    fn one_report_after_a_long_rest() {
        let mut e = engine();
        let long = How { rested: true, long_rested: true, ..How::default() };
        // the cursor went back: believed
        let mut t = Tracker::new();
        t.adopt("");
        let mut text = String::new();
        then(&mut t, &mut e, &mut text, "hello free teh ");
        t.follow("hello", long);
        assert_eq!((t.word(), t.can_undo()), ("hello", false));
        // a box emptied by Send, "s", a pause: "" is from before the "s"
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("so");
        t.on_text(" ", &e, true, Some("so"));
        t.follow("so ", AT_REST);
        t.on_text("s", &e, true, Some("so "));
        t.follow("", long);
        assert_eq!(t.word(), "s");
        assert!(t.on_text("o", &e, true, Some("")).map(|e| e.insert != "O").unwrap_or(true));
    }

    #[test]
    fn our_backspace_reported_late_as_a_change_by_others() {
        let mut e = contraction_engine();
        let mut t = Tracker::new();
        t.adopt("ok act");
        t.on_text(" ", &e, true, Some("ok act"));
        t.follow("ok act ", AT_REST);
        assert!(t.on_erase(&mut e).is_none());
        assert!(!t.follow("ok act ", How { other: true, ..How::default() }));
        t.on_text("i", &e, true, Some("ok act "));
        assert_eq!(t.word(), "acti");
    }

    #[test]
    fn only_a_whole_word_is_replaced() {
        assert!(whole_word_before("ok teh", "teh"));
        assert!(whole_word_before("ok (teh", "teh"));
        assert!(whole_word_before("teh", "teh"));
        assert!(whole_word_before("so ", " "));
        assert!(!whole_word_before("active", "ive"));
        assert!(!whole_word_before("ok te", "teh"));
    }

    #[test]
    fn a_word_learned_by_mistake_is_forgotten_again() {
        let p = std::env::temp_dir().join(format!("squeekboard-personal-{}", std::process::id()));
        std::fs::write(&p, "keep\n").unwrap();
        let mut w = crate::autocorrect::engine::Personal::load(Some(p.clone()));
        w.add("teh");
        assert!(w.contains("teh"));
        w.forget_newest();
        w.forget_newest();
        assert!(!w.contains("teh") && w.contains("keep"));
        w.add("keep");
        w.forget_newest();
        assert!(w.contains("keep"), "it was there before");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "keep\n");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn a_typo_is_kept_only_if_our_word_was_erased() {
        let e = &mut engine();
        let mut t = Tracker::new();
        let mut text = String::new();
        then(&mut t, e, &mut text, "teh free thaa<<at teh ");
        assert_eq!(text, "the free that the ");
        assert!(t.take_learned().is_empty());
    }

    #[test]
    fn an_edit_for_a_word_that_is_not_there_is_noticed() {
        let e = engine();
        let mut t = Tracker::new();
        t.adopt("so ");
        let _ = type_str(&mut t, &e, "teh");
        assert!(!t.contradicts("so t"), "late");
        assert!(!t.contradicts("so teh"));
        assert!(t.contradicts("so other"));
    }

    /// Chromium 159 trace (7T, 2026-12-22): the harness probe 'E', a
    /// page-side clear, then a word; each report is one commit behind.
    /// (Without the lag reading the word is "Eteh": the 7T learned exactly
    /// that word when a test pressed Backspace after its correction.)
    #[test]
    fn chromium_clear_then_type_drops_the_stale_letter() {
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        let _ = type_str(&mut t, &e, "e");
        assert_eq!(t.word(), "E");
        // (the page clears the field; Chromium says nothing)
        // (report at the key press, key): the report predates our last commit
        let reports = [("", "t"), ("E", "e"), ("t", "h"), ("te", " ")];
        let mut adopted = vec![];
        for (report, key) in reports.iter() {
            if t.follow(report, How::default()) { adopted.push(*report); }
            let edits = type_str(&mut t, &e, key);
            if *key == " " {
                let ed = edits.last().expect("a correction on Space");
                assert_eq!(ed.deleted, "teh");
                assert_eq!(ed.insert, "the ");
            }
        }
        assert_eq!(adopted, vec!["t"], "adopted once, at the first report that shows the clear");
        let undo = t.last.as_ref().expect("Space corrected the word");
        assert_eq!(undo.original, "teh", "the Undo label reads \"teh\", not \"Eteh\"");
    }

    /// GTK3 reports the text after each commit: the lag reading never fires
    #[test]
    fn gtk3_fresh_reports_are_left_alone() {
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("so ");
        let mut shown = "so ".to_string();
        for c in "teh".chars() {
            assert!(!t.follow(&shown, How::default()), "fresh {:?}", shown);
            let k = c.to_string();
            let _ = t.on_text(&k, &e, true, None);
            shown.push(c);
        }
        assert!(!t.follow(&shown, How::default()));
        let edits = type_str(&mut t, &e, " ");
        assert_eq!(edits.last().map(|ed| ed.insert.as_str()), Some("the "));
        assert!(!t.follow("so teh", How::default()), "the correction is not in yet");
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
        assert!(t.follow("t", How::default()));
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
        assert!(!t.follow("fre", How::default()));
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

    /// Found in a chat app, 2026-12-22: two spaces after a picked word, that
    /// is: tap a suggestion (it brings its own space), press Space
    #[test]
    fn a_picked_word_brings_one_space() {
        let mut e = engine();
        let mut run = |keys: &str| -> String {
            let mut t = Tracker::new();
            t.set_caps(false, true);
            let mut text = "so ".to_string();
            t.adopt(&text);
            typed_fresh(&mut t, &e, &mut text, "hel");
            let ed = t.pick(&Pick::Word("hello".into()), &mut e).unwrap();
            text.truncate(text.len() - ed.deleted.len());
            text.push_str(&ed.insert);
            for c in keys.chars() {
                if c == '<' { assert!(t.on_erase(&mut e).is_none()); text.pop(); } else { typed_fresh(&mut t, &e, &mut text, &c.to_string()); }
            }
            text
        };
        assert_eq!(run(" you"), "so hello you");
        assert_eq!(run("you"), "so hello you");
        assert_eq!(run("  you"), "so hello  you", "a second Space is meant");
        assert_eq!(run(". you "), "so hello. You ");
        assert_eq!(run(", you "), "so hello, you ");
        assert_eq!(run("<s"), "so hellos");
        assert_eq!(run("< you"), "so hello you");
        // the cursor went elsewhere: Space is a space
        let mut t = Tracker::new();
        t.adopt("hel");
        t.pick(&Pick::Word("hello".into()), &mut e);
        t.adopt("other");
        assert!(t.on_text(" ", &e, false, Some("other")).is_none());
    }

    #[test]
    fn typed_again_after_erasing_our_word_it_stays() {
        let mut e = engine();
        let mut t = Tracker::new();
        t.adopt("");
        let mut text = String::new();
        typed_fresh(&mut t, &e, &mut text, "so helko ");
        assert_eq!(text, "so hello ");
        t.last = None;              // (an undo at once is the other way, tested above)
        for _ in 0..6 { assert!(t.on_erase(&mut e).is_none()); text.pop(); t.adopt(&text); }
        assert_eq!(text, "so ");
        typed_fresh(&mut t, &e, &mut text, "helko helko ");
        assert_eq!(text, "so helko helko ");
        assert_eq!(t.take_learned(), vec!["helko".to_string()]);
    }

    #[test]
    fn two_spaces_are_a_full_stop() {
        let mut e = engine();
        let run = |e: &mut Engine, gap: u32, on: bool, keys: &str| {
            let mut t = Tracker::new();
            t.set_caps(true, true);
            t.two_spaces_stop = on;
            t.adopt("");
            let (mut text, mut now) = (String::new(), 1000);
            for c in keys.chars() {
                now += gap;
                t.on_key_time(now, true);
                let edit = if c == '<' { t.on_erase(e) } else { t.on_text(&c.to_string(), e, true, Some(text.as_str())) };
                match edit {
                    Some(ed) => { assert!(text.ends_with(&ed.deleted)); text.truncate(text.len() - ed.deleted.len()); text.push_str(&ed.insert); },
                    None if c == '<' => { text.pop(); },
                    None => text.push(c),
                }
            }
            text
        };
        assert_eq!(run(&mut e, 150, true, "hello  you"), "Hello. You");
        assert_eq!(run(&mut e, 150, true, "teh  "), "The. ", "after a correction");
        assert_eq!(run(&mut e, 150, true, "hello   you"), "Hello.  You", "a third is a space");
        assert_eq!(run(&mut e, 150, true, "hello.  you"), "Hello.  You", "there is a stop already");
        assert_eq!(run(&mut e, 150, true, "  "), "  ");
        assert_eq!(run(&mut e, 1200, true, "hello  you"), "Hello  you", "slow: meant");
        assert_eq!(run(&mut e, 150, false, "hello  you"), "Hello  you", "switched off");
        assert_eq!(run(&mut e, 150, true, "hello  <you  "), "Hello  you  ", "taken back, not made again");
        assert_eq!(run(&mut e, 150, true, "hello <  "), "Hello. ", "after a BackSpace");
    }

    #[test]
    fn swiped_words_in_a_terminal() {
        let w = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let e = engine();
        let mut t = Tracker::default();
        t.new_field();
        t.set_caps(false, false);
        // (the application is told that the text is known: a pause keeps the word)
        t.on_key_time(1000, true);
        assert_eq!(t.swipe(&w(&["list"]), false, None, None).unwrap().insert, "list", "no capital");
        t.on_key_time(9000, true);
        assert_eq!(t.swipe(&w(&["files"]), false, None, None).unwrap().insert, " files", "a space, also after a pause");
        // Backspace soon after takes the word; much later only a letter
        t.terminal_key();
        t.on_key_time(9500, false);
        assert_eq!(t.erase_swiped().unwrap().deleted, " files");
        t.on_key_time(10000, true);
        t.swipe(&w(&["again"]), false, None, None).unwrap();
        t.terminal_key();
        t.on_key_time(20000, false);
        assert!(t.erase_swiped().is_none());
        // Ctrl+C, Enter: the next word stands alone
        t.swipe(&w(&["make"]), false, None, None).unwrap();
        t.terminal_key();
        t.reset();
        assert_eq!(t.swipe(&w(&["install"]), false, None, None).unwrap().insert, "install");
        t.terminal_key();
        t.on_text("/", &e, false, None);
        assert!(t.take_learned().is_empty() && t.take_written().is_empty(), "nothing is learned in a terminal");
    }

    #[test]
    fn swiped_words() {
        let mut e = engine();
        let w = |l: &[&str]| -> Vec<String> { l.iter().map(|s| s.to_string()).collect() };
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        assert_eq!(t.swipe(&w(&["hello", "help"]), false, None, None).unwrap().insert, "Hello", "the first word");
        assert_eq!(t.swipe(&w(&["you", "yo", "tou"]), false, None, None).unwrap().insert, " you");
        assert_eq!(t.strip(&e, true, None), [Some(Pick::Word("yo".into())), Some(Pick::Word("you".into())), Some(Pick::Word("tou".into()))]);
        let ed = t.pick(&Pick::Word("yo".into()), &mut e).unwrap();
        assert_eq!((ed.deleted.as_str(), ed.insert.as_str()), ("you", "yo"));
        assert_eq!(t.word(), "yo");
        let ed = t.on_erase(&mut e).unwrap();
        assert_eq!((ed.deleted.as_str(), ed.insert.as_str()), (" yo", ""), "the whole word goes");
        assert!(t.on_erase(&mut e).is_none(), "the next one is a plain BackSpace");
        assert!(!e.personal.contains("yo"), "nothing is learned");
        // whatever was picked stays, also if it is one we would correct
        for (pick, end) in [("teh", " "), ("teh", "."), ("im", " "), ("dont", ",")] {
            let mut t = Tracker::new();
            t.adopt("ok ");
            t.swipe(&w(&["the", pick]), false, None, None).unwrap();
            assert_eq!(t.pick(&Pick::Word(pick.into()), &mut e).unwrap().insert, pick);
            assert!(t.on_text(end, &e, true, None).is_none(), "{}{}", pick, end);
            let _ = t.on_text(" ", &e, true, None);
            assert_eq!(t.sent.text.trim_end(), format!("ok {}{}", pick, end).trim_end());
        }
        // punctuation, then a sentence
        t.adopt("we ");
        assert_eq!(t.swipe(&w(&["help"]), false, None, None).unwrap().insert, "help");
        assert!(t.on_text(".", &e, true, None).is_none());
        assert_eq!(t.swipe(&w(&["the"]), false, None, None).unwrap().insert, " The");
        // the field turned private: a letter is only that letter
        let mut p = Tracker::new();
        p.adopt("ok ");
        p.swipe(&w(&["hello"]), false, None, None).unwrap();
        p.private_key();
        assert!(p.on_text("s", &e, false, None).is_none());
        // a tapped letter starts a new word, a space is a space
        assert_eq!(t.on_text("s", &e, true, None).unwrap().insert, " s");
        assert_eq!(t.word(), "s");
        assert_eq!(t.swipe(&w(&["the"]), true, None, None).unwrap().insert, " The", "shift");
        assert!(t.on_text(" ", &e, true, None).is_none());
        assert_eq!(t.swipe(&w(&["you"]), false, None, None).unwrap().insert, "you");
        t.adopt("(");
        assert_eq!(t.swipe(&w(&["you"]), false, None, None).unwrap().insert, "you");
        assert!(t.swipe(&[], false, None, None).is_none());
    }

    #[test]
    fn a_tapped_i_before_a_swiped_word() {
        let mut e = engine();
        let w = |s: &str| vec![s.to_string()];
        for (typed, deleted, insert) in [("ok i", "i", "I think"), ("ok im", "im", "I'm think"), ("ok do i.", "i.", "I. Think"),
            ("ok i, i", "i", "I think"), ("ok so", "", " think"), ("ok api", "", " think"), ("ok ~/i", "", " think")] {
            let mut t = Tracker::new();
            t.set_caps(true, true);
            t.adopt("");
            for c in typed.chars() { let _ = t.on_text(&c.to_string(), &e, true, None); }
            let ed = t.swipe(&w("think"), false, Some((&e, true)), None).unwrap();
            assert_eq!((ed.deleted.as_str(), ed.insert.trim_start_matches(if deleted.is_empty() { "" } else { " " })), (deleted, insert), "{}", typed);
            // BackSpace takes the swiped word only
            assert_eq!(t.on_erase(&mut e).unwrap().deleted.to_lowercase(), " think", "{}", typed);
        }
        e.fix_i = false;
        let mut t = Tracker::new();
        t.adopt("ok i");
        assert_eq!(t.swipe(&w("think"), false, Some((&e, true)), None).unwrap().insert, " think", "switched off");
    }

    #[test]
    fn abbreviations_do_not_end_a_sentence() {
        for t in ["i.e.", "e.g.", "(i.e.", "a.m.", "U.S.", "etc.", "vs."] { assert!(is_abbreviation(t), "{}", t); }
        for t in ["end.", "a.", "example.com.", "ok", "...", "."] { assert!(!is_abbreviation(t), "{}", t); }
        assert_eq!(sentence_start("so i.e. ", true, true), Some(false));
        assert_eq!(sentence_start("so. ", true, true), Some(true));
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("ok ");
        assert_eq!(shown(&mut t, &e, "i.e. this. that"), "i.e. this. That");
    }

    /// Types `s` into a field that shows its text at once
    fn typed_fresh(t: &mut Tracker, e: &Engine, text: &mut String, s: &str) {
        for c in s.chars() {
            match t.on_text(&c.to_string(), e, true, Some(text.as_str())) {
                Some(ed) => {
                    assert!(text.ends_with(&ed.deleted), "{:?} {:?}", text, ed);
                    text.truncate(text.len() - ed.deleted.len());
                    text.push_str(&ed.insert);
                }
                None => text.push(c),
            }
        }
    }

    #[test]
    fn an_emptied_field_gets_its_capital_at_the_second_letter() {
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        let mut text = String::new();
        typed_fresh(&mut t, &e, &mut text, "hello you ");
        assert_eq!(text, "Hello you ");
        text.clear();               // the app sends the message and says nothing
        typed_fresh(&mut t, &e, &mut text, "so");
        assert_eq!(text, "So");
        typed_fresh(&mut t, &e, &mut text, " it");
        assert_eq!(text, "So it");
        // sent without a space at the end: the report shows "s", not "Oks"
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        let mut text = String::new();
        typed_fresh(&mut t, &e, &mut text, "ok");
        text.clear();
        typed_fresh(&mut t, &e, &mut text, "s");
        assert!(t.follow("s", How::default()));
        t.adopt("s");
        typed_fresh(&mut t, &e, &mut text, "o it");
        assert_eq!(text, "So it");
        // a capital the owner took back stays away
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        assert_eq!(t.on_text("s", &e, true, Some("")).unwrap().insert, "S");
        let mut other = engine();
        t.on_erase(&mut other);
        let mut text = String::new();
        typed_fresh(&mut t, &e, &mut text, "so it");
        assert_eq!(text, "so it");
        // in the middle of a text: never
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("we ");
        let mut text = "we ".to_string();
        typed_fresh(&mut t, &e, &mut text, "so it");
        assert_eq!(text, "we so it");
        // switched off
        let mut t = Tracker::new();
        t.set_caps(false, true);
        let mut text = String::new();
        typed_fresh(&mut t, &e, &mut text, "so it");
        assert_eq!(text, "so it");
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
        assert_eq!(sentence_start("e.g. ", true, true), Some(false));
    }

    #[test]
    fn a_stop_the_app_reports_begins_a_sentence() {
        // a tapped word, a full stop: the stop goes out alone, the app reports
        // "word .", then the edit makes it "word."
        let mut e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("");
        assert_eq!(shown(&mut t, &e, "ok so hel"), "Ok so hel");
        t.pick(&Pick::Word("hello".into()), &mut e).unwrap();
        assert!(t.on_text(".", &e, true, None).is_some());
        t.adopt("Ok so hello .");
        t.adopt("Ok so hello.");
        assert_eq!(shown(&mut t, &e, " and"), " And");
        t.adopt("e.g.");
        assert_eq!(shown(&mut t, &e, " and"), " and");
        t.adopt("one.");
        assert_eq!(shown(&mut t, &e, "5"), "5");
        assert_eq!(shown(&mut t, &e, " and"), " and");
    }

    #[test]
    fn a_sign_chosen_on_a_letter_never_typed() {
        let e = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("so ");
        assert_eq!(t.sign("1"), Edit { delete_bytes: 0, insert: "1".into(), deleted: String::new() });
        assert_eq!(t.sign("2").insert, "2");
        assert_eq!(shown(&mut t, &e, " and"), " and");
        t.adopt("");
        assert_eq!(t.sign("\u{e9}").insert, "\u{c9}");
    }

    #[test]
    fn a_word_begun_after_enter_gets_its_capital_when_the_line_shows() {
        let e = engine();
        let mut other = engine();
        let mut t = Tracker::new();
        t.set_caps(true, true);
        t.adopt("so we");
        let key = |t: &mut Tracker, c: &str, before: &str| t.on_text(c, &e, false, Some(before));
        t.entered();
        assert!(key(&mut t, "a", "so we").is_none(), "nothing shows the new line yet");
        let edit = key(&mut t, "n", "so we\n").expect("the report has the line");
        assert_eq!((edit.deleted.as_str(), edit.insert.as_str()), ("a", "An"));
        // a box of one line shows none
        t.adopt("so we");
        t.entered();
        assert!(key(&mut t, "a", "so we").is_none() && key(&mut t, "n", "so wea").is_none());
        // BackSpace: the owner is changing it
        t.entered();
        key(&mut t, "a", "so we\n");
        t.on_erase(&mut other);
        key(&mut t, "a", "so we\n");
        assert!(key(&mut t, "n", "so we\na").is_none());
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
        assert_eq!(t.on_text(" ", &e, true, Some("teh is not teh but teh")), None);
    }

    #[test]
    fn a_held_letter_becomes_its_symbol() {
        let e = engine();
        let mut t = Tracker::new();
        t.adopt("ok ");
        let _ = t.on_text("q", &e, true, None);
        assert_eq!(t.hold_symbol("q", "1"), Some(Edit { delete_bytes: 1, insert: "1".into(), deleted: "q".into() }));
        assert_eq!(t.sent.text, "ok 1");
        assert!(t.expected().unwrap().shown_in("ok q"), "the report the edit is made for");
        assert!(t.on_text(" ", &e, true, None).is_none());
        // a capital put there for the owner goes too; another letter is not touched
        t.adopt("Q");
        assert_eq!(t.hold_symbol("q", "1").unwrap().deleted, "Q");
        assert!(t.hold_symbol("q", "1").is_none());
    }

    #[test]
    fn learns_what_stands_and_nothing_private() {
        let mut e = engine();
        let mut t = Tracker::new();
        t.adopt("");
        let mut key = |t: &mut Tracker, k: &str| { for c in k.chars() { if c == '<' { let _ = t.on_erase(&mut e); } else { let _ = t.on_text(&c.to_string(), &e, true, None); } } };
        key(&mut t, "hello you ");
        assert_eq!(t.take_written(), [(Some("^".to_string()), "hello".to_string())], "the last one may still be taken back");
        key(&mut t, "<<");
        key(&mut t, "u ");
        assert!(t.take_written().is_empty());
        // a password box whose text is made visible while typing
        let mut t = Tracker::new();
        t.adopt("");
        for c in "hunter".chars() { t.private_key(); let _ = t.on_text(&c.to_string(), &engine(), false, None); }
        key(&mut t, "x hello you ");
        assert!(t.take_written().iter().all(|(p, w)| !w.contains("hunter") && p.as_deref() != Some("hunterx")));
    }

    #[test]
    fn the_taps_of_words_that_stay() {
        let (mut t, mut e) = (Tracker::new(), engine());
        let mut tap = |t: &mut Tracker, e: &Engine, s: &str| for c in s.chars() { t.note_tap(Some((0.1, 0.2))); t.on_text(&c.to_string(), e, true, None); };
        tap(&mut t, &e, "the ");
        assert!(t.take_touches().is_empty(), "it may still be taken back");
        tap(&mut t, &e, "teh ");
        let got = t.take_touches();
        assert_eq!(got.iter().map(|g| (g.typed.as_str(), g.meant.as_str(), g.taps.len())).collect::<Vec<_>>(), [("the", "the", 3)]);
        t.on_erase(&mut e);
        tap(&mut t, &e, " the ");
        assert!(t.take_touches().iter().all(|g| g.typed != "teh"), "it was taken back");
        t.new_field();
        for c in "the hello ".chars() { t.private_key(); t.note_tap(Some((0.1, 0.2))); t.on_text(&c.to_string(), &e, false, None); }
        assert!(t.take_touches().is_empty(), "nothing from a private field");
    }

    #[test]
    fn where_a_letter_would_go_on() {
        let (mut t, mut e) = (Tracker::new(), engine());
        type_str(&mut t, &e, "the he");
        assert_eq!(t.going_on().map(|g| (g.0.to_string(), g.1)), Some(("he".into(), Some("the".into()))));
        t.on_erase(&mut e);
        assert!(t.going_on().is_none(), "taken back: the taps are meant");
        type_str(&mut t, &e, "e ");
        assert!(t.going_on().is_some(), "the next word is a new one");
        type_str(&mut t, &e, "x.he");
        assert!(t.going_on().is_none(), "an address");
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

    // ---- contractions and "i" ----

    fn contraction_engine() -> Engine {
        let lex = Lexicon::parse("I 1000\nthe 100\nI'm 90\nI'll 90\nI've 90\nI'd 90\nwell 80\nit's 70\nits 60\n\
            so 50\na 50\nis 50\nsee 50\nthink 50\ngood 50\nown 50\nbut 50\nlet's 40\ngo 40\nid 9\nill 9\nshell 9\nlets 9\n");
        Engine::new(lex, None, Personal::load(None))
    }

    /// An app that reports its text `lag` commits late (GTK3, Qt6: 0,
    /// Chromium 159: 1), or never (None). '<' is Backspace.
    fn app(e: &mut Engine, lag: Option<usize>, keys: &str) -> String {
        let mut t = Tracker::new();
        t.adopt("");
        let mut states = vec![String::new()];
        let mut last: Option<String> = None;
        for c in keys.chars() {
            let report = lag.map(|l| states[states.len().saturating_sub(1 + l)].clone());
            t.note_commit(last.as_deref());
            let mut shown = states.last().unwrap().clone();
            let k = c.to_string();
            let edit = if c == '<' { t.on_erase(e) } else { t.on_text(&k, e, true, report.as_deref()) };
            match edit {
                Some(ed) => {
                    assert!(shown.ends_with(&ed.deleted), "{:?} does not end with {:?}", shown, ed.deleted);
                    assert_eq!(ed.deleted.len(), ed.delete_bytes as usize);
                    shown.truncate(shown.len() - ed.deleted.len());
                    shown.push_str(&ed.insert);
                    last = Some(ed.insert);
                }
                None if c == '<' => { shown.pop(); }
                None => { shown.push(c); last = Some(k); }
            }
            states.push(shown);
        }
        states.pop().unwrap()
    }

    #[test]
    fn contractions_and_i_as_typed() {
        let e = &mut contraction_engine();
        for (keys, want) in [
            ("so i think i dont, but i cant ", "so I think I don't, but I can't "),
            ("i'm so i'll see. i've ", "I'm so I'll see. I've "),
            ("Dont Im ", "Don't I'm "),
            ("hes dont dont ", "he's don't don't "),
            ("its own ", "its own "),
            ("it's own let's a I'm ", "it's own let's a I'm "),
            ("DONT ", "DONT "),
        ] {
            assert_eq!(app(e, Some(0), keys), want);
            assert_eq!(app(e, Some(1), keys), want, "one commit behind");
            assert_eq!(app(e, None, keys), want, "no surrounding text");
        }
    }

    #[test]
    fn next_word_decides_only_with_the_apps_text() {
        let e = &mut contraction_engine();
        for lag in [0, 1] {
            assert_eq!(app(e, Some(lag), "so its a good "), "so it's a good ");
            assert_eq!(app(e, Some(lag), "Lets go "), "Let's go ");
            assert_eq!(app(e, Some(lag), "so well see "), "so we'll see ");
            assert_eq!(app(e, Some(lag), "its good its own "), "its good its own ");
        }
        assert_eq!(app(e, None, "so its a good "), "so its a good ");
        // two commits behind: not enough to be sure
        assert_eq!(app(e, Some(2), "so its a good "), "so its a good ");
        // only Space decides
        assert_eq!(app(e, Some(0), "so its a, "), "so its a, ");
    }

    #[test]
    fn backspace_restores_and_is_not_learned() {
        let e = &mut contraction_engine();
        assert_eq!(app(e, Some(0), "so i <"), "so i ");
        assert_eq!(app(e, Some(0), "dont <"), "dont ");
        assert_eq!(app(e, Some(0), "dont,<"), "dont,");
        assert_eq!(app(e, Some(0), "so its a <"), "so its a ");
        assert_eq!(app(e, Some(1), "so its a <"), "so its a ");
        // declined for this field
        assert_eq!(app(e, Some(0), "i <i dont <dont "), "i i dont dont ");
        assert_eq!(app(e, Some(0), "its a <its a "), "its a its a ");
        // and back in the next one
        assert_eq!(app(e, Some(0), "i dont "), "I don't ");
    }

    #[test]
    fn an_i_taken_back_once_is_over_with_the_next_word() {
        let e = &mut contraction_engine();
        for lag in [0, 1] {
            assert_eq!(app(e, Some(lag), "ok i <so i think i can "), "ok i so I think I can ");
            assert_eq!(app(e, Some(lag), "ok i'm <so i'm "), "ok i'm so I'm ");
        }
        // meant twice in a row, and other words stay declined for this field
        assert_eq!(app(e, Some(0), "ok i <i "), "ok i i ");
        assert_eq!(app(e, Some(0), "dont <so dont "), "dont so dont ");
    }

    #[test]
    fn i_is_left_alone_inside_tokens() {
        let e = &mut contraction_engine();
        for keys in ["i.e. ", "x/i ", "a-i ", "i.", "i: ", "v.i ", "example.i "] {
            let got = app(e, Some(0), keys);
            assert_eq!(got, keys, "{:?}", keys);
        }
        assert_eq!(app(e, Some(0), "so is i. "), "so is I. ");
        assert_eq!(app(e, Some(0), "so is i. <"), "so is i. ");
        assert_eq!(app(e, Some(0), "(i think "), "(I think ");
    }

    #[test]
    fn strip_offers_the_other_form() {
        let mut e = contraction_engine();
        for (typed, other) in [("its", "it's"), ("Its", "It's"), ("it's", "its"), ("well", "we'll"),
                               ("ill", "I'll"), ("id", "I'd"), ("shell", "she'll"), ("Lets", "Let's")] {
            let mut t = Tracker::new();
            type_str(&mut t, &e, typed);
            let s = t.strip(&e, true, None);
            assert!(s.contains(&Some(Pick::Word(other.into()))), "{} {:?}", typed, s);
            let ed = t.pick(&Pick::Word(other.into()), &mut e).unwrap();
            assert_eq!((ed.deleted.as_str(), ed.insert), (typed, format!("{} ", other)));
        }
    }

    #[test]
    fn switches() {
        let e = &mut contraction_engine();
        e.fix_contractions = false;
        assert_eq!(app(e, Some(0), "so i dont its a cant "), "so I dont its a cant ");
        e.fix_i = false;
        assert_eq!(app(e, Some(0), "so i dont i'm "), "so i dont i'm ");
        assert_eq!(app(e, Some(0), "so is i. "), "so is i. ");
        e.fix_contractions = true;
        assert_eq!(app(e, Some(0), "so i dont its a "), "so i don't it's a ");
    }

    #[test]
    fn capital_i_without_autocorrect() {
        let mut e = contraction_engine();
        let mut t = Tracker::new();
        let mut keys = |t: &mut Tracker, s: &str| s.chars()
            .filter_map(|c| t.on_text(&c.to_string(), &e, false, None)).collect::<Vec<_>>();
        let ed = keys(&mut t, "so i dont teh ");
        assert_eq!(ed.iter().map(|x| x.insert.as_str()).collect::<Vec<_>>(), ["I "]);
        keys(&mut t, "i ");
        assert_eq!(t.on_erase(&mut e).map(|x| x.insert), Some("i ".into()));
    }

    #[test]
    fn a_field_that_upper_cases_is_not_one_behind() {
        // the report "TEH" already holds our 'h': gluing it gave "TEHh"
        let e = engine();
        let mut t = Tracker::new();
        type_str(&mut t, &e, "teh");
        assert!(!t.follow("TEH", How::default()));
        assert_eq!(t.word(), "teh");
    }

    #[test]
    fn rescue_only_inserts() {
        let mut e = engine();
        let mut t = Tracker::new();
        assert_eq!(t.pick(&Pick::Rescue("the ".into()), &mut e),
            Some(Edit { delete_bytes: 0, insert: "the ".into(), deleted: String::new() }));
        assert_eq!(Pick::Rescue("the ".into()).label(), "the");
    }
}
