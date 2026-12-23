/* SPDX-License-Identifier: GPL-3.0-or-later */

//! squeekboard-omamobile: the text copied last, above the keys, for a few minutes.
//!
//! `wl-paste --watch` only says that something was copied. The text is read when
//! a text field has the focus and the lock said that it is open, stays in memory
//! while it is offered, and goes to no file, log, word list or text memory.
//!
//! Never a copy that is marked as a password, never in a password field. A copy
//! that merely looks like one is offered without showing it.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gio::prelude::*;

use crate::autocorrect::engine::{Pick, Strip};
use crate::sms_code::{filmed, if_unlocked, keyboard};

const OFFER_SECONDS: u64 = 180;
/// Longer ones are for the clipboard list. (A Wayland message ends at 4096.)
const MAX_BYTES: usize = 2000;
const LABEL_LETTERS: usize = 14;
const CLOCK: Duration = Duration::from_secs(10);

#[derive(Clone, PartialEq)]
pub struct Copied { text: String, covered: bool }

impl fmt::Debug for Copied {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { write!(f, "a copied text") }
}

impl Copied {
    pub fn label(&self) -> String {
        if self.covered { return "\u{1f4cb} Copied text".into(); }
        let short: String = self.text.trim_start().chars().take(LABEL_LETTERS).collect();
        let more = if self.text.trim_start().chars().count() > LABEL_LETTERS { "\u{2026}" } else { "" };
        format!("\u{1f4cb} {}{}", short.trim_end(), more)
    }
    pub fn text(&self) -> &str { &self.text }
}

fn looks_like_a_password(t: &str) -> bool {
    let kinds = [t.chars().any(|c| c.is_lowercase()), t.chars().any(|c| c.is_uppercase()), t.chars().any(|c| c.is_ascii_digit()), t.chars().any(|c| !c.is_alphanumeric())];
    (6..=128).contains(&t.chars().count()) && !t.contains(char::is_whitespace) && !t.contains("://") && kinds.iter().filter(|k| **k).count() >= 3
}

/// What may be offered: one line. (A line break would send a message or run a command.)
fn usable(bytes: &[u8]) -> Option<String> {
    let t = std::str::from_utf8(bytes).ok()?.trim_end();
    if t.trim().is_empty() || t.len() > MAX_BYTES || t.chars().any(char::is_control) { None } else { Some(t.to_string()) }
}

#[derive(Default)]
pub struct Clip {
    /// When it was copied
    at: Option<u64>,
    text: Option<String>,
    /// The field (its activation) for which the phone said it is unlocked
    unlocked_in: Option<u32>,
}

impl Clip {
    fn fresh(&self, now: u64) -> bool { self.at.map(|a| a <= now && now - a < OFFER_SECONDS).unwrap_or(false) }

    pub fn pick(&self, field: Option<u32>) -> Option<Pick> { self.pick_at(field, now(), filmed()) }

    fn pick_at(&self, field: Option<u32>, now: u64, filmed: bool) -> Option<Pick> {
        if field.is_none() || self.unlocked_in != field || !self.fresh(now) { return None; }
        self.text.as_ref().map(|t| Pick::Copied(Copied { text: t.clone(), covered: filmed || looks_like_a_password(t) }))
    }

    /// It was pasted, or is over
    pub fn forget(&mut self) { *self = Clip::default(); }
}

/// Where no word is being typed, the copied text comes first
pub fn place(strip: Strip, copied: Option<Pick>) -> Strip {
    if copied.is_none() || strip.iter().flatten().any(|p| !matches!(p, Pick::Next(_))) { return strip; }
    let [left, middle, right] = strip;
    [copied, middle, left.or(right)]
}

fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

thread_local! {
    static WATCHER: RefCell<Option<gio::Subprocess>> = const { RefCell::new(None) };
    static RUNS: Cell<u32> = const { Cell::new(0) };
    static CLOCK_RUNS: Cell<bool> = const { Cell::new(false) };
}

/// Another field has the focus, or something was copied
pub fn look() {
    let keyboard = match keyboard() { Some(k) => k, None => return };
    let (field, at) = match keyboard.try_borrow_mut() {
        Ok(mut s) => {
            if s.clip.at.is_some() && !s.clip.fresh(now()) { s.clip.forget(); }
            s.show_code();
            match (s.field(), s.clip.at) {
                (Some(f), Some(at)) if !s.is_secret_field() && s.clip.unlocked_in != Some(f) => (f, at),
                _ => return,
            }
        },
        Err(_) => { glib::timeout_add_local_once(Duration::from_millis(20), look); return; },
    };
    if_unlocked(move || {
        let known = keyboard.try_borrow().map(|s| s.clip.text.clone()).unwrap_or(None);
        let show = move |text: Option<String>| {
            if let Ok(mut s) = keyboard.try_borrow_mut() {
                // (something else was copied meanwhile, or the focus moved)
                if s.clip.at != Some(at) || s.field() != Some(field) || s.is_secret_field() { return; }
                if text.is_none() { s.clip.forget(); return; }
                s.clip.text = text;
                s.clip.unlocked_in = Some(field);
                s.show_code();
            }
            tick();
        };
        match known { Some(t) => show(Some(t)), None => read(show) }
    });
}

/// Takes the button away when its time is over
fn tick() {
    if CLOCK_RUNS.with(|c| c.replace(true)) { return; }
    glib::timeout_add_local_once(CLOCK, || {
        CLOCK_RUNS.with(|c| c.set(false));
        let again = keyboard().map(|k| match k.try_borrow_mut() {
            Ok(mut s) => {
                if !s.clip.fresh(now()) { s.clip.forget(); s.show_code(); }
                s.clip.text.is_some()
            },
            Err(_) => true,
        }).unwrap_or(false);
        if again { tick(); }
    });
}

fn read(then: impl FnOnce(Option<String>) + 'static) {
    let script = "wl-paste --list-types | grep -qx x-kde-passwordManagerHint && exit 1; wl-paste --no-newline --type text | head -c 2001";
    let argv: [&std::ffi::OsStr; 5] = ["timeout".as_ref(), "2".as_ref(), "sh".as_ref(), "-c".as_ref(), script.as_ref()];
    let p = match gio::Subprocess::newv(&argv, gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE) { Ok(p) => p, Err(_) => return };
    let q = p.clone();
    p.communicate_async(None, gio::Cancellable::NONE, move |r| {
        then(match r { Ok((Some(out), _)) if q.is_successful() => usable(&out), _ => None });
    });
}

fn said(line: &str) {
    if let Some(k) = keyboard() {
        match k.try_borrow_mut() {
            Ok(mut s) => {
                s.clip.forget();
                if line == "data" { s.clip.at = Some(now()); }
                s.show_code();
            },
            Err(_) => { let line = line.to_string(); glib::timeout_add_local_once(Duration::from_millis(20), move || said(&line)); return; },
        }
    }
    look();
}

fn listen(lines: gio::DataInputStream, since: std::time::Instant) {
    let l = lines.clone();
    lines.read_line_utf8_async(glib::Priority::DEFAULT, gio::Cancellable::NONE, move |r| {
        match r {
            Ok(Some(line)) => {
                // (what is on the clipboard when the watch starts was copied who knows when)
                if since.elapsed() > Duration::from_secs(2) { said(line.trim()); }
                listen(l, since);
            },
            _ => {
                let ours = WATCHER.with(|w| w.borrow_mut().take()).is_some();
                // it ended by itself: again in a while, not for ever
                if ours && RUNS.with(|r| { r.set(r.get() + 1); r.get() }) < 5 { glib::timeout_add_seconds_local_once(30, watch); }
            },
        }
    });
}

fn watch() {
    if WATCHER.with(|w| w.borrow().is_some()) || !crate::drawing::wanted("copied-text", false) { return; }
    let argv: Vec<&std::ffi::OsStr> = ["setpriv", "--pdeathsig", "TERM", "wl-paste", "--type", "text", "--watch", "sh", "-c", "echo \"${CLIPBOARD_STATE:-none}\""].iter().map(|s| s.as_ref()).collect();
    let p = match gio::Subprocess::newv(&argv, gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE) { Ok(p) => p, Err(_) => return };
    if let Some(out) = p.stdout_pipe() { listen(gio::DataInputStream::new(&out), std::time::Instant::now()); }
    WATCHER.with(|w| *w.borrow_mut() = Some(p));
}

pub fn start() {
    let schema = match gio::SettingsSchemaSource::default().and_then(|s| s.lookup("sm.puri.Squeekboard", true)) { Some(s) => s, None => return };
    if !schema.has_key("copied-text") { return; }
    let settings = gio::Settings::new("sm.puri.Squeekboard");
    settings.connect_changed(Some("copied-text"), |s, k| {
        if s.boolean(k) { RUNS.with(|r| r.set(0)); watch(); return; }
        if let Some(p) = WATCHER.with(|w| w.borrow_mut().take()) { p.send_signal(15); }
        if let Some(k) = keyboard() { if let Ok(mut s) = k.try_borrow_mut() { s.clip.forget(); s.show_code(); } }
    });
    let _ = settings.boolean("copied-text");
    std::mem::forget(settings);     // for as long as the keyboard runs
    watch();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_line_of_text() {
        assert_eq!(usable(b"ok so\n").as_deref(), Some("ok so"));
        for bad in [&b"rm -rf x\nls"[..], b"", b"  \n", b"\xff\xfe", b"a\x1b[0m"] { assert_eq!(usable(bad), None); }
        assert_eq!(usable(&vec![b'a'; 2001]), None);
    }

    #[test]
    fn offered_for_a_while_in_an_unlocked_field() {
        let c = Clip { at: Some(1000), text: Some("ok so".into()), unlocked_in: Some(7) };
        assert!(c.pick_at(Some(7), 1000 + OFFER_SECONDS - 1, false).is_some());
        assert!(c.pick_at(Some(7), 1000 + OFFER_SECONDS, false).is_none(), "over");
        assert!(c.pick_at(Some(7), 900, false).is_none(), "the clock went back");
        assert!(c.pick_at(Some(8), 1001, false).is_none(), "another field was not asked for");
        assert!(c.pick_at(None, 1001, false).is_none());
    }

    #[test]
    fn covered_when_it_may_be_a_password() {
        let label = |t: &str, filmed| match (Clip { at: Some(1), text: Some(t.into()), unlocked_in: Some(1) }).pick_at(Some(1), 2, filmed) { Some(p) => p.label(), None => panic!() };
        for hidden in ["xK9#vQ2pLm", "Tr0ub4dor&3"] { assert!(!label(hidden, false).contains(&hidden[..3]), "{}", hidden); }
        assert_eq!(label("see you at the station", false), "\u{1f4cb} see you at the\u{2026}");
        assert!(label("https://Example.org/a1", false).contains("https"));
        assert!(!label("ok so", true).contains("ok"), "recorded");
        assert_eq!(format!("{:?}", Copied { text: "ok".into(), covered: false }), "a copied text");
    }

    #[test]
    fn makes_room_for_words() {
        let c = || Some(Pick::Copied(Copied { text: "ok".into(), covered: false }));
        assert_eq!(place([None, None, None], c())[0], c());
        assert_eq!(place([None, Some(Pick::Next("you".into())), None], c())[0], c());
        let typing = || [Some(Pick::Verbatim("wierd".into())), Some(Pick::Word("weird".into())), None];
        assert_eq!(place(typing(), c()), typing());
    }
}
