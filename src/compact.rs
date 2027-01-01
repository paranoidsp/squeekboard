/* SPDX-License-Identifier: GPL-3.0-or-later */

//! squeekboard-omamobile: the compact keyboard, one low row around a large key
//! for dictation.
//!
//! The key "Mini" of the full keyboard puts it there, the keyboard sign at its
//! left end takes it away again, and gsettings `compact` remembers it. Never
//! for passwords, PINs and numbers, and never without a text field that says
//! what it is: there it is always the full keyboard.
//!
//! The dictation key sends the same keysym as the Mic key of the full keyboard
//! (XF86Dictate), so what starts and stops the dictation is said in one place,
//! omamobile-shell's hypr/phone.lua. Here it is only shown how far voxtype is,
//! from its state file. No recording is ever read or started here.

use std::cell::RefCell;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::imservice::{ContentHint, ContentPurpose};

/// How tall the row is, in logical pixels
pub const HEIGHT: u32 = 66;

/// The names of its keys in data/keyboards/compact
pub const MIC: &[u8] = b"mic-big";
pub const INTERRUPT: &[u8] = b"ctrl-c";

fn settings() -> Option<gio::Settings> {
    let schema = gio::SettingsSchemaSource::default()?.lookup("sm.puri.Squeekboard", true)?;
    if schema.has_key("compact") { Some(gio::Settings::new("sm.puri.Squeekboard")) } else { None }
}

/// Did the owner choose it? (an older schema has no key)
pub fn chosen() -> bool {
    use gio::prelude::SettingsExt;
    !cfg!(test) && settings().map(|s| s.boolean("compact")).unwrap_or(false)
}

pub fn choose(compact: bool) {
    use gio::prelude::SettingsExt;
    if let Some(s) = settings() { let _ = s.set_boolean("compact", compact); }
}

/// In this text field?
pub fn fits(hint: ContentHint, purpose: ContentPurpose) -> bool {
    use crate::imservice::ContentPurpose::*;
    !hint.intersects(ContentHint::HIDDEN_TEXT | ContentHint::SENSITIVE_DATA)
        && matches!(purpose, Normal | Alpha | Name | Url | Email | Terminal)
}

/// The folder of data/keyboards with its keys
pub fn keyboard(purpose: ContentPurpose) -> &'static str {
    if purpose == ContentPurpose::Terminal { "compact-terminal" } else { "compact" }
}

/// What voxtype says of itself
#[derive(Clone, Copy, Debug, PartialEq)]
enum Voxtype {
    /// It does not run: ordinary, it is started when it is wanted
    Off,
    Idle,
    Recording,
    Writing,
}

/// What the dictation key shows
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mic {
    Ready,
    /// Pressed, but nothing listens yet: words said now are lost
    Starting,
    Listening,
    Writing,
    /// Nothing came of the press
    NoAnswer,
}

/// This long after a press voxtype has to listen
const STARTS_WITHIN: Duration = Duration::from_secs(4);
/// ... and this long it is said that it did not
const TELLS_FOR: Duration = Duration::from_secs(5);
const LOOKS: Duration = Duration::from_millis(100);

impl Mic {
    fn of(voxtype: Voxtype, pressed: Option<Duration>) -> Mic {
        match (voxtype, pressed) {
            (Voxtype::Recording, _) => Mic::Listening,
            (Voxtype::Writing, _) => Mic::Writing,
            (_, Some(d)) if d < STARTS_WITHIN => Mic::Starting,
            (_, Some(d)) if d < STARTS_WITHIN + TELLS_FOR => Mic::NoAnswer,
            _ => Mic::Ready,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mic::Ready => "\u{f036c} Speak",
            Mic::Starting => "Wait \u{2026}",
            Mic::Listening => "\u{f036c} Listening",
            Mic::Writing => "Writing \u{2026}",
            Mic::NoAnswer => "\u{f036d} Voice is off",
        }
    }
}

fn read(state: Option<&str>, alive: bool) -> Voxtype {
    match state.map(str::trim) {
        _ if !alive => Voxtype::Off,
        Some("recording") | Some("streaming") => Voxtype::Recording,
        Some("transcribing") => Voxtype::Writing,
        Some(_) => Voxtype::Idle,
        None => Voxtype::Off,
    }
}

fn folder() -> Option<PathBuf> { std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("voxtype")) }

fn voxtype() -> Voxtype {
    let folder = match folder() { Some(f) => f, None => return Voxtype::Off };
    let state = std::fs::read_to_string(folder.join("state")).ok();
    // (one that was killed leaves its last word behind)
    let alive = std::fs::read_to_string(folder.join("pid")).ok()
        .map(|p| p.trim().parse::<u32>().map(|p| std::path::Path::new("/proc").join(p.to_string()).exists()).unwrap_or(true))
        .unwrap_or(true);
    read(state.as_deref(), alive)
}

struct Watch {
    /// The compact keyboard is the one on screen
    shown: bool,
    voxtype: Voxtype,
    pressed: Option<Instant>,
    said: Mic,
    monitor: Option<gio::FileMonitor>,
    looking: bool,
}

thread_local! {
    static WATCH: RefCell<Watch> = RefCell::new(Watch { shown: false, voxtype: Voxtype::Off, pressed: None, said: Mic::Ready, monitor: None, looking: false });
}

/// What the dictation key says now
pub fn mic() -> Mic { WATCH.with(|w| w.borrow().said) }

/// This keyboard came on screen, or another one, or none
pub fn shown(compact: bool) {
    let changed = WATCH.with(|w| {
        let mut w = w.borrow_mut();
        let changed = w.shown != compact;
        w.shown = compact;
        if !compact { w.monitor = None; w.pressed = None; }
        changed
    });
    if compact && changed { look(); }
}

/// The dictation key went down (what it does is done elsewhere)
pub fn pressed() {
    WATCH.with(|w| {
        let mut w = w.borrow_mut();
        // while it listens or starts the press ends it
        w.pressed = match w.said { Mic::Ready | Mic::NoAnswer => Some(Instant::now()), _ => None };
    });
    look();
}

/// Reads the state and shows it. Voxtype's file tells of each change; only
/// between a press and the end of the dictation it is looked at now and then,
/// as a voxtype that starts makes its folder anew.
fn look() {
    use gio::prelude::{FileExt, FileMonitorExt};
    let now = voxtype();
    let (redraw, again) = WATCH.with(|w| {
        let mut w = w.borrow_mut();
        if !w.shown { w.looking = false; return (false, false); }
        w.voxtype = now;
        if matches!(now, Voxtype::Recording | Voxtype::Writing) { w.pressed = None; }
        if w.pressed.map(|p| p.elapsed() >= STARTS_WITHIN + TELLS_FOR).unwrap_or(false) { w.pressed = None; }
        let there = folder().map(|f| f.is_dir()).unwrap_or(false);
        if !there { w.monitor = None; }
        if there && w.monitor.is_none() {
            w.monitor = folder().and_then(|f| gio::File::for_path(f.join("state")).monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE).ok());
            if let Some(m) = &w.monitor { m.connect_changed(|_, _, _, _| look_soon()); }
        }
        let say = Mic::of(now, w.pressed.map(|p| p.elapsed()));
        let redraw = say != w.said;
        w.said = say;
        let again = (say != Mic::Ready) && !w.looking;
        if say == Mic::Ready { w.looking = false; }
        if again { w.looking = true; }
        (redraw, again)
    });
    if redraw { crate::drawing::redraw_last(); }
    if again { glib::timeout_add_local(LOOKS, || {
        look();
        if WATCH.with(|w| w.borrow().looking) { glib::ControlFlow::Continue } else { glib::ControlFlow::Break }
    }); }
}

fn look_soon() { glib::idle_add_local_once(look); }

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn never_for_a_password() {
        assert!(fits(ContentHint::NONE, ContentPurpose::Normal) && fits(ContentHint::NONE, ContentPurpose::Terminal));
        for p in [ContentPurpose::Password, ContentPurpose::Pin, ContentPurpose::Digits, ContentPurpose::Number, ContentPurpose::Phone] {
            assert!(!fits(ContentHint::NONE, p), "{:?}", p);
        }
        assert!(!fits(ContentHint::HIDDEN_TEXT, ContentPurpose::Normal) && !fits(ContentHint::SENSITIVE_DATA, ContentPurpose::Terminal));
    }

    #[test]
    fn listening_only_when_voxtype_says_so() {
        let ms = |n| Some(Duration::from_millis(n));
        assert_eq!(Mic::of(Voxtype::Off, None), Mic::Ready, "not running is ordinary");
        assert_eq!(Mic::of(Voxtype::Off, ms(700)), Mic::Starting);
        assert_eq!(Mic::of(Voxtype::Idle, ms(700)), Mic::Starting);
        assert_eq!(Mic::of(Voxtype::Recording, ms(900)), Mic::Listening);
        assert_eq!(Mic::of(Voxtype::Writing, None), Mic::Writing);
        assert_eq!(Mic::of(Voxtype::Off, ms(4500)), Mic::NoAnswer);
        assert_eq!(Mic::of(Voxtype::Off, ms(12000)), Mic::Ready);
    }

    #[test]
    fn what_the_state_file_says() {
        assert_eq!(read(Some("recording\n"), true), Voxtype::Recording);
        assert_eq!(read(Some("streaming"), true), Voxtype::Recording);
        assert_eq!(read(Some("idle"), true), Voxtype::Idle);
        assert_eq!(read(None, true), Voxtype::Off);
        assert_eq!(read(Some("recording"), false), Voxtype::Off, "a dead one listens to nobody");
    }
}
