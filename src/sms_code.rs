/* SPDX-License-Identifier: GPL-3.0-or-later */

//! squeekboard-omamobile: a sign-in code from an SMS, above the keys.
//!
//! `omamobile-sms-code` (omamobile-shell) finds the code and writes
//! `$XDG_RUNTIME_DIR/omamobile-sms-code/offer`. Here it becomes the first
//! button of the suggestion strip while a text field has the focus. A tap
//! types it into that field, once, and removes the file.
//!
//! Never on the lock screen: each field that gets the focus starts without a
//! code, and shows one only after `omarchy-shell lock isLocked` has answered
//! "false" for it. No answer, or another one, is no code. A lock takes the
//! focus away from every field, so an old "false" doesn't outlive it.
//!
//! While the screen is recorded (`omamobile-screenrecord/filming`) the button
//! has no digits, and the keys of a password field don't light up.
//!
//! The code goes to no log, no word list and no text memory.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::autocorrect::engine::{Pick, Strip};
use crate::submission::Submission;

const MAX_BYTES: u64 = 1024;
/// A code is offered no longer than this
const MAX_SECONDS: u64 = 180;
/// How often the clock is read while there is a code. One timer until its end
/// would stand still while the phone sleeps, and show it for longer.
const CLOCK: Duration = Duration::from_secs(2);
/// The question about the lock: how often, when there is no answer
const TRIES: u32 = 5;
const RETRY: Duration = Duration::from_secs(2);

/// The button on the strip. Its Debug shows no code.
#[derive(Clone, PartialEq)]
pub struct Code { text: String, id: i64, filmed: bool }

impl fmt::Debug for Code {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { write!(f, "a code") }
}

impl Code {
    #[cfg(test)]
    pub fn made_up() -> Code { Code { text: "1".into(), id: 1, filmed: false } }

    pub fn label(&self) -> String {
        if self.filmed { "Code from SMS".into() } else { format!("Code {}", self.text) }
    }
    pub fn text(&self) -> &str { &self.text }
}

#[derive(serde::Deserialize)]
struct Offer { code: String, expires: u64, id: i64 }

fn parse(bytes: &[u8], now: u64) -> Option<Offer> {
    // (JSON is YAML)
    let o: Offer = serde_yaml::from_slice(bytes).ok()?;
    let sound = (4..=10).contains(&o.code.len()) && o.code.bytes().all(|b| b.is_ascii_alphanumeric());
    if sound && o.expires > now && o.expires - now <= MAX_SECONDS { Some(o) } else { None }
}

fn read(path: &Path, now: u64) -> Option<Offer> {
    // (of the link itself, if it is one)
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES { return None; }
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(MAX_BYTES).read_to_end(&mut bytes).ok()?;
    parse(&bytes, now)
}

fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

fn runtime(name: &str) -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(|d| Path::new(&d).join(name))
}
fn offer_path() -> Option<PathBuf> { runtime("omamobile-sms-code/offer") }

/// The screen is being recorded: the file is there from before the recorder
/// starts until it has ended
pub fn filmed() -> bool { runtime("omamobile-screenrecord/filming").map(|p| p.exists()).unwrap_or(false) }

/// What is offered, and whether the field in focus may show it
#[derive(Default)]
pub struct Codes {
    offer: Option<Offer>,
    /// The field (its activation) for which the phone said it is unlocked
    unlocked_in: Option<u32>,
    /// The field for which it was asked, and how often
    asked: Option<(u32, u32)>,
}

impl Codes {
    /// Something changed. True: ask whether the phone is locked, for this field.
    fn look(&mut self, offer: Option<Offer>, field: Option<u32>) -> bool {
        self.offer = offer;
        if self.unlocked_in != field { self.unlocked_in = None; }
        let field = match (&self.offer, field) {
            (Some(_), Some(f)) => f,
            _ => { self.asked = None; self.unlocked_in = None; return false; },
        };
        if self.unlocked_in.is_some() || self.asked.map(|(f, _)| f == field).unwrap_or(false) { return false; }
        self.asked = Some((field, 1));
        true
    }

    /// The answer for a field. True: ask again in a while.
    fn answer(&mut self, asked_for: u32, unlocked: bool, field: Option<u32>) -> bool {
        let tries = match self.asked { Some((f, n)) if f == asked_for && Some(f) == field => n, _ => return false };
        if unlocked { self.unlocked_in = field; return false; }
        self.asked = Some((asked_for, tries + 1));
        tries < TRIES
    }

    /// The button for this field
    pub fn pick(&self, field: Option<u32>) -> Option<Pick> { self.pick_at(field, now(), filmed()) }

    fn pick_at(&self, field: Option<u32>, now: u64, filmed: bool) -> Option<Pick> {
        match &self.offer {
            Some(o) if field.is_some() && self.unlocked_in == field && o.expires > now && o.expires - now <= MAX_SECONDS =>
                Some(Pick::Code(Code { text: o.code.clone(), id: o.id, filmed })),
            _ => None,
        }
    }

    /// The button was tapped: the code to type, if it is still the one offered
    pub fn take(&mut self, code: &Code, field: Option<u32>) -> Option<String> {
        let path = offer_path()?;
        self.take_from(&path, code, field, now())
    }

    fn take_from(&mut self, path: &Path, code: &Code, field: Option<u32>, now: u64) -> Option<String> {
        self.pick_at(field, now, false)?;
        let same = |o: &Offer| o.id == code.id && o.code == code.text;
        if !self.offer.as_ref().map(same).unwrap_or(false) || !read(path, now).as_ref().map(same).unwrap_or(false) { return None; }
        self.offer = None;
        let _ = std::fs::remove_file(path);
        Some(code.text.clone())
    }
}

/// The code comes first; the word that Space commits stays in the middle.
pub fn place(strip: Strip, code: Option<Pick>) -> Strip {
    if code.is_none() { return strip; }
    let [left, middle, right] = strip;
    [code, middle, left.or(right)]
}

/// "false", and nothing else, is an unlocked phone
fn says_unlocked(success: bool, out: &str) -> bool { success && out.trim() == "false" }

thread_local! {
    static WATCHING: Cell<bool> = const { Cell::new(false) };
    static KEYBOARD: RefCell<Option<Rc<RefCell<Submission>>>> = const { RefCell::new(None) };
}

pub(crate) fn keyboard() -> Option<Rc<RefCell<Submission>>> { KEYBOARD.with(|k| k.borrow().clone()) }

/// Another field has the focus, or none: look once the events are handled
pub fn field_changed() {
    if keyboard().is_some() {
        glib::source::idle_add_local_full(glib::Priority::HIGH, || { crate::comma_menu::hide(); look(); crate::copied::look(); glib::ControlFlow::Break });
    }
}

fn look() {
    let keyboard = match keyboard() { Some(k) => k, None => return };
    let offer = offer_path().and_then(|p| read(&p, now()));
    let mut s = match keyboard.try_borrow_mut() {
        Ok(s) => s,
        Err(_) => { glib::timeout_add_local_once(Duration::from_millis(20), look); return; },
    };
    let field = s.field();
    let some = offer.is_some();
    let ask = s.codes.look(offer, field);
    s.show_code();
    drop(s);
    if some && !WATCHING.with(|w| w.replace(true)) {
        glib::timeout_add_local_once(CLOCK, || { WATCHING.with(|w| w.set(false)); look(); });
    }
    if let (true, Some(f)) = (ask, field) { ask_lock(f); }
}

/// Runs `then` if the lock answers that it is open. No answer, or another
/// one: nothing.
pub(crate) fn if_unlocked(then: impl FnOnce() + 'static) {
    ask(move |unlocked| if unlocked { then() });
}

fn ask(then: impl FnOnce(bool) + 'static) {
    let argv: [&std::ffi::OsStr; 5] = ["timeout".as_ref(), "2".as_ref(), "omarchy-shell".as_ref(), "lock".as_ref(), "isLocked".as_ref()];
    let p = match gio::Subprocess::newv(&argv, gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE) {
        Ok(p) => p,
        Err(_) => return then(false),
    };
    let q = p.clone();
    p.communicate_utf8_async(None, gio::Cancellable::NONE, move |r| {
        then(matches!(&r, Ok((Some(out), _)) if says_unlocked(q.is_successful(), out)));
    });
}

fn ask_lock(asked_for: u32) {
    ask(move |unlocked| {
        let keyboard = match keyboard() { Some(k) => k, None => return };
        let again = match keyboard.try_borrow_mut() {
            Ok(mut s) => {
                let field = s.field();
                let again = s.codes.answer(asked_for, unlocked, field);
                s.show_code();
                again
            },
            Err(_) => true,
        };
        if again { glib::timeout_add_local_once(RETRY, move || ask_again(asked_for)); }
    });
}

fn ask_again(asked_for: u32) {
    let still = keyboard().and_then(|k| k.try_borrow().ok().map(|s| s.field() == Some(asked_for) && s.codes.offer.is_some())).unwrap_or(false);
    if still { ask_lock(asked_for); }
}

/// Follows the two files. Their folders are made here, so that they can be
/// watched before the first code and the first recording.
pub fn start(keyboard: Rc<RefCell<Submission>>) {
    use gio::prelude::*;
    use std::os::unix::fs::DirBuilderExt;
    KEYBOARD.with(|k| *k.borrow_mut() = Some(keyboard));
    crate::copied::start();
    for name in ["omamobile-sms-code", "omamobile-screenrecord"] {
        let dir = match runtime(name) { Some(d) => d, None => return };
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
        if let Ok(m) = gio::File::for_path(&dir).monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE) {
            m.connect_changed(|_, _, _, _| look());
            std::mem::forget(m);        // for as long as the keyboard runs
        }
    }
    look();
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;
    fn json(code: &str, expires: u64, id: i64) -> String { format!(r#"{{"code": "{}", "expires": {}, "id": {}}}"#, code, expires, id) }
    fn offer(code: &str, id: i64) -> Option<Offer> { parse(json(code, NOW + 100, id).as_bytes(), NOW) }
    fn code(p: Option<Pick>) -> Code { match p { Some(Pick::Code(c)) => c, p => panic!("no code: {:?}", p) } }

    #[test]
    fn trusts_nothing_in_the_file() {
        assert!(offer("123456", 7).is_some());
        assert!(offer("A7k9Q", 7).is_some());
        for bad in ["123", "12345678901", "12 456", "123-456", "", "１２３４", "12\\n34"] { assert!(offer(bad, 7).is_none(), "{:?}", bad); }
        assert!(parse(json("123456", NOW, 7).as_bytes(), NOW).is_none(), "over");
        assert!(parse(json("123456", NOW + 180, 7).as_bytes(), NOW).is_some());
        assert!(parse(json("123456", NOW + 181, 7).as_bytes(), NOW).is_none(), "too far ahead");
        for bad in ["", "{", "[]", "123456", r#"{"code": "123456"}"#, r#"{"code": ["1234"], "expires": 1800000100, "id": 1}"#, "\u{0}"] {
            assert!(parse(bad.as_bytes(), NOW).is_none(), "{:?}", bad);
        }
    }

    #[test]
    fn reads_only_a_small_plain_file() {
        let d = std::env::temp_dir().join(format!("squeek-sms-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("offer");
        assert!(read(&p, NOW).is_none(), "missing");
        std::fs::write(&p, json("123456", NOW + 9, 1)).unwrap();
        assert!(read(&p, NOW).is_some());
        std::os::unix::fs::symlink(&p, d.join("link")).unwrap();
        assert!(read(&d.join("link"), NOW).is_none(), "a link");
        assert!(read(&d, NOW).is_none(), "a folder");
        std::fs::write(&p, json("123456", NOW + 9, 1) + &" ".repeat(1024)).unwrap();
        assert!(read(&p, NOW).is_none(), "too long");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn only_after_the_phone_said_unlocked_and_only_in_that_field() {
        assert!(says_unlocked(true, "false\n"));
        for (ok, out) in [(true, "true\n"), (false, "false\n"), (true, ""), (true, "null"), (false, ""), (true, "false true")] {
            assert!(!says_unlocked(ok, out), "{} {:?}", ok, out);
        }
        let mut c = Codes::default();
        assert!(!c.look(offer("123456", 1), None), "no field: nothing to ask");
        assert!(c.look(offer("123456", 1), Some(3)));
        assert!(c.pick_at(Some(3), NOW, false).is_none(), "not before the answer");
        assert!(!c.look(offer("123456", 1), Some(3)), "asked once");
        assert!(!c.answer(3, true, Some(3)));
        assert_eq!(code(c.pick_at(Some(3), NOW, false)).label(), "Code 123456");
        assert!(c.pick_at(Some(3), NOW + 100, false).is_none(), "over by our own clock, also after a sleep");
        assert!(c.pick_at(Some(3), NOW - 500, false).is_none(), "the clock was set back: more than 180 s ahead");
        // the lock: its password field is another field
        assert!(c.look(offer("123456", 1), Some(4)));
        assert!(c.pick_at(Some(4), NOW, false).is_none());
        assert!(c.answer(4, false, Some(4)), "locked: ask again in a while");
        assert!(c.pick_at(Some(4), NOW, false).is_none());
        // unlocked: the app's field has the focus again
        assert!(c.look(offer("123456", 1), Some(5)));
        assert!(!c.answer(4, true, Some(5)), "an answer for the field before it");
        assert!(c.pick_at(Some(5), NOW, false).is_none());
        c.answer(5, true, Some(5));
        assert!(c.pick_at(Some(5), NOW, false).is_some());
        // no field, then the same number again never happens; no field shows nothing
        assert!(!c.look(offer("123456", 1), None));
        assert!(c.pick_at(None, NOW, false).is_none() && c.pick_at(Some(5), NOW, false).is_none());
    }

    #[test]
    fn a_shell_that_does_not_answer_is_asked_a_few_times() {
        let mut c = Codes::default();
        c.look(offer("123456", 1), Some(1));
        assert_eq!((0..9).take_while(|_| c.answer(1, false, Some(1))).count(), TRIES as usize - 1);
        assert!(c.pick_at(Some(1), NOW, false).is_none());
        let mut c = Codes::default();
        c.look(offer("123456", 1), Some(1));
        c.answer(1, false, Some(1));
        c.answer(1, true, Some(1));
        assert!(c.pick_at(Some(1), NOW, false).is_some(), "the shell is back");
    }

    #[test]
    fn a_tap_types_it_once_and_leaves_a_newer_one() {
        let d = std::env::temp_dir().join(format!("squeek-sms-take-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("offer");
        let mut c = Codes::default();
        let put = |code: &str, id| std::fs::write(&p, json(code, NOW + 100, id)).unwrap();
        put("123456", 1);
        c.look(offer("123456", 1), Some(1));
        c.answer(1, true, Some(1));
        let shown = code(c.pick_at(Some(1), NOW, false));
        assert!(c.take_from(&p, &shown, Some(2), NOW).is_none(), "another field");
        assert!(c.take_from(&p, &shown, None, NOW).is_none(), "no field");
        put("654321", 2);
        assert!(c.take_from(&p, &shown, Some(1), NOW).is_none(), "a newer code came");
        assert!(p.exists(), "and it stays");
        put("123456", 1);
        assert_eq!(c.take_from(&p, &shown, Some(1), NOW).as_deref(), Some("123456"));
        assert!(!p.exists());
        put("123456", 1);
        assert!(c.take_from(&p, &shown, Some(1), NOW).is_none(), "once");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn first_on_the_strip_and_without_digits_in_a_video() {
        let mut c = Codes::default();
        c.look(offer("123456", 1), Some(1));
        c.answer(1, true, Some(1));
        let word = |w: &str| Some(Pick::Word(w.into()));
        let teh = Some(Pick::Verbatim("teh".into()));
        let s = place([teh.clone(), word("the"), word("tech")], c.pick_at(Some(1), NOW, false));
        assert!(matches!(s[0], Some(Pick::Code(_))));
        assert_eq!((&s[1], &s[2]), (&word("the"), &teh), "Space's word in the middle, the typed one still there");
        let s = place([None, None, None], c.pick_at(Some(1), NOW, true));
        assert_eq!(s[0].as_ref().unwrap().label(), "Code from SMS");
        assert_eq!(place([None, word("a"), None], None), [None, word("a"), None]);
        assert!(!format!("{:?}", s).contains("123456"), "not in a debug print");
    }
}
