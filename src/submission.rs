/*! Managing the state of text input in the application.
 * 
 * This is a library module.
 * 
 * It needs to combine text-input and virtual-keyboard protocols
 * to achieve a consistent view of the text-input state,
 * and to submit exactly what the user wanted.
 * 
 * It must also not get tripped up by sudden disappearances of interfaces.
 * 
 * The virtual-keyboard interface is always present.
 * 
 * The text-input interface may not be presented,
 * and, for simplicity, no further attempt to claim it is made.
 * 
 * The text-input interface may be enabled and disabled at arbitrary times,
 * and those events SHOULD NOT cause any lost events.
 * */

use std::collections::HashSet;
use std::ffi::CString;

use crate::erased::Erased;
use crate::vkeyboard::c::ZwpVirtualKeyboardV1;
use crate::action::Modifier;
use crate::imservice;
use crate::logging;
use crate::imservice::IMService;
use crate::keyboard::{ KeyCode, KeyStateId, Modifiers, PressType };
use crate::layout;
use crate::util::vec_remove;
use crate::vkeyboard;
use crate::vkeyboard::VirtualKeyboard;
use crate::autocorrect;
use crate::autocorrect::engine::{Engine, Pick, Strip};
use crate::autocorrect::tapped::Tapped;
use crate::autocorrect::tracker::{Careful, Edit, Expected, LineKey, Tracker, whole_word_before};

// traits
use std::iter::FromIterator;

/// Gathers stuff defined in C or called by C
pub mod c {
    use super::*;

    use crate::util::c::Wrapped;

    pub type Submission = Wrapped<super::Submission>;
    

    #[no_mangle]
    pub extern "C"
    fn submission_use_layout(
        submission: Submission,
        layout: *const layout::Layout,
        time: u32,
    ) {
        let submission = submission.clone_ref();
        let mut submission = submission.borrow_mut();
        let layout = unsafe { &*layout };
        submission.use_layout(&layout.shape, Timestamp(time));
    }

    #[no_mangle]
    pub extern "C"
    fn submission_hint_available(submission: Submission) -> u8 {
        let submission = submission.clone_ref();
        let submission = submission.borrow();
        let active = submission.imservice.as_ref()
            .map(|imservice| imservice.is_active());
        (Some(true) == active) as u8
    }

    /// Offer codes from messages from now on (sms_code.rs)
    #[no_mangle]
    pub extern "C"
    fn submission_watch_codes(submission: Submission) { crate::sms_code::start(submission.clone_ref()); }

    /// A tap on the suggestion strip (panel.c)
    #[no_mangle]
    pub extern "C"
    fn submission_pick_suggestion(submission: Submission, index: u32) {
        let submission = submission.clone_ref();
        submission.borrow_mut().pick_suggestion(index as usize);
        super::watch_held(&submission);
    }

    /// A suggestion was held (panel.c); its tap does not come
    #[no_mangle]
    pub extern "C"
    fn submission_hold_suggestion(submission: Submission, index: u32) {
        submission.clone_ref().borrow_mut().hold_suggestion(index as usize);
    }

    #[cfg(not(test))]
    extern "C" {
        /// panel.c: NULL hides a slot; middle_kind 0 plain, 1 bold (Space commits it)
        pub fn squeek_suggestions_set(
            left: *const std::os::raw::c_char,
            middle: *const std::os::raw::c_char,
            right: *const std::os::raw::c_char,
            middle_bold: u32,
        );
    }

    #[cfg(test)]
    pub unsafe fn squeek_suggestions_set(
        _l: *const std::os::raw::c_char,
        _m: *const std::os::raw::c_char,
        _r: *const std::os::raw::c_char,
        _b: u32,
    ) {}
}

/// Autocorrect state next to the submission (squeekboard-omamobile)
struct AutoCorrect {
    engine: Engine,
    tracker: Tracker,
    activations: u32,
    /// imservice serial when we last committed; surrounding text from the
    /// same serial does not include our commit yet
    our_serial: Option<u32>,
    /// How many texts of ours went out since the app's last report
    unreported: u32,
    /// Since when: the first of them
    unreported_since: std::time::Instant,
    /// The last one took a word's place, or was picked: Qt 6 does not report
    /// that, as its cursor is back where it was
    replaced: bool,
    /// The text of our last commit, to recognise the app's report of it
    last_commit: Option<String>,
    /// Offer only what needs no deletion (other text comes in)
    adds_only: bool,
    /// This field answers a commit with the text from before it (Chromium 159)
    late_reports: bool,
    strip: Strip,
    /// The field the strip was made for
    strip_field: Option<u32>,
    /// A suggestion was held: the question shown in the place of this strip
    asking: Option<(Pick, Strip, std::time::Instant)>,
    /// When a question went away by itself: a tap on its way was meant for it
    asked: Option<std::time::Instant>,
    /// A word in the text that was tapped, and its field
    tapped: Option<(u32, Tapped)>,
    settings: Option<gio::Settings>,
    /// Which program has the terminal in focus
    front: crate::front::Front,
    /// The field `tracker.careful` was found for, and when
    careful_in: Option<(u32, std::time::Instant)>,
    /// Swipe typing's word index, built when it is first wanted
    swiper: Option<crate::swipe::Swiper>,
}

impl AutoCorrect {
    fn load() -> Option<AutoCorrect> {
        if std::env::var_os("SQUEEKBOARD_NO_AUTOCORRECT").is_some() {
            return None;
        }
        let engine = autocorrect::load_engine()?;
        // Our keys exist only in squeekboard-omamobile's schema
        let settings = gio::SettingsSchemaSource::default()
            .and_then(|src| src.lookup("sm.puri.Squeekboard", true))
            .filter(|schema| schema.has_key("autocorrect") && schema.has_key("suggestions"))
            .map(|_| gio::Settings::new("sm.puri.Squeekboard"));
        Some(AutoCorrect {
            engine,
            tracker: Tracker::new(),
            activations: 0,
            our_serial: None,
            unreported: 0,
            unreported_since: std::time::Instant::now(),
            replaced: false,
            last_commit: None,
            adds_only: false,
            late_reports: false,
            strip: [None, None, None],
            strip_field: None,
            asking: None,
            asked: None,
            tapped: None,
            settings,
            front: Default::default(),
            careful_in: None,
            swiper: None,
        })
    }

    fn setting(&self, key: &str) -> bool {
        use gio::prelude::SettingsExt;
        self.settings.as_ref().map(|s| s.boolean(key)).unwrap_or(true)
    }

    /// `hold-ms` (an older schema has no key)
    fn hold_ms(&self) -> u64 {
        use gio::prelude::SettingsExt;
        match &self.settings {
            Some(s) if s.settings_schema().map(|k| k.has_key("hold-ms")).unwrap_or(false) => s.int("hold-ms").clamp(150, 1000) as u64,
            _ => SYMBOL_HOLD_MS,
        }
    }

    /// Swipe typing here? Off unless switched on (an older schema has no key)
    fn swipe_wanted(&self, imservice: &IMService) -> bool {
        use gio::prelude::SettingsExt;
        use imservice::{ContentHint, ContentPurpose};
        let has_key = self.settings.as_ref().and_then(|s| s.settings_schema()).map(|s| s.has_key("swipe-typing")).unwrap_or(false);
        has_key && self.settings.as_ref().map(|s| s.boolean("swipe-typing")).unwrap_or(false)
            && imservice.is_active()
            && !imservice.hint().intersects(ContentHint::HIDDEN_TEXT | ContentHint::SENSITIVE_DATA)
            && matches!(imservice.purpose(), ContentPurpose::Normal | ContentPurpose::Alpha | ContentPurpose::Terminal)
    }

    /// Looks who reads the keys, before each one: sentences are typed at an
    /// agent's prompt in a terminal and in a browser's address bar too. Never
    /// where text is hidden.
    fn look_who_reads(&mut self, im: &IMService) -> Option<crate::front::Who> {
        use imservice::ContentPurpose;
        let field = im.activations();
        let on = im.is_active() && !is_secret(im.hint(), im.purpose()) && self.setting("sentences-everywhere");
        let who = if on && im.purpose() == ContentPurpose::Terminal { self.front.agent(field) } else { None };
        self.tracker.careful = match im.purpose() {
            ContentPurpose::Terminal => who.map(|_| Careful::Agent),
            ContentPurpose::Url if on => Some(Careful::Address),
            _ => None,
        };
        self.careful_in = Some((field, std::time::Instant::now()));
        who
    }

    /// ... as it was found for this field
    fn careful(&self, im: &IMService) -> Option<Careful> {
        self.careful_in.filter(|(f, _)| *f == im.activations()).and(self.tracker.careful)
    }

    /// An agent's prompt, and a line that is for sentences
    fn agent(&self, im: &IMService) -> bool { self.careful(im) == Some(Careful::Agent) && !self.tracker.hands_off() }

    /// (autocorrect, suggestions) for this text field
    fn wanted(&self, imservice: &IMService) -> (bool, bool) {
        use imservice::{ContentHint, ContentPurpose};
        if !imservice.is_active()
            || imservice.hint().intersects(ContentHint::HIDDEN_TEXT | ContentHint::SENSITIVE_DATA) {
            return (false, false);
        }
        let (ac, sugg) = match imservice.purpose() {
            ContentPurpose::Normal | ContentPurpose::Alpha => (true, true),
            ContentPurpose::Name => (false, true),
            ContentPurpose::Terminal => { let a = self.agent(imservice); (a, a) },
            ContentPurpose::Url => { let a = self.careful(imservice) == Some(Careful::Address); (a, a) },
            _ => (false, false),
        };
        let sugg = sugg && self.setting("suggestions");
        (ac && self.setting("autocorrect"), sugg)
    }

    /// (capitalise first word, capitalise after a stop) for this text field.
    /// Names are capitalised too; passwords, email, numbers and terminals
    /// (but for an agent's prompt) never.
    fn caps_wanted(&self, imservice: &IMService) -> (bool, bool) {
        use imservice::{ContentHint, ContentPurpose};
        if !imservice.is_active()
            || imservice.hint().intersects(ContentHint::HIDDEN_TEXT | ContentHint::SENSITIVE_DATA | ContentHint::LOWERCASE) {
            return (false, false);
        }
        match imservice.purpose() {
            ContentPurpose::Normal | ContentPurpose::Alpha | ContentPurpose::Name => (
                self.setting("capitalize-first"),
                self.setting("capitalize-after-stop"),
            ),
            ContentPurpose::Terminal if self.careful(imservice) == Some(Careful::Agent) => (
                self.setting("capitalize-first"),
                self.setting("capitalize-after-stop"),
            ),
            // (only once a Space has made it a search: tracker.rs)
            ContentPurpose::Url if self.careful(imservice) == Some(Careful::Address) => (self.setting("capitalize-first"), false),
            _ => (false, false),
        }
    }

    /// Capitalise a standalone "i" in this text field (its own switch, like
    /// the other capitals: works with autocorrect off)
    fn i_wanted(&self, imservice: &IMService) -> bool {
        (self.prose_field(imservice) || self.agent(imservice) || self.careful(imservice) == Some(Careful::Address)) && self.setting("capitalize-i")
    }

    /// A field for sentences
    fn prose_field(&self, imservice: &IMService) -> bool {
        use imservice::{ContentHint, ContentPurpose};
        imservice.is_active()
            && !imservice.hint().intersects(ContentHint::HIDDEN_TEXT | ContentHint::SENSITIVE_DATA)
            && matches!(imservice.purpose(), ContentPurpose::Normal | ContentPurpose::Alpha)
    }

    /// The text before the cursor. An agent's prompt does not tell it: what
    /// we sent since we last knew where the cursor was
    fn text_before(&self, im: &IMService) -> Option<String> {
        if self.careful(im) == Some(Careful::Agent) { Some(self.tracker.sent_text().to_string()) } else { im.text_before_cursor() }
    }

    /// A text of ours went out
    fn note_text(&mut self, serial: u32, text: Option<&str>) {
        if self.our_serial == Some(serial) { self.unreported += 1; } else { self.unreported = 1; self.unreported_since = std::time::Instant::now(); }
        self.replaced = false;
        self.our_serial = Some(serial);
        self.last_commit = text.map(String::from);
    }

    /// The app has stopped reporting: Qt 6.12 does in a single-line box that
    /// is full, because its cursor stays in place there (wire log,
    /// 2026-12-23). What we sent is then all there is to know.
    fn app_is_silent(&self, serial: u32) -> bool { silent(self.our_serial, serial, self.unreported, self.unreported_since.elapsed()) }

    /// Before a key, a swipe or a tap on the strip: who reads it, and where it
    /// goes. In an ordinary text box this is `sync` and nothing else.
    fn begin_key(&mut self, im: &IMService, now: Option<Timestamp>) {
        let who = self.look_who_reads(im);
        // (away from an agent: before the new field's text is taken in)
        if who.is_none() { self.tracker.at_agent(None); }
        if careful_place(im) { self.note_caps(im); }
        self.sync(im, now);
        if who.is_some() { self.tracker.at_agent(who); }
    }

    fn note_caps(&mut self, im: &IMService) {
        let (first, after) = self.caps_wanted(im);
        self.tracker.set_caps(first, after);
    }

    /// A key together with Ctrl or Alt
    fn with_modifier(&mut self, key: LineKey) {
        self.front.look_anew();
        if self.tracker.careful == Some(Careful::Agent) { self.tracker.line_key(key); } else { self.tracker.reset(); }
    }

    /// Follows focus changes and cursor moves the app reports
    fn sync(&mut self, imservice: &IMService, now: Option<Timestamp>) {
        if self.tracker.careful.is_some() && self.careful(imservice).is_none() {
            self.tracker.careful = None;
            self.tracker.at_agent(None);
        }
        if imservice.activations() != self.activations {
            self.activations = imservice.activations();
            self.engine.habits.save();
            self.engine.thumb.save();
            // a switch in Settings that acts as a button
            if let Some(s) = self.settings.as_ref().filter(|s| gio::prelude::SettingsExt::boolean(*s, "forget-learned")) {
                self.engine.forget();
                let _ = gio::prelude::SettingsExt::set_boolean(s, "forget-learned", false);
            }
            self.engine.own.refresh();
            self.asking = None;
            self.tracker.new_field();
            self.our_serial = None;
            self.unreported = 0;
            self.last_commit = None;
            self.late_reports = false;
            // a newly focused field: where its text leaves the cursor
            if let Some(before) = imservice.text_before_cursor() {
                self.tracker.adopt(&before);
            }
        }
        // the app's own edits (cursor moves, a field it cleared or filled)
        if self.our_serial == Some(imservice.serial()) { return; }      // nothing new since our commit
        if let Some(before) = imservice.text_before_cursor() {
            self.tracker.follow(&before, autocorrect::tracker::How {
                other: imservice.changed_by_other(),
                // (no key of ours since the focus came: nothing on its way)
                settled: self.our_serial.map(|s| imservice.serial().wrapping_sub(s) >= 2).unwrap_or(true),
                rested: now.map(|t| self.tracker.rested(t.0)).unwrap_or(false),
                long_rested: now.map(|t| self.tracker.long_rested(t.0)).unwrap_or(false),
            });
        }
    }

    fn update_strip(&mut self, imservice: Option<&IMService>, parked: Option<&Parked>, code: Option<Pick>, copied: Option<Pick>, gone: Option<Pick>) {
        let strip = match imservice {
            Some(im) => {
                let (ac, sugg) = self.wanted(im);
                self.tracker.short_forms = self.prose_field(im) || self.agent(im);
                let here = |f: u32, t: &Tapped| f == im.activations() && im.text_both_sides().map(|(l, r)| t.stands(&l, &r)).unwrap_or(false);
                if !self.tapped.as_ref().map(|(f, t)| here(*f, t)).unwrap_or(false) { self.tapped = None; }
                if im.has_selection() {
                    // (what a pick would delete is not what the strip shows)
                    [None, None, None]
                } else if let (true, Some((_, t))) = (sugg, &self.tapped) {
                    t.strip(&self.engine)
                } else if let (true, Some((_, t))) = (short_forms_offered(im), self.tracker.short_form(&self.engine)) {
                    // an address or a name: for a tap only
                    [None, Some(Pick::Short(t)), None]
                } else if sugg {
                    self.tracker.next_words = (self.prose_field(im) || self.agent(im)) && self.setting("next-word");
                    self.tracker.emoji = self.prose_field(im) && self.setting("emoji-suggestions");
                    let before = self.text_before(im);
                    let strip = self.tracker.strip(&self.engine, ac, before.as_deref());
                    match parked {
                        Some(p) if strip.iter().flatten().all(|p| matches!(p, Pick::Next(_))) =>
                            [p.commit.to_str().ok().map(|t| Pick::Rescue(t.to_string())), None, None],
                        _ => strip,
                    }
                } else {
                    [None, None, None]
                }
            },
            None => [None, None, None],
        };
        let strip = if code.is_none() { crate::copied::place(strip, copied) } else { crate::sms_code::place(strip, code) };
        let strip = match (gone, strip) {
            (Some(Pick::Deleting(t)), _) => [if t.is_empty() { None } else { Some(Pick::Deleting(t)) }, None, None],
            (Some(undo), [left, middle, right]) => [Some(undo), middle, left.or(right)],
            (None, strip) => strip,
        };
        let strip = if self.adds_only { strip.map(|p| p.filter(|p| adds_only(p, self.tracker.word()))) } else { strip };
        let strip = match self.asking.take() {
            Some((q, under, since)) if under == strip && since.elapsed() < ASKS_FOR => {
                self.asking = Some((q.clone(), under, since));
                [Some(q), None, Some(Pick::Keep)]
            },
            Some(_) => { self.asked = Some(std::time::Instant::now()); strip },
            None => strip,
        };
        self.strip_field = imservice.filter(|im| im.is_active()).map(|im| im.activations());
        if strip == self.strip {
            return;
        }
        let labels: Vec<Option<CString>> = strip.iter()
            .map(|p| p.as_ref().and_then(|p| CString::new(p.label()).ok()))
            .collect();
        let ptr = |c: &Option<CString>| c.as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null());
        // bold middle when Space will replace the word with it
        let bold = matches!(&strip, [Some(Pick::Verbatim(_)), Some(Pick::Word(_)), _] | [Some(Pick::AsTyped(_)), Some(Pick::Short(_)), _] | [Some(Pick::Code(_)), Some(Pick::Word(_)), Some(Pick::Verbatim(_))]);
        unsafe {
            c::squeek_suggestions_set(ptr(&labels[0]), ptr(&labels[1]), ptr(&labels[2]), bold as u32);
        }
        self.strip = strip;
    }

    /// Words of another field, or from before this one hid its text, go at
    /// once: they stood above the keys on a locked phone until the first key
    /// (elrond, 2026-12-24)
    fn drop_old_strip(&mut self, field: Option<u32>, secret: bool) {
        if !outlived(&self.strip, self.strip_field, field, secret) { return; }
        unsafe { c::squeek_suggestions_set(std::ptr::null(), std::ptr::null(), std::ptr::null(), 0); }
        self.strip = [None, None, None];
        self.strip_field = field;
        self.asking = None;
    }
}

/// Must the strip be emptied? In a field that hides its text only a code from
/// an SMS may stand.
fn outlived(strip: &Strip, of: Option<u32>, field: Option<u32>, secret: bool) -> bool {
    strip.iter().any(|p| p.is_some())
        && (of != field || (secret && !strip.iter().flatten().any(|p| matches!(p, Pick::Code(_)))))
}


/// Where commands and addresses are typed, and sometimes sentences. Whatever is
/// done differently there is not done in an ordinary text box.
fn careful_place(im: &IMService) -> bool { matches!(im.purpose(), imservice::ContentPurpose::Terminal | imservice::ContentPurpose::Url) }

/// What a key that types no text does to the line in an agent's prompt
fn line_key(code: u32) -> LineKey {
    use crate::keycodes::{KEY_DOWN, KEY_ESC, KEY_UP};
    match code.wrapping_sub(8) {
        c if c == ENTER - 8 => LineKey::Enter,
        KEY_UP | KEY_DOWN => LineKey::History,
        KEY_ESC => LineKey::MayClear,
        _ => LineKey::Moves,
    }
}

/// The same for a letter with Ctrl (None: another key, or with Alt)
fn line_key_with(letter: Option<char>) -> LineKey {
    match letter.map(|l| l.to_ascii_lowercase()) {
        Some('c') => LineKey::Clears,
        Some('u') | Some('w') | Some('k') => LineKey::MayClear,
        Some('r') | Some('p') | Some('n') | Some('y') | Some('g') => LineKey::History,
        _ => LineKey::Moves,
    }
}

/// An edit in an agent's prompt: DELs and the new letters, one text. The
/// terminal passes it on in one piece (foot, ime.c), so that nothing comes
/// between and nothing overtakes it, however slow the line is. BackSpace keys
/// and a text behind them would be two ways into the terminal.
fn in_one_piece(edit: &Edit) -> String { format!("{}{}", "\u{7f}".repeat(edit.deleted.chars().count()), edit.insert) }

#[derive(Clone, Copy)]
pub struct Timestamp(pub u32);

#[derive(Clone)]
enum SubmittedAction {
    /// A collection of keycodes that were pressed
    VirtualKeyboard(Vec<KeyCode>),
    IMService,
}

/// A suggestion that can go in without a deletion
fn adds_only(pick: &Pick, word: &str) -> bool {
    match pick {
        Pick::Word(w) | Pick::Verbatim(w) => w.starts_with(word),
        Pick::Short(_) | Pick::Emoji(_) | Pick::Undo(_) | Pick::Whole(_) => false,
        _ => true,
    }
}

/// An edit that may delete nothing: what of it still goes in. The key or the
/// swiped word it began with, or the rest of a word that a suggestion completes.
fn without_deleting(edit: &Edit, typed: &str, report: Option<&str>) -> Option<String> {
    if !typed.is_empty() { return Some(typed.to_string()); }
    let rest = edit.insert.strip_prefix(edit.deleted.as_str()).filter(|r| !r.is_empty())?;
    if report.map(|b| b.ends_with(&edit.deleted)).unwrap_or(false) { Some(rest.to_string()) } else { None }
}

/// The end of a text from outside never told: then after this
const OUTSIDE_AT_MOST: std::time::Duration = std::time::Duration::from_secs(30);
/// The app may still be reading it when its sender is done
const OUTSIDE_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// D-Bus: TextFromOutside. The keyboard is never busy here: it runs on one
/// thread, and this comes from its main loop.
#[no_mangle]
pub extern "C" fn squeek_text_from_outside(coming: u8) {
    if let Some(k) = crate::sms_code::keyboard() {
        if let Ok(mut s) = k.try_borrow_mut() { s.text_from_outside(coming != 0); }
    }
}

pub struct Submission {
    imservice: Option<Box<IMService>>,
    virtual_keyboard: VirtualKeyboard,
    modifiers_active: Vec<(KeyStateId, Modifier)>,
    /// Those that stay on after the next key
    modifiers_locked: HashSet<Modifier>,
    modifiers_field: Option<u32>,
    /// The letter of a key pressed together with Ctrl that has only its code
    control_letter: Option<char>,
    /// When a modifier was switched on: a second tap soon after locks it
    modifier_tapped: Option<(Modifier, std::time::Instant)>,
    /// A letter that is typed again and again while its finger stays above it
    repeats: Option<Repeats>,
    /// ... and has it, since the finger went down? (it may have ended by itself)
    repeated: bool,
    held_letter: Option<HeldLetter>,
    /// The comma key is down: a tap, or a hold that opens the menu
    pub comma: Option<crate::comma_menu::HeldComma>,
    comma_presses: u32,
    /// The next press is of a key that opens the menu when it is held
    pub menu_key: bool,
    /// A letter held long enough: what it can become
    choices: Option<Choices>,
    /// The text copied last
    pub clip: crate::copied::Clip,
    /// The edit being made puts a symbol in a held letter's place
    swaps_letter: bool,
    /// A BackSpace that is held down
    erasing: Option<Erasing>,
    /// The text when BackSpace went down last
    erased: Option<Erased>,
    /// The finger slides left from BackSpace: how many words it takes
    sliding: Option<usize>,
    /// It lifted: they go once the app has told its text
    slid: Option<usize>,
    /// What the app showed, during a slide from BackSpace, once that key had
    /// taken its letter: Chromium may report the older text again after it
    landed: Option<(std::time::Instant, String)>,
    pressed: Vec<(KeyStateId, SubmittedAction)>,
    keymap_fds: Vec<vkeyboard::c::KeyMap>,
    keymap_idx: Option<usize>,
    /// BackSpace of the current layout, for apps whose surrounding text
    /// is stale (Chromium) or missing (foot)
    erase_keycode: Option<KeyCode>,
    /// BackSpace down as a key, and the field it went down in
    erase_down: Option<(KeyStateId, Option<u32>)>,
    erase_since: std::time::Instant,
    last_time: Timestamp,
    /// The same moment on our clock: a tap on the strip has no event time
    /// Voice typing or a paste writes: no edits until then
    outside_until: Option<std::time::Instant>,
    /// A suggestion that went in meanwhile brought its own space (the field):
    /// a Space right after it is that one
    spaced: Option<u32>,
    last_key: std::time::Instant,
    /// When a text field last got the focus
    focus_since: std::time::Instant,
    /// an ask_for_cursor() timer is running
    asking: bool,
    /// The key or strip tap at hand came after a pause
    paused: bool,
    /// Where on its key the next press landed (layout.rs)
    tap: Option<autocorrect::engine::Tap>,
    autocorrect: Option<AutoCorrect>,
    /// A sign-in code from an SMS (sms_code.rs)
    pub codes: crate::sms_code::Codes,
    /// The text of a BackSpace-fallback edit, held back until the key's
    /// release (or the next key): the BackSpaces travel as key events and
    /// the commit as input-method events, and clients that handle the two
    /// on separate paths (Qt6) applied the commit first and then deleted
    /// it ("tehthe " -> "teht").
    pending: PendingCommit,
    held_pick: Option<HeldPick>,
    /// An edit waiting for the app's report, nothing sent yet
    waiting: Option<Waiting>,
    /// A held commit whose field went away
    parked: Option<Parked>,
    /// a watch_held() timer is running
    watching: bool,
}

/// A commit that waits for the BackSpaces that precede it to be applied
#[derive(Default, Debug, PartialEq)]
pub struct PendingCommit(Option<CString>);

/// How often a held commit looks at the app's text, and how many looks
/// before it is sent anyway (apps that send no surrounding text, foot).
/// Qt6 on the 7T applied a commit sent 46 ms after the BackSpaces before
/// them (qt6-autocorrect-strays, 2026-12-22), so the cap is generous; the
/// next key press still sends it at once.
const HELD_PICK_TICK_MS: u64 = 10;
/// The timer itself. An edit whose key went out ahead of it is looked at each
/// time: until it follows, the owner's or the page's own move to another box
/// puts it in that box. With a look every 10 ms and a question every 20, most
/// of that gap was ours (wire log, 2026-12-23: shown, 10 ms, sent, 6 ms, applied).
const FINE_TICK_MS: u64 = 2;
const FINE_PER_TICK: u32 = (HELD_PICK_TICK_MS / FINE_TICK_MS) as u32;
const HELD_PICK_TICKS: u32 = 25;

/// How many looks an edit waits for a report that shows the word it replaces
/// before it is given up and the keys go out as typed
const REPORT_TICKS: u32 = 40;

/// An edit that has not touched the app yet: its last report lags behind
/// what we typed (Qt6 now and then, Chromium 159 always), so it is asked for
/// a fresh one with an empty commit. The edit then goes out as one deletion
/// and insertion, which nothing can come between.
struct Waiting {
    edit: Edit,
    /// What goes out if the app's text turns out not to end with the word:
    /// BackSpace (the edit was an undo), then the keys as they were typed
    erase: bool,
    typed: String,
    /// A tap on the strip: it brings the space after the word
    pick: bool,
    /// The app's text was right when last reported; asked again to be sure
    asked: bool,
    /// The app's text on both sides of the cursor when we asked
    around: Option<String>,
    /// The app's text with the word, as far as known
    before: Option<String>,
    serial: u32,
    ticks: u32,
    field: u32,
    /// The first text the app has not reported, or when we asked
    since: std::time::Instant,
    expected: Option<Expected>,
    first: First,
}

impl Waiting {
    /// Does the report show the word where the edit was made for it, and what
    /// went out ahead of the edit?
    fn shown_in(&self, report: &str) -> bool { self.first.shown_in(report, &self.edit.deleted, self.expected.as_ref()) }
}

/// What goes out ahead of an edit: the key as it is. A report that shows it
/// proves that the app has applied it, in this field. Chromium answers us even
/// while its page hangs, with a tap on another text box waiting in it; the
/// edit would land in that box (wire log, 2026-12-23). When the proof does not
/// come, the edit is dropped and the text stays as typed.
#[derive(Debug, Clone, PartialEq)]
enum First {
    /// The Space or stop that ended the word, or a tapped word's space
    Text(String),
    /// One BackSpace, and the letter it takes
    Erase(char),
    /// Nothing: the edit waits for the app to show the word
    Nothing,
}

impl First {
    /// What the edit has to delete once this has been applied
    fn after(&self, deleted: &str) -> String {
        match self {
            First::Text(t) => format!("{}{}", deleted, t),
            First::Erase(c) => deleted.strip_suffix(*c).unwrap_or(deleted).to_string(),
            First::Nothing => deleted.to_string(),
        }
    }

    /// `deleted`: as `after` gave it. `expected`: the text before this went out
    fn shown_in(&self, report: &str, deleted: &str, expected: Option<&Expected>) -> bool {
        match self {
            First::Text(t) => match (report.strip_suffix(t.as_str()), deleted.strip_suffix(t.as_str())) {
                (Some(r), Some(d)) => in_place(r, d, expected),
                _ => false,
            },
            First::Erase(c) => in_place(&format!("{}{}", report, c), &format!("{}{}", deleted, c), expected),
            First::Nothing => in_place(report, deleted, expected),
        }
    }
}

fn in_place(report: &str, deleted: &str, expected: Option<&Expected>) -> bool {
    // (nothing to delete: a capital letter, it goes out at once)
    let there = whole_word_before(report, deleted) || (expected.map(|e| e.letter).unwrap_or(false) && report.ends_with(deleted));
    deleted.is_empty() || (there && expected.map(|e| e.shown_in(report)).unwrap_or(true))
}

/// How long after the key its correction may still go out. The app has seen
/// the word by then, but not what the owner tapped since: a tap on another
/// text box or another chat may wait in it, and the correction, sent on the
/// app's report, would land there and delete that box's letters. The protocol
/// cannot tie a correction to a field, so it is dropped once a tap could be
/// waiting. The word stays as typed.
///
/// 100 ms: an app that hung for 150 or 200 ms after Space, with another box
/// tapped 100 ms after it, still got the correction into that box at the
/// earlier 200 ms (kbd-bench box-150-100 and box-200-100, 2026-12-29). A
/// healthy app answers in a few tens of milliseconds.
const TOO_LATE: std::time::Duration = std::time::Duration::from_millis(100);
/// The same for a suggestion that was tapped: that one was asked for
const PICK_TOO_LATE: std::time::Duration = std::time::Duration::from_millis(250);

fn too_late(waited: std::time::Duration, new_report: bool, pick: bool) -> bool {
    new_report && waited > if pick { PICK_TOO_LATE } else { TOO_LATE }
}

/// What a held edit still has to do, looked at every HELD_PICK_TICK_MS
#[derive(Debug, PartialEq)]
enum Wait { Keep, Send, BackSpaces }

/// Looks after which an app that has said nothing since our own edit is
/// taken to be one that never does (Qt6 after a deletion and insertion)
const SILENT_TICKS: u32 = 4;
/// The same after we asked because the cursor may have moved: a busy app gets longer
const ASKED_TICKS: u32 = 12;
/// How often to ask an app that does not report by itself, in fine ticks. The
/// question costs one message each way, and no edit waits longer than TOO_LATE.
const ASK_EVERY_FINE: u32 = 2;

/// Is `now` the text `was` with one piece cut out?
fn cut_out(was: &str, now: &str) -> bool {
    let head = was.chars().zip(now.chars()).take_while(|(a, b)| a == b).count();
    let tail = was.chars().rev().zip(now.chars().rev()).take_while(|(a, b)| a == b).count();
    let n = now.chars().count();
    n < was.chars().count() && head + tail >= n
}

/// Texts of ours without a report after which an app counts as silent. The
/// slowest that do report (Chromium at 10 keys a second) were two behind.
const SILENT_TEXTS: u32 = 4;

/// ... and for how long. An app that hangs for a moment is silent as well, and
/// the owner may have tapped elsewhere in the text meanwhile: a deletion would
/// then take other letters (galadriel, 2026-12-23).
const SILENT_FOR: std::time::Duration = std::time::Duration::from_secs(2);

fn silent(our_serial: Option<u32>, serial: u32, unreported: u32, since: std::time::Duration) -> bool {
    our_serial == Some(serial) && unreported >= SILENT_TEXTS && since >= SILENT_FOR
}

/// `ours`: `deleted` is what we last put in, and the app has not reported
/// since. It is then right before the cursor (a moved cursor is reported).
fn waiting_step(before: Option<&str>, deleted: &str, new_report: bool, ours: bool, ticks: u32) -> Wait {
    if new_report && before.map(|b| whole_word_before(b, deleted)).unwrap_or(false) { return Wait::Send; }
    if ours && !new_report && ticks >= SILENT_TICKS { return Wait::Send; }
    if ticks >= REPORT_TICKS { Wait::BackSpaces } else { Wait::Keep }
}

/// A key pressed while the text `held` (an insertion, or a commit behind
/// BackSpaces) has not gone out joins it: `edit` is what the tracker made of
/// the key (None: `text` as it is). False if it does not fit.
fn join_held(held: &mut String, edit: Option<&Edit>, text: &str) -> bool {
    match edit {
        Some(e) => match held.strip_suffix(e.deleted.as_str()) {
            Some(rest) => { *held = format!("{}{}", rest, e.insert); true },
            None => false,
        },
        None => { held.push_str(text); true },
    }
}

/// A commit (a Space correction or a strip pick) that waits behind BackSpace key events
struct HeldPick {
    /// the word the BackSpaces erase
    deleted: String,
    /// the input-method serial when the commit was held
    serial: u32,
    /// timer ticks waited so far
    ticks: u32,
    /// the field it was typed in (imservice activations)
    field: u32,
    /// that field's text before the erased word, if the app reports it
    before: Option<String>,
}

/// A commit whose field lost the focus after its word was erased and before
/// the commit went out. Nothing can be written into a field without focus,
/// and it must not be typed into the next one. It goes out when a field with
/// exactly the text it was cut from is focused; until then the strip offers it.
struct Parked {
    commit: CString,
    before: Option<String>,
    since: std::time::Instant,
    ticks: u32,
}

const PARKED_FOR: std::time::Duration = std::time::Duration::from_secs(60);
/// How long the timer looks for the field's return (a focus that flickers);
/// after that a key press does
const PARKED_TICKS: u32 = 300;

impl Parked {
    /// Is this the field it came from? Its text ends where the word was
    /// erased. An empty field looks like any other empty field: not enough.
    fn belongs_in(&self, text_before_cursor: Option<&str>) -> bool {
        match (&self.before, text_before_cursor) {
            (Some(was), Some(is)) => !was.trim().is_empty() && was == is,
            _ => false,
        }
    }
}

/// The text before `word`, from a report that ends with it or lags by our
/// last one-letter commit
fn text_before_word(report: Option<&str>, last_commit: Option<&str>, word: &str) -> Option<String> {
    let report = report?;
    if let Some(b) = report.strip_suffix(word) { return Some(b.to_string()); }
    let c = last_commit.filter(|c| c.chars().count() == 1)?;
    format!("{}{}", report, c).strip_suffix(word).map(String::from)
}

/// A held commit, once `field` (None: no field) has the focus: what to send
/// now, or what to park because it was typed somewhere else
#[derive(Debug, PartialEq)]
enum Flush { Send(CString), Park, Nothing }

fn flush_decision(text: Option<CString>, held_in: Option<u32>, field: Option<u32>) -> Flush {
    match (text, held_in, field) {
        (None, _, _) => Flush::Nothing,
        (Some(t), Some(h), Some(f)) if h == f => Flush::Send(t),
        (Some(t), None, Some(_)) => Flush::Send(t),
        _ => Flush::Park,
    }
}

/// Should a held commit go out now? Yes once the app has reported new
/// text (a done after the hold) that ends with no part of the erased word,
/// i.e. every BackSpace landed: a report ending in "ogd" for "ogdr" is
/// either stale or half-erased; or after `max` ticks regardless.
/// (osk-autocorrect-chromium-delete: a strip pick waited for a key release
/// that a tap never makes; qt6-autocorrect-strays: Qt6 applied a Space
/// correction's commit before its BackSpaces, 'ogdr ' -> 'ogdro'.)
fn held_pick_due(before: Option<&str>, deleted: &str, new_report: bool, ticks: u32, max: u32) -> bool {
    if ticks >= max { return true; }
    new_report && before.map(|b| !ends_with_part_of(b, deleted)).unwrap_or(false)
}

/// `text` ends with a non-empty prefix of `word` ("jumps ogd", "ogdr")
fn ends_with_part_of(text: &str, word: &str) -> bool {
    word.char_indices().skip(1).map(|(i, _)| &word[..i])
        .chain(std::iter::once(word))
        .any(|p| !p.is_empty() && text.ends_with(p))
}

/// Polls a held commit from the glib main loop until it goes out.
/// Call after any entry that may have held one, once the borrow is released.
/// This soon after a key a moved cursor is the key's doing
const TAP_AFTER: std::time::Duration = std::time::Duration::from_millis(300);
/// How often, and how long after the last key or focus, an app that does not
/// tell is asked where its cursor is
const ASK_CURSOR_MS: u64 = 450;
/// Seldom once nobody types: a tap on a word gets its offer a little later then
fn ask_every(quiet: std::time::Duration) -> std::time::Duration {
    std::time::Duration::from_millis(match quiet.as_secs() { 0..=5 => ASK_CURSOR_MS, 6..=20 => 2 * ASK_CURSOR_MS, _ => 4 * ASK_CURSOR_MS })
}
const ASK_FOR: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a pick waits for the answer to "where is the cursor?"
const PICK_ANSWER: std::time::Duration = std::time::Duration::from_millis(100);

/// The cursor of the field in focus moved without a key of ours (imservice).
/// Looked at once the events are handled.
pub fn text_tapped() {
    if crate::sms_code::keyboard().is_none() { return; }
    glib::source::idle_add_local_full(glib::Priority::DEFAULT, || {
        if let Some(k) = crate::sms_code::keyboard() { if let Ok(mut s) = k.try_borrow_mut() { s.look_at_tap(); } }
        glib::ControlFlow::Break
    });
}

/// The focus left the field (imservice). A BackSpace still down is let go at
/// once, not at the next look: the app repeats a held key by itself, into
/// whatever has the focus by then.
pub fn focus_moved() {
    if crate::sms_code::keyboard().is_none() { return; }
    glib::source::idle_add_local_full(glib::Priority::HIGH, || {
        if let Some(k) = crate::sms_code::keyboard() {
            match k.try_borrow_mut() {
                Ok(mut s) => s.let_go_of_erase(),
                Err(_) => focus_moved(),
            }
        }
        glib::ControlFlow::Break
    });
}

/// A text field got the focus (imservice)
pub fn field_focused() {
    if crate::sms_code::keyboard().is_none() { return; }
    glib::source::idle_add_local_full(glib::Priority::DEFAULT, || {
        if let Some(k) = crate::sms_code::keyboard() {
            if let Ok(mut s) = k.try_borrow_mut() { s.focus_since = std::time::Instant::now(); }
            watch_cursor(&k);
        }
        glib::ControlFlow::Break
    });
}

fn watch_cursor(submission: &std::rc::Rc<std::cell::RefCell<Submission>>) {
    match submission.try_borrow_mut() {
        Ok(mut s) if !s.asking => s.asking = true,
        _ => return,
    }
    ask_later(submission.clone());
}

fn ask_later(submission: std::rc::Rc<std::cell::RefCell<Submission>>) {
    let quiet = submission.try_borrow().map(|s| s.last_key.elapsed().min(s.focus_since.elapsed())).unwrap_or_default();
    glib::timeout_add_local_once(ask_every(quiet), move || {
        let more = match submission.try_borrow_mut() {
            Ok(mut s) => { s.asking = s.ask_for_cursor(); s.asking },
            Err(_) => true,
        };
        if more { ask_later(submission); }
    });
}

pub fn watch_held(submission: &std::rc::Rc<std::cell::RefCell<Submission>>) {
    {
        let mut s = match submission.try_borrow_mut() { Ok(s) => s, Err(_) => return };
        let parked = s.parked.as_ref().map(|p| p.ticks < PARKED_TICKS).unwrap_or(false);
        if (s.held_pick.is_none() && s.waiting.is_none() && !parked) || s.watching { return; }
        s.watching = true;
    }
    let submission = submission.clone();
    let mut fine: u32 = 0;
    glib::timeout_add_local(std::time::Duration::from_millis(FINE_TICK_MS), move || {
        fine = fine.wrapping_add(1);
        let keep = match submission.try_borrow_mut() {
            Ok(mut s) => {
                let whole = fine % FINE_PER_TICK == 0;
                if !whole && !s.follows_a_key() { return glib::ControlFlow::Continue; }
                let keep = s.poll_held_pick(whole, fine % ASK_EVERY_FINE == 0);
                if !keep { s.watching = false; }
                keep
            },
            Err(_) => true, // busy with a key: look at the next tick
        };
        if keep { glib::ControlFlow::Continue } else { glib::ControlFlow::Break }
    });
}

/// "Hide this word?" goes away by itself
const ASKS_FOR: std::time::Duration = std::time::Duration::from_secs(6);
/// A tap this soon after it was still aimed at the question, not at the word that took its place
const ASKED_JUST_NOW: std::time::Duration = std::time::Duration::from_millis(700);

/// A box for an address, a number or the like, where words are not corrected
/// but a short form may stand for one's own address. Never a private one.
fn short_forms_offered(im: &IMService) -> bool {
    use imservice::ContentPurpose::*;
    im.is_active() && !is_secret(im.hint(), im.purpose()) && matches!(im.purpose(), Email | Url | Phone | Name)
}

/// A rich text box may say that a line break follows its last line, or that
/// there is one in it when it is empty
fn after_cursor(text: &str) -> String { text.trim_end_matches('\n').replace('\u{a0}', " ") }

/// Does something with the keyboard in a moment
fn later(wait: std::time::Duration, what: impl FnOnce(&mut Submission) + 'static) {
    glib::timeout_add_local_once(wait, move || {
        if let Some(k) = crate::sms_code::keyboard() { if let Ok(mut s) = k.try_borrow_mut() { what(&mut s); } }
    });
}

/// A held BackSpace takes letters first (the app repeats the key), then words
struct Erasing {
    key: KeyStateId,
    since: std::time::Instant,
    /// The text field it was pressed in
    field: u32,
    words: u32,
    /// When the last word went, once words go, and the app's last report then
    word: Option<(std::time::Instant, u32)>,
    watched: bool,
}

const ERASE_WORDS_AFTER_MS: u128 = 1600;
const ERASE_WORD_EVERY_MS: u128 = 220;
/// An app that does not answer gets the next word only after this
const ERASE_SILENT_MS: u128 = 1000;
/// For one press; more is a finger that was never seen lifting
const ERASE_MOST_WORDS: u32 = 30;

#[derive(Debug, PartialEq)]
enum EraseStep { Wait, Word, Stop }

/// `since_word`: how long ago the last word went, and whether the app has
/// reported since. `before`: its text before the cursor. Words go only while
/// it tells, and only as fast as it follows: what a hanging app has not done
/// yet it would still do after the finger is up.
fn erase_step(held_ms: u128, since_word: Option<(u128, bool)>, words: u32, before: Option<&str>) -> EraseStep {
    if words >= ERASE_MOST_WORDS { return EraseStep::Stop; }
    match (since_word, before) {
        (None, _) if held_ms < ERASE_WORDS_AFTER_MS => EraseStep::Wait,
        // a terminal or a silent app: it goes on taking letters
        (None, None) => EraseStep::Stop,
        (Some((ms, reported)), _) if ms < if reported { ERASE_WORD_EVERY_MS } else { ERASE_SILENT_MS } => EraseStep::Wait,
        (_, Some(t)) if !t.is_empty() => EraseStep::Word,
        // nothing before the cursor, or not told yet
        _ => EraseStep::Wait,
    }
}

pub(crate) fn is_secret(hint: imservice::ContentHint, purpose: imservice::ContentPurpose) -> bool {
    use imservice::{ContentHint, ContentPurpose};
    hint.intersects(ContentHint::HIDDEN_TEXT | ContentHint::SENSITIVE_DATA) || matches!(purpose, ContentPurpose::Password | ContentPurpose::Pin)
}

/// A held key goes on only in the text field it was pressed in
fn same_field(pressed_in: u32, now: Option<u32>) -> bool { now == Some(pressed_in) }

fn watch_erase(submission: &std::rc::Rc<std::cell::RefCell<Submission>>) {
    match submission.try_borrow_mut() {
        Ok(mut s) => match s.erasing.as_mut() {
            Some(e) if !e.watched => e.watched = true,
            _ => return,
        },
        Err(_) => return,
    }
    let submission = submission.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(40), move || {
        let keep = submission.try_borrow_mut().map(|mut s| s.poll_erase()).unwrap_or(true);
        if keep { glib::ControlFlow::Continue } else { glib::ControlFlow::Break }
    });
}

/// What a held letter gives: the sign in its corner first, in the places of
/// Android's keyboard, then what the finger can slide to. This table is all
/// there is to change; every sign stands in it once.
const HELD: &[(&str, &[&str])] = &[
    ("q", &["1"]), ("w", &["2", "~", "`"]), ("e", &["3", "\u{e9}", "\u{e8}", "\u{ea}", "\u{eb}"]), ("r", &["4", "\u{ae}"]), ("t", &["5", "%", "\u{2122}"]),
    ("y", &["6", "^", "\u{fd}"]), ("u", &["7", "\u{fc}", "\u{fa}", "\u{f9}", "\u{fb}"]), ("i", &["8", "\u{ed}", "\u{ec}", "\u{ee}", "\u{ef}"]),
    ("o", &["9", "\u{f6}", "\u{f3}", "\u{f2}", "\u{f4}"]), ("p", &["0", "\u{b0}", "\u{3c0}"]),
    // (rupee, euro, pound with the dollar; the dashes with the minus)
    ("a", &["@", "\u{e4}", "\u{e1}", "\u{e0}", "\u{e2}"]), ("s", &["#", "\u{df}", "\u{a7}"]), ("d", &["$", "\u{20b9}", "\u{20ac}", "\u{a3}"]), ("f", &["_"]), ("g", &["&"]),
    ("h", &["-", "\u{2013}", "\u{2014}"]), ("j", &["+", "=", "\u{b1}", "\u{2260}", "\u{2248}"]), ("k", &["(", "[", "{", "<"]), ("l", &[")", "]", "}", ">"]),
    ("z", &["*", "\u{d7}", "\u{f7}", "|", "\\"]), ("x", &["\"", "\u{201c}", "\u{201d}"]), ("c", &["'", "\u{2018}", "\u{2019}", "\u{e7}", "\u{a9}"]), ("v", &[":"]), ("b", &[";", "\u{2022}"]),
    ("n", &["!", "\u{a1}", "\u{f1}"]), ("m", &["?", "/", "\u{bf}", "\u{b5}"]),
];

/// The same for the signs on the pages of numbers and symbols, which have one
/// place for several. (Not in the corner of a letter, so here again.) Held and
/// let go such a key gives its own sign: these come only to a finger that slides.
const HELD_SIGNS: &[(&str, &[&str])] = &[
    ("$", &["\u{20b9}", "\u{20ac}", "\u{a3}", "\u{a2}", "\u{a5}"]), ("-", &["\u{2013}", "\u{2014}", "\u{b7}"]), ("+", &["\u{b1}"]), ("*", &["/", "\u{d7}", "\u{f7}"]),
    ("\"", &["\u{201c}", "\u{201d}"]), ("'", &["\u{2018}", "\u{2019}"]), ("!", &["\u{a1}"]), ("?", &["\u{bf}"]),
    ("\u{2022}", &["\u{b7}"]), ("\u{3c0}", &["\u{3c4}"]), ("\u{a7}", &["\u{b6}"]), ("=", &["\u{2260}", "\u{2248}"]),
];

/// What a letter key gives when it is held
pub fn symbol_when_held(letter: &str) -> Option<&'static str> {
    let lower = letter.to_ascii_lowercase();
    HELD.iter().find(|(l, _)| *l == lower).map(|(_, signs)| signs[0])
}

/// All a held key can become; the first one is what it gives unless the finger
/// slides: the sign in a letter's corner, a sign itself
pub fn choices_when_held(key: &str) -> Vec<String> {
    if let Some((sign, more)) = HELD_SIGNS.iter().find(|(s, _)| *s == key) {
        return std::iter::once(sign).chain(more.iter()).map(|s| s.to_string()).collect();
    }
    let lower = key.to_ascii_lowercase();
    let capital = key.chars().all(|c| c.is_uppercase());
    let as_held = |m: &&str| if capital && !matches!(*m, "\u{df}" | "\u{b5}" | "\u{3c0}") { m.to_uppercase() } else { m.to_string() };
    HELD.iter().find(|(l, _)| *l == lower).map(|(_, signs)| signs.iter().map(as_held).collect()).unwrap_or_default()
}

/// What a held full stop offers
fn signs_of_the_stop(purpose: imservice::ContentPurpose) -> &'static [&'static str] {
    match purpose {
        // (their layouts have / and @)
        imservice::ContentPurpose::Url | imservice::ContentPurpose::Email => &[".com", ".org", ".in", ".net"],
        _ => &["?", "!", "'", "-", ":", "\""],
    }
}

/// What the keys of a terminal's extra row give to a finger that slides
/// sideways, by the name of the key; the first one is the key itself
const ROW_CHOICES: &[(&[u8], &[&str])] = &[
    (b"Tab-small", &["\u{21e5}", BACKTAB]),
    (b"Ctrl", &["^", "^C", "^R", "^D", "^U", "^W", "^Z"]),
    (b":-small", &[":", "$", "*", "%", "^"]), (b"/-small", &["/", "?", "\\", "~", "`"]),
    (b"{-small", &["{", "}", "[", "]"]), (b"|-small", &["|", "=", "<", ">"]),
];
/// Shift and Tab
pub const BACKTAB: &str = "\u{21e4}";

pub fn row_choices(name: &[u8]) -> Option<&'static [&'static str]> {
    ROW_CHOICES.iter().find(|(n, _)| *n == name).map(|(_, c)| *c)
}

/// The letter of a choice like "^C"
pub fn control_letter(choice: &str) -> Option<char> {
    let mut c = choice.strip_prefix('^')?.chars();
    c.next().filter(|_| c.next().is_none()).map(|l| l.to_ascii_lowercase())
}

/// Shorter than any delay before a held key repeats
const REPEATS_AFTER: std::time::Duration = std::time::Duration::from_millis(180);

struct Repeats { letter: CString, field: Option<u32>, watched: bool, sent: u32, since: std::time::Instant }

/// As often as a keyboard with keys: 30 a second
const REPEAT_MS: u64 = 33;
const REPEAT_LONGEST: std::time::Duration = std::time::Duration::from_secs(5);
/// How long a finger rests above its letter before it repeats, with swiping on
const REPEAT_RESTS: std::time::Duration = std::time::Duration::from_millis(350);

/// The lift of a finger can get lost, and nobody is there to end it: a letter
/// that moves the cursor in vim ends by itself late, any other (x, u, p) early
fn most_repeats(letter: &[u8]) -> u32 { if matches!(letter, [l] if b"hjklwbeWBEnN".contains(l)) { 100 } else { 40 } }

fn watch_repeats(submission: &std::rc::Rc<std::cell::RefCell<Submission>>) {
    match submission.try_borrow_mut() {
        Ok(mut s) => match s.repeats.as_mut() {
            Some(r) if !r.watched => r.watched = true,
            _ => return,
        },
        Err(_) => return,
    }
    let submission = submission.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(REPEAT_MS), move || {
        match submission.try_borrow_mut() {
            Ok(mut s) => glib::ControlFlow::from(s.repeat_letter()),
            Err(_) => glib::ControlFlow::Continue,
        }
    });
}

/// The choices of a held letter are open until the finger lifts
pub struct Choices {
    letter: String,
    field: Option<u32>,
    options: Vec<String>,
    at: usize,
}

impl Choices {
    pub fn chosen(&self) -> &str { &self.options[self.at] }
    pub fn is_first(&self) -> bool { self.at == 0 }
}

/// A letter key that is down
struct HeldLetter {
    key: KeyStateId,
    letter: String,
    /// The text field it was pressed in
    field: Option<u32>,
    options: Vec<String>,
    since: std::time::Instant,
    watched: bool,
    /// How long it has to stay down: `hold-ms` as it was at the press
    hold_ms: u64,
}

/// An agent found this long ago still has the terminal
const SAME_PROGRAM: std::time::Duration = std::time::Duration::from_secs(2);

/// Two taps on Ctrl or Alt within this time keep it on
const LOCK_MS: u128 = 400;
/// BackSpace: a finger that lifts after this long is offered what it erased back
const HOLD_MS: u128 = 420;
/// A key held for its symbol, without the setting `hold-ms`
pub const SYMBOL_HOLD_MS: u64 = 420;

fn watch_letter(submission: &std::rc::Rc<std::cell::RefCell<Submission>>) {
    let hold = match submission.try_borrow_mut() {
        Ok(mut s) => match s.held_letter.as_mut() {
            Some(e) if !e.watched => { e.watched = true; e.hold_ms },
            _ => return,
        },
        Err(_) => return,
    };
    let submission = submission.clone();
    glib::timeout_add_local_once(std::time::Duration::from_millis(hold + 5), move || {
        if let Ok(mut s) = submission.try_borrow_mut() { s.letter_held(); }
        // the edit may have to wait for the app's report
        watch_held(&submission);
    });
}

/// KEY_ENTER as xkb counts it
const ENTER: u32 = 28 + 8;

/// Starts watch_held() when dropped, i.e. after the RefMut declared after it
pub struct WatchHeldOnDrop(pub std::rc::Rc<std::cell::RefCell<Submission>>);

impl Drop for WatchHeldOnDrop {
    fn drop(&mut self) {
        watch_held(&self.0);
        watch_cursor(&self.0);
        watch_erase(&self.0);
        watch_letter(&self.0);
        watch_repeats(&self.0);
        crate::comma_menu::watch(&self.0);
    }
}

impl PendingCommit {
    /// Holds `text`; if one is already held (two edits in one tap) the
    /// later one wins only after the earlier went out, so callers flush first.
    fn hold(&mut self, text: CString) {
        debug_assert!(self.0.is_none(), "flush before holding another commit");
        self.0 = Some(text);
    }

    fn take(&mut self) -> Option<CString> {
        self.0.take()
    }

    fn is_held(&self) -> bool {
        self.0.is_some()
    }
}

pub enum SubmitData<'a> {
    Text(&'a CString),
    Erase,
    Keycodes,
}

impl Submission {
    pub fn new(vk: ZwpVirtualKeyboardV1, imservice: Option<Box<IMService>>) -> Self {
        Submission {
            imservice,
            modifiers_active: Vec::new(),
            modifiers_locked: HashSet::new(),
            modifiers_field: None,
            control_letter: None,
            modifier_tapped: None,
            repeats: None,
            repeated: false,
            erasing: None,
            erased: None,
            slid: None,
            landed: None,
            sliding: None,
            held_letter: None,
            comma: None,
            comma_presses: 0,
            menu_key: false,
            choices: None,
            clip: Default::default(),
            swaps_letter: false,
            virtual_keyboard: VirtualKeyboard(vk),
            pressed: Vec::new(),
            keymap_fds: Vec::new(),
            keymap_idx: None,
            erase_keycode: None,
            erase_down: None,
            erase_since: std::time::Instant::now(),
            last_time: Timestamp(0),
            outside_until: None,
            spaced: None,
            last_key: std::time::Instant::now(),
            focus_since: std::time::Instant::now(),
            asking: false,
            paused: false,
            tap: None,
            autocorrect: if cfg!(test) { None } else { AutoCorrect::load() },
            codes: Default::default(),
            pending: PendingCommit::default(),
            held_pick: None,
            waiting: None,
            parked: None,
            watching: false,
        }
    }

    /// How likely each letter is to come next, where a tap between two keys
    /// may go to the likelier one: in ordinary text with autocorrect on
    pub fn next_letters(&self) -> Option<(autocorrect::aim::Next, autocorrect::thumb::Lean)> {
        let (ac, im) = match (&self.autocorrect, &self.imservice) { (Some(ac), Some(im)) => (ac, im), _ => return None };
        if !self.modifiers_active.is_empty() || !ac.setting("likely-keys") || !ac.wanted(im).0 { return None; }
        // (an address is typed as it is; a terminal may have gone back to its shell)
        match ac.careful(im) {
            Some(Careful::Address) => return None,
            Some(Careful::Agent) if ac.careful_in.map(|(_, t)| t.elapsed() > SAME_PROGRAM).unwrap_or(true) => return None,
            _ => {},
        }
        let (word, prev) = ac.tracker.going_on()?;
        Some((ac.engine.next_letters(word, prev.as_deref()).unwrap_or(autocorrect::aim::ANY), ac.engine.thumb.lean()))
    }

    /// The symbol the held letter became, until the next key
    /// The choices of the letter that is held, and the one under the finger
    pub fn choices(&self) -> Option<(&[String], usize)> { self.choices.as_ref().map(|c| (&c.options[..], c.at)) }

    pub fn choose(&mut self, at: usize) {
        if let Some(c) = &mut self.choices { c.at = at.min(c.options.len() - 1); }
    }

    /// The finger lifts: apply_choice() once the letter itself is typed
    pub fn take_choice(&mut self) -> Option<Choices> { self.choices.take() }

    /// The finger on the key is long gone, only nobody told: its letter stays
    pub fn finger_gone(&mut self) {
        let choices = self.choices.take();
        if let Some(k) = &mut self.comma { k.finger_gone(choices.as_ref().map(|c| &c.letter[..])); }
        self.held_letter = None;
        self.erasing = None;
        self.repeats = None;
    }

    pub fn apply_choice(&mut self, c: Choices) {
        // (a sign whose finger did not slide stays as it was typed)
        if c.options[c.at] == c.letter { return; }
        if c.letter != "." { self.swap_letter(&c.letter, &c.options[c.at], c.field); return; }
        // the full stop itself was never typed
        let (key, here) = (self.comma.take().map(|k| k.key), self.field());
        if let (Some(key), true, Ok(sign)) = (key, c.field.is_some() && c.field == here, CString::new(c.options[c.at].as_str())) {
            let time = self.now();
            self.press(key, SubmitData::Text(&sign), &Vec::new(), time);
        }
    }

    /// The full stop was held
    pub fn open_signs(&mut self) {
        if !self.holds_symbols() || self.comma.as_ref().map(|k| k.field) != Some(self.field()) { return; }
        let purpose = self.imservice.as_ref().map(|im| im.purpose()).unwrap_or(imservice::ContentPurpose::Normal);
        let options = signs_of_the_stop(purpose).iter().map(|s| s.to_string()).collect();
        self.choices = Some(Choices { letter: ".".into(), field: self.field(), options, at: 0 });
        crate::drawing::redraw_last();
    }

    /// A letter key went down that types only when the finger lifts (swiping)
    pub fn letter_down(&mut self, key: KeyStateId, letter: &str) {
        self.choices = None;
        self.held_letter = self.held(key, letter);
    }

    fn held(&self, key: KeyStateId, letter: &str) -> Option<HeldLetter> {
        let options = choices_when_held(letter);
        if options.is_empty() || !self.holds_symbols() { return None; }
        Some(HeldLetter { key, letter: letter.to_string(), options, field: self.imservice.as_ref().map(|im| im.activations()), since: std::time::Instant::now(), watched: false, hold_ms: self.hold_ms() })
    }

    /// In a terminal a key that can become something else is typed when the
    /// finger lifts: a letter typed first and taken back with a BackSpace is a
    /// command in vim ("d", then "$"). A modifier makes no signs.
    pub fn types_at_lift(&self) -> bool {
        self.modifiers_active.is_empty() && self.in_terminal()
    }

    fn at_agents_prompt(&self) -> bool {
        matches!((&self.autocorrect, &self.imservice), (Some(ac), Some(im)) if im.is_active() && ac.careful(im) == Some(Careful::Agent))
    }

    pub fn in_terminal(&self) -> bool {
        self.imservice.as_ref().map(|im| im.is_active() && im.purpose() == imservice::ContentPurpose::Terminal).unwrap_or(false)
    }

    /// Such a key went down; held, it opens its choices
    pub fn key_waits(&mut self, key: KeyStateId, options: Vec<String>) {
        self.erasing = None;
        self.choices = None;
        self.repeats = None;
        self.held_letter = None;
        if options.is_empty() || !self.holds_symbols() { return; }
        self.held_letter = Some(HeldLetter { key, letter: String::new(), options, field: self.field(), since: std::time::Instant::now(), watched: false, hold_ms: self.hold_ms() });
    }

    /// The finger slid off a key of the terminal's extra row
    pub fn open_choices(&mut self, options: Vec<String>) {
        self.held_letter = None;
        self.choices = Some(Choices { letter: String::new(), field: self.field(), options, at: 0 });
    }

    /// A finger that slid up from a letter stays there. (`letter`: as typed)
    pub fn repeat(&mut self, letter: Option<&CString>) {
        self.held_letter = None;
        self.repeated = false;
        self.repeats = letter.map(|l| Repeats { letter: l.clone(), field: self.field(), watched: false, sent: 0, since: std::time::Instant::now() });
    }

    /// The same with swiping on: only once the finger has rested above its
    /// letter. Each move of the finger begins the wait again.
    pub fn repeat_after_rest(&mut self, letter: &CString) {
        self.held_letter = None;
        let since = std::time::Instant::now() + REPEAT_RESTS;
        let field = self.field();
        match &mut self.repeats {
            Some(r) if r.sent == 0 && r.letter == *letter && r.field == field => r.since = since,
            _ => self.repeats = Some(Repeats { letter: letter.clone(), field, watched: false, sent: 0, since }),
        }
    }

    /// Has the letter under the finger repeated already?
    pub fn has_repeated(&self) -> bool { self.repeated }

    /// Goes on until the finger lifts or the field is another one
    fn repeat_letter(&mut self) -> bool {
        if self.repeats.as_ref().map(|r| std::time::Instant::now() < r.since).unwrap_or(false) { return true; }
        let (letter, field) = match &mut self.repeats {
            Some(r) if r.sent < most_repeats(r.letter.as_bytes()) && r.since.elapsed() < REPEAT_LONGEST => { r.sent += 1; (r.letter.clone(), r.field) },
            _ => { self.repeats = None; return false; },
        };
        let sent = field.is_some() && field == self.field()
            && self.imservice.as_mut().map(|im| im.commit_string(&letter).and_then(|()| im.commit()).is_ok()).unwrap_or(false);
        if sent && !self.repeated {
            // (Backspace is for these letters now, not for a word swiped before)
            if let Some(ac) = &mut self.autocorrect { ac.tracker.reset(); }
            self.note_sent();
        }
        if sent { self.repeated = true; } else { self.repeats = None; }
        sent
    }

    /// A key together with a modifier, down and up at once; what was tapped
    /// before stays as it was
    fn press_modified(&mut self, key: KeyStateId, m: Modifier, keycodes: &Vec<KeyCode>, time: Timestamp) {
        if keycodes.is_empty() { return; }
        let (active, locked) = (self.modifiers_active.clone(), self.modifiers_locked.clone());
        if !self.is_modifier_active(m) { self.modifiers_active.push((key.clone(), m)); }
        self.update_modifiers();
        self.press(key.clone(), SubmitData::Keycodes, keycodes, time);
        self.handle_release(key, time);
        self.modifiers_active = active;
        self.modifiers_locked = locked;
        self.update_modifiers();
    }

    /// The compact keyboard's ^C
    pub fn press_with_control(&mut self, key: KeyStateId, keycodes: &Vec<KeyCode>, time: Timestamp) {
        self.control_letter = Some('c');
        self.press_modified(key, Modifier::Control, keycodes, time)
    }

    /// What a finger chose on a key that had typed nothing yet
    pub fn type_choice(&mut self, key: KeyStateId, choice: &Choices, keycodes: &Vec<KeyCode>, modifier: Option<Modifier>, time: Timestamp) {
        // (not into a field that came up under the finger)
        if choice.field.is_none() || choice.field != self.field() { return; }
        match modifier {
            Some(m) => { self.control_letter = control_letter(choice.chosen()); self.press_modified(key, m, keycodes, time) },
            None => if let Ok(sign) = CString::new(choice.chosen()) {
                self.press(key.clone(), SubmitData::Text(&sign), &Vec::new(), time);
                self.held_letter = None;
                self.handle_release(key, time);
            },
        }
    }

    /// May the compact keyboard come for this field?
    pub fn compact_fits(&self) -> bool {
        self.imservice.as_ref().map(|im| im.is_active() && crate::compact::fits(im.hint(), im.purpose())).unwrap_or(false)
    }

    /// Is what is typed here not for others to see?
    pub fn is_secret_field(&self) -> bool {
        self.imservice.as_ref().map(|im| im.is_active() && is_secret(im.hint(), im.purpose())).unwrap_or(false)
    }

    /// The next press landed here on its key, from the centre, in key widths
    /// and row heights
    pub fn note_tap(&mut self, tap: Option<autocorrect::engine::Tap>) { self.tap = tap; }

    /// Autocorrect's look at a key before it goes out. True if it sent
    /// something else in its place (a correction, an undo).
    /// `code`: of a key that types no text
    fn autocorrect_press(&mut self, data: &SubmitData, code: u32, time: Timestamp) -> bool {
        let there = self.imservice.as_ref().and_then(|im| im.text_before_cursor()).map(|t| t.ends_with([' ', '\u{a0}'])).unwrap_or(false);
        if self.spaced.take().filter(|f| there && Some(*f) == self.field()).is_some() && matches!(data, SubmitData::Text(t) if t.as_bytes() == b" ") { return true; }
        if self.outside_writes() {
            if let Some(ac) = &mut self.autocorrect { ac.tracker.reset(); }
            // (once this key is with the app)
            later(std::time::Duration::from_millis(30), |s| s.look_again_soon());
            return false;
        }
        let (ac, imservice) = match (&mut self.autocorrect, &mut self.imservice) {
            (Some(ac), Some(im)) if im.is_active() => (ac, im),
            _ => return false,
        };
        ac.note_caps(imservice);
        ac.begin_key(imservice, Some(time));
        ac.tracker.short_forms = ac.prose_field(imservice) || ac.agent(imservice);
        ac.tracker.two_spaces_stop = ac.tracker.short_forms && ac.setting("double-space-stop");
        let careful = ac.careful(imservice);
        let (want_ac, want_strip) = ac.wanted(imservice);
        // a private field, a terminal: every key is meant
        let terminal = imservice.purpose() == imservice::ContentPurpose::Terminal;
        if terminal && !want_ac && !want_strip { ac.tracker.terminal_key(); }
        else if !want_ac && !want_strip && !ac.swipe_wanted(imservice) { ac.tracker.private_key(); }
        let want_i = ac.i_wanted(imservice);
        ac.engine.fix_i = want_i;
        ac.engine.fix_contractions = ac.setting("contractions");
        ac.tracker.note_tap(self.tap.take());
        self.paused = ac.tracker.rested(time.0);
        ac.tracker.note_commit(ac.last_commit.as_deref());
        ac.tracker.on_key_time(time.0, imservice.text_before_cursor().is_some());
        let before = ac.text_before(imservice);
        let edit = match data {
            SubmitData::Text(text) => match text.to_str() {
                Ok(t) => ac.tracker.on_text(t, &ac.engine, want_ac, before.as_deref()),
                Err(_) => { ac.tracker.reset(); None },
            },
            SubmitData::Erase => {
                if want_ac || want_i || ac.tracker.can_undo() { ac.tracker.on_erase(&mut ac.engine) }
                else { let e = ac.tracker.erase_swiped(); if e.is_none() { ac.tracker.on_erase_plain(); } e }
            },
            SubmitData::Keycodes if careful == Some(Careful::Agent) => { ac.tracker.line_key(line_key(code)); None },
            SubmitData::Keycodes => { ac.tracker.reset(); None },
        };
        for w in ac.tracker.take_learned() { ac.engine.personal.add(&w); }
        let learn = want_ac && careful != Some(Careful::Address) && ac.setting("learn-words");
        for (prev, w) in ac.tracker.take_written() { if learn { ac.engine.learn(prev.as_deref(), &w); } }
        for t in ac.tracker.take_touches() { if learn { ac.engine.note_touch(&t); } }
        match edit {
            Some(edit) => {
                let (erase, typed) = match data { SubmitData::Text(t) => (false, t.to_str().unwrap_or("").to_string()), SubmitData::Erase => (true, String::new()), _ => (false, String::new()) };
                if let Some(e) = self.erased.as_mut().filter(|_| erase) { e.taken_back(&edit.deleted, &edit.insert); }
                self.apply_edit(edit, erase, typed, time)
            },
            None => {
                if let SubmitData::Text(t) = data {
                    // the text goes out as usual; mark it ours for sync()
                    ac.note_text(imservice.serial(), t.to_str().ok());
                }
                false
            },
        }
    }

    /// Enter (or, with `stop`, a full stop) after an "i" that is the app's
    /// text already. Where the app deletes from the text it has, and has told
    /// us of the "i": one edit. Where its report lags behind (Chromium, which
    /// deletes from that report): a BackSpace key and the "I", when what we
    /// have sent since agrees with it. True if it is mended, and the stop typed.
    fn mend_i(&mut self, stop: bool, time: Timestamp) -> bool {
        if self.outside_writes() { return false; }
        if let (Some(ac), Some(im)) = (&self.autocorrect, &self.imservice) {
            match ac.careful(im) {
                Some(Careful::Agent) if !stop => return self.mend_i_at_prompt(),
                Some(_) => return false,
                None => {},
            }
        }
        let has_erase = self.erase_keycode.is_some();
        let (ac, im) = match (&mut self.autocorrect, &mut self.imservice) { (Some(ac), Some(im)) if im.is_active() => (ac, im), _ => return false };
        let lags = !im.answers_at_once();
        if lags && !(has_erase && im.answers_behind()) { return false; }
        if im.has_selection() || !ac.i_wanted(im) { return false; }
        let report = match im.text_before_cursor() { Some(t) => t, None => return false };
        // (a stop is not in the app yet, and in the tracker already)
        let text = match (lags, stop) {
            (false, _) => report,
            (true, false) => match ac.tracker.text_now(&report) { Some(t) => t, None => return false },
            (true, true) => match ac.tracker.text_now(&report) { Some(t) => t.strip_suffix('.').map(String::from).unwrap_or(t), None => return false },
        };
        let new = if stop {
            // (the tracker has the stop already, the app has not)
            if !crate::autocorrect::contractions::ends_with_i(&text) { return false; }
            ac.tracker.lone_i_with_stop(&ac.engine, &format!("{}.", text))
        } else if ac.tracker.agrees_with(&text) { ac.tracker.lone_i(&ac.engine, &text) } else { None };
        let new = match new { Some(n) => n, None => return false };
        let old = new.to_lowercase();
        let old = if stop { old.trim_end_matches('.') } else { &old };
        if !text.ends_with(old) { return false; }
        let t = match CString::new(new.as_str()) { Ok(t) => t, Err(_) => return false };
        if lags {
            for _ in old.chars() { self.press_erase(time); }     // "i", or "i." at Enter
            self.commit_text(t);
        } else {
            let _ = im.delete_surrounding_text(old.len() as u32, 0).and_then(|()| im.commit_string(&t)).and_then(|()| im.commit());
            ac.note_text(im.serial(), Some(&new));
        }
        true
    }

    /// Enter in an agent's prompt after an "i"
    fn mend_i_at_prompt(&mut self) -> bool {
        let new = match (&self.autocorrect, &self.imservice) {
            (Some(ac), Some(im)) if ac.i_wanted(im) => ac.tracker.lone_i_in_prompt(&ac.engine),
            _ => None,
        };
        match new.and_then(|(deleted, insert)| CString::new(in_one_piece(&Edit { delete_bytes: 0, insert, deleted })).ok()) {
            Some(t) => { self.commit_text(t); true },
            None => false,
        }
    }

    /// Replaces the text before the cursor. delete_surrounding_text is
    /// used only when the app's last surrounding text shows the cursor
    /// right after the text to delete: Chromium applies the deletion
    /// against the surrounding text it last sent (stale after our
    /// commits), and foot sends none. Otherwise BackSpace key presses.
    fn apply_edit(&mut self, edit: Edit, erase: bool, typed: String, time: Timestamp) -> bool {
        // a key the tracker swallowed (Space after a word that brought its own)
        if edit.deleted.is_empty() && edit.insert.is_empty() { return true; }
        if self.outside_writes() && !erase && typed.is_empty() && edit.insert.ends_with(' ') {
            self.spaced = self.field();
            later(std::time::Duration::from_millis(30), |s| s.look_again_soon());
        }
        if self.outside_writes() && !edit.deleted.is_empty() {
            let report = self.imservice.as_ref().filter(|im| im.is_active()).and_then(|im| im.text_before_cursor());
            let rest = without_deleting(&edit, &typed, report.as_deref());
            if let Some(ac) = &mut self.autocorrect { ac.tracker.reset(); }
            return match rest.and_then(|t| CString::new(t).ok()) { Some(t) => { self.commit_text(t); true }, None => { self.spaced = None; false } };
        }
        if self.at_agents_prompt() {
            return match CString::new(in_one_piece(&edit)) { Ok(t) => { self.commit_text(t); true }, Err(_) => false };
        }
        let text = match CString::new(edit.insert.clone()) {
            Ok(t) => t,
            Err(_) => return false,
        };
        let mut expected = self.autocorrect.as_ref().and_then(|ac| ac.tracker.expected());
        if let (true, Some(e)) = (self.swaps_letter, &mut expected) { e.letter = true; }
        let fresh = match &self.imservice {
            Some(im) if im.is_active() => im.text_before_cursor()
                .map(|b| in_place(&b, &edit.deleted, expected.as_ref()))
                .unwrap_or(false),
            _ => return false,
        };
        // (a BackSpace key ahead of an edit: the address bar doesn't tell what it left)
        let address = matches!((&self.autocorrect, &self.imservice), (Some(ac), Some(im)) if ac.careful(im) == Some(Careful::Address));
        let first = if edit.deleted.is_empty() || (address && erase && fresh) { First::Nothing }
            else if erase { edit.deleted.chars().last().filter(|_| self.erase_keycode.is_some()).map(First::Erase).unwrap_or(First::Nothing) }
            else if !typed.is_empty() { First::Text(typed.clone()) }
            else if edit.insert.ends_with(' ') && !edit.deleted.ends_with(' ') { First::Text(" ".into()) }
            else { First::Nothing };
        let reported = self.imservice.as_ref().and_then(|im| im.text_before_cursor());
        if let (Some(reported), true) = (reported, first != First::Nothing) {
            let last = self.autocorrect.as_ref().and_then(|ac| ac.last_commit.as_deref());
            let before = text_before_word(Some(&reported), last, &edit.deleted).map(|b| b + &first.after(&edit.deleted));
            match &first {
                First::Text(t) => if let Ok(t) = CString::new(t.clone()) { self.commit_text(t); },
                First::Erase(_) => self.press_erase(time),
                First::Nothing => {},
            }
            if let Some(im) = self.imservice.as_mut() {
                let deleted = first.after(&edit.deleted);
                let edit = Edit { delete_bytes: deleted.len() as u32, deleted, insert: edit.insert };
                self.waiting = Some(Waiting { edit, erase, pick: !erase && typed.is_empty(), asked: false, around: None, typed: String::new(), before, serial: im.serial(), ticks: 0, field: im.activations(), since: std::time::Instant::now(), expected, first });
            }
            return true;
        }
        // GTK3 does not tell when a tap moves its cursor (seen on the wire,
        // 2026-12-23), so after a pause its last report may be old: a text of
        // no letters makes it report again. No answer: as before.
        let ask = fresh && self.paused;
        if (!fresh || ask) && !edit.deleted.is_empty() {
            if let Some(im) = self.imservice.as_mut().filter(|im| im.text_before_cursor().is_some()) {
                // the app does report its text, only not this far yet
                if let (false, Some(ac)) = (fresh, &mut self.autocorrect) {
                    ac.late_reports |= ac.last_commit.is_some() && ac.our_serial != Some(im.serial());
                }
                let since = self.autocorrect.as_ref().filter(|ac| !ask && ac.our_serial == Some(im.serial()))
                    .map(|ac| ac.unreported_since).unwrap_or_else(std::time::Instant::now);
                let last = self.autocorrect.as_ref().and_then(|ac| ac.last_commit.as_deref());
                let before = text_before_word(im.text_before_cursor().as_deref(), last, &edit.deleted).map(|b| b + &edit.deleted);
                if ask { let _ = im.commit_string(&CString::default()); }
                let _ = im.commit();
                self.waiting = Some(Waiting { edit, erase, pick: !erase && typed.is_empty(), asked: ask, around: im.text_around_cursor(), typed, before, serial: im.serial(), ticks: 0, field: im.activations(), since, expected, first: First::Nothing });
                return true;
            }
        }
        self.send_edit(edit, text, fresh || self.erase_keycode.is_none(), time)
    }

    /// Chromium tells what stands in its address bar only when asked, and
    /// deletes nothing it has not told of. So it is asked as soon as a
    /// correction is in: a Backspace can then take it back.
    fn ask_the_address_bar(&mut self) {
        let busy = self.waiting.is_some() || self.pending.is_held() || self.held_pick.is_some();
        if let (Some(ac), Some(im), false) = (&self.autocorrect, &mut self.imservice, busy) {
            if ac.careful(im) != Some(Careful::Address) || !ac.replaced { return; }
            let known = match (&ac.last_commit, im.text_before_cursor()) { (Some(c), Some(b)) => b.ends_with(c.as_str()), _ => true };
            if !known { let _ = im.commit(); }
        }
    }

    /// Sends an edit: as one deletion and insertion (`atomic`), or with
    /// BackSpace keys and the insertion held until they have landed
    fn send_edit(&mut self, edit: Edit, text: CString, atomic: bool, time: Timestamp) -> bool {
        self.note_sent();
        if let (Some(e), Some(im)) = (self.erased.as_mut().filter(|e| e.was.is_some() && e.left.ends_with(&edit.insert)), &self.imservice) { e.undone = Some(im.serial()); }
        if !atomic {
            if let Some(kc) = self.erase_keycode.clone() {
                self.select_keymap(kc.keymap_idx, time);
                for _ in edit.deleted.chars() {
                    self.virtual_keyboard.switch(kc.code, PressType::Pressed, time);
                    self.virtual_keyboard.switch(kc.code, PressType::Released, time);
                }
            }
            // BackSpaces went out as key events: the commit follows once the
            // app shows them applied (watch_held), or with the next key
            self.pending.hold(text);
            let serial = self.imservice.as_ref().map(|im| im.serial()).unwrap_or(0);
            let (field, before) = self.imservice.as_ref()
                .map(|im| (im.activations(), im.text_before_cursor()))
                .unwrap_or((0, None));
            let last = self.autocorrect.as_ref().and_then(|ac| ac.last_commit.as_deref());
            let before = text_before_word(before.as_deref(), last, &edit.deleted);
            self.held_pick = Some(HeldPick { deleted: edit.deleted.clone(), serial, ticks: 0, field, before });
            return true;
        }
        let im = match self.imservice.as_mut() {
            Some(im) => im,
            None => return false,
        };
        let bytes = im.bytes_before_cursor(&edit.deleted).unwrap_or(edit.delete_bytes);
        let ok = im.delete_surrounding_text(bytes, 0)
            .and_then(|()| im.commit_string(&text))
            .and_then(|()| im.commit())
            .is_ok();
        let serial = im.serial();
        if let Some(ac) = &mut self.autocorrect {
            ac.note_text(serial, Some(&edit.insert));
            ac.replaced = !edit.deleted.is_empty();
        }
        if matches!((&self.autocorrect, &self.imservice), (Some(ac), Some(im)) if ac.careful(im) == Some(Careful::Address)) {
            for ms in [25, 60, 120, 240] { later(std::time::Duration::from_millis(ms), |s| s.ask_the_address_bar()); }
        }
        ok
    }

    /// Sends a waiting edit now if the app's text ends with its word.
    /// Otherwise the keys go out as typed: BackSpaces would eat other letters
    /// (the owner went back in the text, the app emptied its field), and a
    /// correction not made is the smaller harm.
    fn flush_waiting(&mut self) { self.send_waiting(false) }

    /// Voice typing or a paste is about to write into the app, or has written.
    /// An edit is bound to no text: made while other letters come in, it takes
    /// one of those. What waits goes out as typed, and nothing is mended until
    /// a second after the end.
    pub fn text_from_outside(&mut self, coming: bool) {
        self.outside_until = Some(std::time::Instant::now() + if coming { OUTSIDE_AT_MOST } else { OUTSIDE_AFTER });
        self.flush_waiting();
        self.flush_pending();
        if let Some(ac) = &mut self.autocorrect { ac.tracker.outside_text(None); }
        self.autocorrect_update_strip();
        if !coming {
            self.look_again_soon();
            later(OUTSIDE_AFTER + std::time::Duration::from_millis(20), |s| { s.ask_app(); s.look_again_soon(); });
        }
    }

    /// The words above the keys, from the app's own text: the tracker forgot
    /// it when other text came in, and forgets every key until that is over
    fn look_again_soon(&mut self) {
        self.ask_app();
        later(PICK_ANSWER, |s| {
            if s.outside_comes() || s.last_key.elapsed() < PICK_ANSWER || s.waiting.is_some() || s.pending.is_held() { return; }
            if let (Some(ac), Some(im)) = (&mut s.autocorrect, s.imservice.as_ref().filter(|im| im.is_active() && !im.has_selection())) {
                // (a word swiped or typed since is followed already)
                if ac.tracker.word().is_empty() && ac.wanted(im) != (false, false) { if let Some(before) = im.text_before_cursor() { ac.tracker.adopt(&before); } }
            }
            s.autocorrect_update_strip();
        });
    }

    /// ... and has not told of its end yet
    fn outside_comes(&self) -> bool { self.outside_until.map(|t| t.saturating_duration_since(std::time::Instant::now()) > OUTSIDE_AFTER).unwrap_or(false) }

    fn outside_writes(&self) -> bool { self.outside_until.map(|t| std::time::Instant::now() < t).unwrap_or(false) }

    fn send_waiting(&mut self, whole: bool) {
        let mut w = match self.waiting.take() { Some(w) => w, None => return };
        // the word stays as it was, but the next one must not stick to it
        if w.pick && w.first == First::Nothing && w.typed.chars().next().map(char::is_alphanumeric).unwrap_or(false) { w.typed.insert(0, ' '); }
        let time = self.last_time;
        let report = match &self.imservice {
            Some(im) if im.is_active() && im.activations() == w.field => im.text_before_cursor(),
            _ => {
                // its field lost the focus: the word stands there as typed,
                // the keys after it wait for the field's return
                if let (false, Ok(commit)) = (w.typed.trim().is_empty(), CString::new(w.typed)) {
                    self.parked = Some(Parked { commit, before: w.before, since: std::time::Instant::now(), ticks: 0 });
                }
                return;
            },
        };
        let whole = whole || match (&self.autocorrect, &self.imservice) {
            (Some(ac), Some(im)) => im.answers_at_once() && im.serial() == w.serial && ac.app_is_silent(w.serial),
            _ => false,
        };
        // (a report since then: only an app without one may be edited unseen)
        let late = too_late(w.since.elapsed(), self.imservice.as_ref().map(|im| im.serial() != w.serial).unwrap_or(true), w.pick);
        // (how late, never what: to see on a phone how often a correction is lost to this)
        if late { log_print!(logging::Level::Info, "edit dropped: the app answered after {} ms", w.since.elapsed().as_millis()); }
        if !late && !self.outside_writes() && (whole || report.as_deref().map(|b| w.shown_in(b)).unwrap_or(false)) {
            if let Ok(text) = CString::new(w.edit.insert.clone()) { self.send_edit(w.edit, text, true, time); }
            return;
        }
        // GTK3 deletes selected text when it gets even an empty text: then
        // the selection was what the key or the strip was meant to replace
        let cut = w.asked && match (&w.around, self.imservice.as_ref().and_then(|im| im.text_around_cursor())) {
            (Some(was), Some(now)) => cut_out(was, &now),
            _ => false,
        };
        if cut && w.pick { w.typed = w.edit.insert.clone(); }
        let report = report.unwrap_or_default();
        // only a Space, and the field was emptied under it (Send): not wanted there
        let typed = if report.is_empty() && w.typed.trim().is_empty() { String::new() } else { w.typed };
        let mut now = match (&self.autocorrect, w.before) {
            (Some(ac), Some(before)) if !ac.tracker.contradicts(&report) => before,      // just late
            _ => report,
        };
        if w.erase {
            // (nor did the owner turn a correction down)
            if let Some(ac) = &mut self.autocorrect { ac.engine.personal.forget_newest(); }
            if w.first == First::Nothing && !cut && self.erase_keycode.is_some() {
                self.press_erase(time);
                now.pop();
            }
        }
        if let (false, Ok(text)) = (typed.is_empty(), CString::new(typed.clone())) { self.commit_text(text); }
        if let Some(ac) = &mut self.autocorrect { ac.tracker.adopt(&(now + &typed)); }
    }

    fn press_erase(&mut self, time: Timestamp) {
        if let Some(kc) = self.erase_keycode.clone() {
            self.note_sent();
            self.select_keymap(kc.keymap_idx, time);
            self.virtual_keyboard.switch(kc.code, PressType::Pressed, time);
            self.virtual_keyboard.switch(kc.code, PressType::Released, time);
        }
    }

    /// A key while an edit is on its way: it joins the edit's text, so that
    /// it cannot overtake it. True if it did.
    fn join_key(&mut self, data: &SubmitData, time: Timestamp) -> bool {
        let here = self.imservice.as_ref().filter(|im| im.is_active()).map(|im| im.activations());
        let field = self.waiting.as_ref().map(|w| w.field).or(self.held_pick.as_ref().map(|h| h.field));
        if field.is_none() || field != here { return false; }
        let held = match (&self.waiting, &self.pending.0) {
            (Some(w), _) => w.edit.insert.clone(),
            (None, Some(t)) => match t.to_str() { Ok(t) => t.to_string(), Err(_) => return false },
            _ => return false,
        };
        let (ac, im) = match (&mut self.autocorrect, &self.imservice) {
            (Some(ac), Some(im)) => (ac, im),
            _ => return false,
        };
        let (want_ac, _) = ac.wanted(im);
        ac.tracker.on_key_time(time.0, true);
        ac.tracker.note_tap(self.tap.take());
        let mut held = held;
        let joined = match data {
            SubmitData::Text(text) => match text.to_str() {
                Ok(t) => {
                    let edit = ac.tracker.on_text(t, &ac.engine, want_ac, None);
                    join_held(&mut held, edit.as_ref(), t)
                },
                Err(_) => return false,
            },
            // a BackSpace has to wait its turn; it follows the edit out
            _ => return false,
        };
        if !joined { return false; }
        match &mut self.waiting {
            Some(w) => {
                w.edit.insert = held;
                if let SubmitData::Text(t) = data { w.typed.push_str(t.to_str().unwrap_or("")); }
            },
            None => self.pending.0 = CString::new(held).ok(),
        }
        true
    }

    /// Sends the commit a BackSpace-fallback edit held back
    fn flush_pending(&mut self) {
        let held = self.held_pick.take();
        let field = self.imservice.as_ref().filter(|im| im.is_active()).map(|im| im.activations());
        let text = self.pending.take();
        match flush_decision(text.clone(), held.as_ref().map(|h| h.field), field) {
            Flush::Send(t) => self.commit_text(t),
            Flush::Park => self.parked = text.map(|commit| Parked {
                commit,
                before: held.and_then(|h| h.before),
                since: std::time::Instant::now(),
                ticks: 0,
            }),
            Flush::Nothing => {},
        }
    }

    /// Sends a parked commit if its field has the focus again
    fn deliver_parked(&mut self) {
        if self.parked.as_ref().map(|p| p.since.elapsed() > PARKED_FOR).unwrap_or(false) {
            self.parked = None;
        }
        let here = match (&self.parked, &self.imservice, &self.autocorrect) {
            (Some(p), Some(im), Some(ac)) =>
                ac.wanted(im).0 && p.belongs_in(im.text_before_cursor().as_deref()),
            _ => false,
        };
        if here {
            if let Some(p) = self.parked.take() {
                let now = p.before.unwrap_or_default() + p.commit.to_str().unwrap_or("");
                self.commit_text(p.commit);
                if let Some(ac) = &mut self.autocorrect { ac.tracker.adopt(&now); }
            }
        }
    }

    /// The time of the last key plus what passed since
    fn now(&self) -> Timestamp { Timestamp(self.last_time.0.wrapping_add(self.last_key.elapsed().as_millis() as u32)) }

    fn note_sent(&mut self) {
        let now = self.now();
        if let Some(ac) = &mut self.autocorrect { ac.tracker.note_sent(now.0); }
    }

    fn commit_text(&mut self, text: CString) {
        self.note_sent();
        let im = match self.imservice.as_mut() {
            Some(im) => im,
            None => return,
        };
        let _ = im.commit_string(&text).and_then(|()| im.commit());
        let serial = im.serial();
        if let Some(ac) = &mut self.autocorrect {
            ac.note_text(serial, text.to_str().ok());
        }
    }

    fn autocorrect_update_strip(&mut self) {
        let code = self.codes.pick(self.field());
        let copied = if self.is_secret_field() { None } else { self.clip.pick(self.field()) };
        // what goes when the finger lifts stands alone; what went comes first
        let gone = match self.sliding {
            Some(n) => Some(Pick::Deleting(self.around_erase().map(|(_, left, _)| crate::erased::last_words(&left, n).to_string()).unwrap_or_default())),
            None => {
                if self.erased.as_ref().map(|e| e.since.elapsed() >= crate::erased::KEPT_FOR).unwrap_or(false) { self.erased = None; }
                self.restorable()
            },
        };
        let outside = self.outside_writes();
        if let Some(ac) = &mut self.autocorrect {
            ac.adds_only = outside;
            ac.update_strip(self.imservice.as_deref(), self.parked.as_ref(), code, copied, gone);
        }
    }

    /// The text field in focus
    pub fn field(&self) -> Option<u32> { self.imservice.as_ref().filter(|im| im.is_active()).map(|im| im.activations()) }

    /// The code from an SMS came, went, or may be shown now
    pub fn show_code(&mut self) {
        let (field, secret) = (self.field(), self.is_secret_field());
        // Ctrl was meant for the app it was tapped in
        if self.modifiers_field != field { self.clear_all_modifiers(); }
        let code = self.codes.pick(field);
        let ac = match &mut self.autocorrect { Some(ac) => ac, None => return };
        ac.drop_old_strip(field, secret);
        let copied = if secret { None } else { self.clip.pick(field) };
        if code.is_none() && copied.is_none() && !matches!(ac.strip[0], Some(Pick::Code(_)) | Some(Pick::Copied(_))) { return; }
        // (nothing of the field before this one next to it)
        if let Some(im) = self.imservice.as_deref().filter(|im| im.is_active() && im.activations() != ac.activations) { ac.sync(im, None); }
        self.autocorrect_update_strip();
    }

    /// The code goes out as it is. The tracker starts afresh, as after a
    /// moved cursor, and learns nothing from the word the code stands in.
    fn type_code(&mut self, code: &crate::sms_code::Code) {
        let text = self.codes.take(code, self.field());
        self.type_unlearned(text);
    }

    /// The copied text, once
    fn type_copied(&mut self, copied: &crate::copied::Copied) {
        let still = !self.is_secret_field() && self.clip.pick(self.field()).map(|p| matches!(&p, Pick::Copied(c) if c.text() == copied.text())).unwrap_or(false);
        self.clip.forget();
        self.type_unlearned(if still { Some(copied.text().to_string()) } else { None });
    }

    fn type_unlearned(&mut self, text: Option<String>) {
        self.spaced = None;
        if let Some(text) = text.and_then(|t| CString::new(t).ok()) {
            // (a pasted command makes the line one)
            if self.at_agents_prompt() { if let Some(ac) = &mut self.autocorrect { ac.tracker.outside_text(text.to_str().ok()); } }
            self.text_from_outside(false);
            self.note_sent();
            if let Some(im) = self.imservice.as_mut() {
                let _ = im.commit_string(&text).and_then(|()| im.commit());
                let serial = im.serial();
                if let Some(ac) = &mut self.autocorrect {
                    ac.note_text(serial, None);
                    ac.tracker.reset();
                    ac.tracker.private_key();
                }
            }
        }
        self.autocorrect_update_strip();
    }

    /// While the screen is recorded: keys pressed for a password don't light up
    pub fn hides_presses(&self) -> bool { self.is_secret_field() && crate::sms_code::filmed() }

    /// Does sliding on the space bar move the cursor? In every field: only
    /// arrow keys go out. Never with a modifier held.
    pub fn space_slides(&self) -> bool {
        self.modifiers_active.is_empty() && self.autocorrect.as_ref().map(|ac| ac.setting("space-moves-cursor")).unwrap_or(false)
    }

    /// `steps` letters to the right, or to the left
    pub fn move_cursor(&mut self, steps: i32, time: Timestamp) {
        if steps == 0 { return; }
        self.last_time = time;
        self.last_key = std::time::Instant::now();
        // whatever was still on its way belongs where the cursor was
        self.flush_waiting();
        self.flush_pending();
        self.deliver_parked();
        self.note_sent();
        self.erased = None;
        if let Some(ac) = &mut self.autocorrect { ac.tracker.reset(); }
        let key = crate::keyboard::arrow(steps > 0);
        self.select_keymap(key.keymap_idx, time);
        for _ in 0..steps.abs() {
            self.virtual_keyboard.switch(key.code, PressType::Pressed, time);
            self.virtual_keyboard.switch(key.code, PressType::Released, time);
        }
        self.autocorrect_update_strip();
    }

    /// May a swipe start here? Never with a modifier held.
    pub fn swipe_wanted(&self) -> bool {
        self.modifiers_active.is_empty() && match (&self.autocorrect, &self.imservice) {
            (Some(ac), Some(im)) => ac.swipe_wanted(im),
            _ => false,
        }
    }

    /// The finger has left its key. Chromium does not tell when its page has
    /// emptied the field; asked now, it answers before the finger lifts, and
    /// the first word gets its capital.
    pub fn swipe_begins(&mut self) {
        self.held_letter = None;
        self.erased = None;
        if self.waiting.is_some() || self.pending.is_held() { return; }
        if let Some(im) = self.imservice.as_mut().filter(|im| im.is_active()) { let _ = im.commit(); }
    }

    /// The word a path over the keys means goes into the text
    pub fn submit_swipe(&mut self, keys: &crate::swipe::Keys, path: &[(f32, f32)], shifted: bool, time: Timestamp) {
        self.last_time = time;
        self.last_key = std::time::Instant::now();
        self.flush_waiting();
        self.flush_pending();
        self.deliver_parked();
        let outside = self.outside_writes();
        self.spaced = None;
        let (ac, im) = match (&mut self.autocorrect, &self.imservice) {
            (Some(ac), Some(im)) if ac.swipe_wanted(im) => (ac, im),
            _ => return,
        };
        // (a swipe after a pause leaves the word before it alone)
        let begins_late = ac.tracker.long_rested(time.0);
        let careful = careful_place(im);
        if careful { ac.begin_key(im, Some(time)); }
        let after = ac.tracker.previous_for_swipe().and_then(|p| ac.engine.after_word(&p));
        let swiper = ac.swiper.get_or_insert_with(autocorrect::load_swiper);
        let words: Vec<String> = swiper.decode(keys, path, after.as_deref(), 8).into_iter().map(|(w, _)| w.to_string()).filter(|w| !ac.engine.own.hides(w)).take(3).collect();
        if !careful { ac.note_caps(im); ac.begin_key(im, Some(time)); }
        // (a terminal tells nothing of its text: after a pause the word before
        // is still a word, and this one gets its space)
        let terminal = im.purpose() == imservice::ContentPurpose::Terminal;
        ac.tracker.on_key_time(time.0, terminal || im.text_before_cursor().is_some());
        ac.engine.fix_i = ac.i_wanted(im);
        // (while other text comes in, an "i" before the word stays as it is)
        let (prose, want_ac) = ((ac.prose_field(im) || (ac.agent(im) && !begins_late)) && !outside, ac.wanted(im).0);
        ac.engine.fix_contractions = ac.setting("contractions");
        let before = ac.text_before(im);
        if let Some(edit) = ac.tracker.swipe(&words, shifted, if prose { Some((&ac.engine, want_ac)) } else { None }, before.as_deref()) {
            // (with an "I" to put right before it: the swiped word goes out
            // first, as the Space of a correction does)
            let typed = if edit.deleted.is_empty() { String::new() } else { ac.tracker.swiped_text().unwrap_or_default() };
            self.apply_edit(edit, false, typed, time);
        }
        self.autocorrect_update_strip();
    }

    /// A suggestion is held: ask whether to hide it for good
    pub fn hold_suggestion(&mut self, index: usize) {
        let ac = match &mut self.autocorrect { Some(ac) if ac.asking.is_none() => ac, _ => return };
        let question = match ac.strip.get(index).cloned().flatten() {
            Some(Pick::Word(w)) if ac.engine.is_taught(&w) => Pick::Unlearn(w),
            Some(Pick::Word(w)) | Some(Pick::Next(w)) | Some(Pick::Whole(w)) => Pick::Hide(w),
            Some(Pick::Emoji(e)) => Pick::Hide(e.to_string()),
            _ => return,
        };
        ac.asking = Some((question, ac.strip.clone(), std::time::Instant::now()));
        self.autocorrect_update_strip();
        later(ASKS_FOR + std::time::Duration::from_millis(50), |s| s.autocorrect_update_strip());
    }

    /// A tap on the strip. True if its commit is held behind BackSpace
    /// key events: the caller then runs watch_held().
    pub fn pick_suggestion(&mut self, index: usize) -> bool {
        self.flush_waiting();
        self.flush_pending();
        let now = self.now();
        let (ac, imservice) = match (&mut self.autocorrect, &mut self.imservice) {
            (Some(ac), Some(im)) if im.is_active() => (ac, im),
            _ => return false,
        };
        let pick = match ac.strip.get(index).cloned().flatten() {
            Some(p) => p,
            None => return false,
        };
        if ac.asked.map(|t| t.elapsed() < ASKED_JUST_NOW).unwrap_or(false) { return false; }
        if let Pick::Code(code) = &pick { self.type_code(code); return false; }
        if let Pick::Copied(c) = &pick { self.type_copied(c); return false; }
        if let Pick::Deleting(_) = &pick { return false; }
        if let Pick::Hide(_) | Pick::Unlearn(_) | Pick::Keep = &pick {
            match &pick { Pick::Hide(w) => ac.engine.hide(w), Pick::Unlearn(w) => ac.engine.personal.remove(w), _ => {} }
            ac.asking = None;
            self.autocorrect_update_strip();
            return false;
        }
        if let Pick::Restore(text) = pick {
            if self.ask_app() { later(PICK_ANSWER, move |s| s.restore(&text)); } else { self.restore(&text); }
            return false;
        }
        if imservice.has_selection() {
            self.autocorrect_update_strip();
            return false;
        }
        if let Pick::Whole(word) = pick {
            let tapped = match ac.tapped.clone() { Some(t) => t, None => return false };
            if imservice.answers_at_once() { self.replace_tapped(&word, &tapped); return false; }
            // this app tells of a moved cursor or a selection only when asked:
            // the owner may have tapped somewhere else since
            let _ = imservice.commit();
            glib::timeout_add_local_once(PICK_ANSWER, move || {
                if let Some(k) = crate::sms_code::keyboard() { if let Ok(mut s) = k.try_borrow_mut() { s.replace_tapped(&word, &tapped); } }
            });
            return false;
        }
        // the owner may have gone elsewhere in the text since the strip was
        // drawn: then it shows the wrong word, draw it again
        let was = (ac.tracker.word().to_string(), ac.tracker.can_undo());
        ac.begin_key(imservice, Some(now));
        self.paused = ac.tracker.rested(now.0);
        if (ac.tracker.word(), ac.tracker.can_undo()) != (was.0.as_str(), was.1) {
            self.autocorrect_update_strip();
            return false;
        }
        // (no Space goes first there, whose report would show that the focus is
        // still here: ask before the word is taken out)
        if matches!(pick, Pick::Short(_)) && !ac.tracker.short_forms { self.paused = true; }
        if let Pick::Rescue(_) = pick { self.parked = None; }
        if let Some(edit) = ac.tracker.pick(&pick, &mut ac.engine) {
            let time = self.last_time;
            self.apply_edit(edit, false, String::new(), time);
        }
        self.autocorrect_update_strip();
        self.held_pick.is_some()
    }

    /// The cursor was put somewhere else, or a field with text in it got the
    /// focus. In the middle of a word the strip offers what it may have been
    /// meant to be.
    fn look_at_tap(&mut self) {
        if self.waiting.is_some() || self.pending.is_held() || self.parked.is_some() || self.last_key.elapsed() < TAP_AFTER { return; }
        let (ac, im) = match (&mut self.autocorrect, &self.imservice) {
            (Some(ac), Some(im)) if ac.prose_field(im) => (ac, im),
            _ => return,
        };
        let tapped = im.text_both_sides().and_then(|(l, r)| Tapped::new(&l, &r)).map(|t| (im.activations(), t));
        if tapped.is_none() && ac.tapped.is_none() && !im.has_selection() { return; }
        ac.sync(im, None);
        ac.tapped = tapped;
        self.autocorrect_update_strip();
    }

    /// The word under the cursor gives way as a whole, in one edit. Only while
    /// the app still shows the text the offer was made for, with nothing selected.
    fn replace_tapped(&mut self, word: &str, offered: &(u32, Tapped)) {
        if self.outside_writes() { return; }
        let (ac, im) = match (&mut self.autocorrect, &mut self.imservice) {
            (Some(ac), Some(im)) if ac.prose_field(im) => (ac, im),
            _ => return,
        };
        let there = ac.tapped.take().filter(|t| t == offered).filter(|(f, t)| *f == im.activations() && im.text_both_sides().map(|(l, r)| t.stands(&l, &r)).unwrap_or(false));
        if let (Some((_, t)), Ok(text)) = (there, CString::new(word)) {
            let _ = im.delete_surrounding_text(t.before as u32, t.after as u32)
                .and_then(|()| im.commit_string(&text))
                .and_then(|()| im.commit());
            // (as after a moved cursor: the next key looks at the app's text)
            ac.note_text(im.serial(), None);
            ac.replaced = true;
            ac.tracker.reset();
            self.last_key = std::time::Instant::now();
        }
        self.autocorrect_update_strip();
    }

    /// Chromium does not tell when a tap moves its cursor, so it is asked now
    /// and then: only near the owner's last key or a new focus, and only where
    /// words are offered. False: enough for now.
    fn ask_for_cursor(&mut self) -> bool {
        let busy = self.waiting.is_some() || self.pending.is_held() || self.held_pick.is_some() || self.last_key.elapsed() < TAP_AFTER;
        if self.last_key.elapsed() > ASK_FOR && self.focus_since.elapsed() > ASK_FOR {
            // (nobody will tell of the next tap, so the offer goes)
            if self.autocorrect.as_mut().and_then(|ac| ac.tapped.take()).is_some() { self.autocorrect_update_strip(); }
            return false;
        }
        match (&self.autocorrect, &mut self.imservice) {
            (Some(ac), Some(im)) if ac.prose_field(im) && ac.wanted(im).1 && !im.answers_at_once() => {
                if !busy { let _ = im.commit(); }
                true
            },
            _ => false,
        }
    }

    /// Is an edit waiting whose key went out ahead of it?
    fn follows_a_key(&self) -> bool { self.waiting.as_ref().map(|w| w.first != First::Nothing).unwrap_or(false) }

    /// One look at a held strip pick. False when there is nothing left to watch.
    /// `tick`: HELD_PICK_TICK_MS went by since the last one that counted.
    /// `ask`: time to ask an app that does not report by itself.
    pub fn poll_held_pick(&mut self, tick: bool, ask: bool) -> bool {
        if let Some(w) = &mut self.waiting {
            if tick { w.ticks += 1; }
            let step = match &self.imservice {
                Some(im) if im.is_active() && im.activations() == w.field => {
                    // (Qt6 is silent after a deletion with an insertion: the text is what we made it)
                    let ours = self.autocorrect.as_ref().map(|ac| ac.replaced && !ac.late_reports && ac.our_serial == Some(im.serial())
                        && ac.last_commit.as_deref().map(|c| whole_word_before(c, &w.edit.deleted)).unwrap_or(false)).unwrap_or(false);
                    let ours = ours || (w.ticks >= ASKED_TICKS && self.autocorrect.as_ref().map(|ac| ac.app_is_silent(im.serial())).unwrap_or(false));
                    let ours = ours && im.answers_at_once();      // never blind in Chromium: it would delete nothing, or the wrong text
                    let ours = if w.asked { w.ticks >= ASKED_TICKS && im.serial() == w.serial } else { ours };
                    let shown = im.text_before_cursor().filter(|b| w.shown_in(b));
                    // (a held letter within a word is no word of its own)
                    let letter = w.expected.as_ref().map(|e| e.letter).unwrap_or(false);
                    if letter && shown.is_some() && im.serial() != w.serial { Wait::Send }
                    else { waiting_step(shown.as_deref(), &w.edit.deleted, im.serial() != w.serial, ours, w.ticks) }
                },
                _ => Wait::BackSpaces,      // flush_waiting drops it
            };
            if step == Wait::Keep {
                // Chromium tells its text only when asked
                if w.first != First::Nothing && ask {
                    if let Some(im) = self.imservice.as_mut().filter(|im| !im.answers_at_once()) { let _ = im.commit(); }
                }
                return true;
            }
            self.send_waiting(step == Wait::Send);
            self.autocorrect_update_strip();
            return self.held_pick.is_some() || self.parked.is_some();
        }
        if self.held_pick.is_none() { return self.poll_parked(); }
        let hp = match &mut self.held_pick {
            Some(h) => h,
            None => return false,
        };
        if !self.pending.is_held() {
            // a key press or release sent it already
            self.held_pick = None;
            return false;
        }
        hp.ticks += 1;
        let (before, serial) = match &self.imservice {
            Some(im) if im.is_active() && im.activations() == hp.field =>
                (im.text_before_cursor(), im.serial()),
            _ => {
                // the field went away: flush_pending parks it
                self.flush_pending();
                return self.poll_parked();
            },
        };
        if !held_pick_due(before.as_deref(), &hp.deleted, serial != hp.serial, hp.ticks, HELD_PICK_TICKS) {
            return true;
        }
        self.flush_pending();
        self.autocorrect_update_strip();
        false
    }

    /// One look for the field of a parked commit. False: stop looking (a
    /// key press looks again, and the strip still offers it).
    fn poll_parked(&mut self) -> bool {
        if let (Some(_), Some(ac), Some(im)) = (&self.parked, &mut self.autocorrect, &self.imservice) {
            // only for the new field: between keys a lagging report must not
            // be read as one commit behind
            if im.is_active() && im.activations() != ac.activations { ac.sync(im, None); }
        }
        self.deliver_parked();
        self.autocorrect_update_strip();
        match &mut self.parked {
            Some(p) => { p.ticks += 1; p.ticks < PARKED_TICKS },
            None => false,
        }
    }

    /// Sends a submit text event if possible;
    /// otherwise sends key press and makes a note of it
    pub fn handle_press(
        &mut self,
        key_id: KeyStateId,
        data: SubmitData,
        keycodes: &Vec<KeyCode>,
        time: Timestamp,
    ) {
        crate::comma_menu::hide();
        let menu = std::mem::take(&mut self.menu_key);
        // its turn was before this key
        // another key while the signs of the full stop are open: the one under the finger
        if self.choices.as_ref().map(|c| c.letter == ".").unwrap_or(false) {
            if let Some(c) = self.choices.take() { self.apply_choice(c); }
        }
        self.type_comma(time);
        if let SubmitData::Text(t) = &data {
            let waits = match t.as_bytes() { b"." => self.holds_symbols(), t => (menu || t == b",") && !self.is_secret_field() };
            if waits && self.modifiers_active.is_empty() {
                self.comma_presses = self.comma_presses.wrapping_add(1);
                self.comma = Some(crate::comma_menu::HeldComma { key: key_id, text: (*t).clone(), keycodes: keycodes.clone(), field: self.field(), press: self.comma_presses, watched: false, held: false });
                return;
            }
        }
        self.press(key_id, data, keycodes, time)
    }

    /// The comma of a key that was not held long enough for the menu
    fn type_comma(&mut self, time: Timestamp) {
        // (not into a field that came up under the finger)
        let field = self.field();
        if let Some(k) = self.comma.take().filter(|k| !k.held && k.field == field) {
            self.press(k.key, SubmitData::Text(&k.text), &k.keycodes, time);
        }
    }

    fn press(
        &mut self,
        key_id: KeyStateId,
        data: SubmitData,
        keycodes: &Vec<KeyCode>,
        time: Timestamp,
    ) {
        let mods_are_on = !self.modifiers_active.is_empty();
        let erase = matches!(data, SubmitData::Erase);
        // another key while BackSpace or a letter is down: that one is not held
        self.erasing = None;
        self.choices = None;
        self.sliding = None;
        // (the finger slid from BackSpace and lifted a moment ago)
        if let Some(n) = self.slid.take() { if self.told_since_erase() { self.erase_words(n); } }
        self.erased = if erase && !mods_are_on && self.erases_words() { self.text_at_erase(time).map(|(field, left, right)| Erased { field, left, right, since: std::time::Instant::now(), was: None, undone: None, offered: false, ours: None, words: false, settled: None }) } else { None };
        if let Some(ac) = &mut self.autocorrect { ac.tapped = None; }
        self.held_letter = match &data {
            SubmitData::Text(t) if !mods_are_on => t.to_str().ok().and_then(|t| self.held(key_id.clone(), t)),
            _ => None,
        };
        self.last_time = time;
        self.last_key = std::time::Instant::now();
        if !mods_are_on && self.join_key(&data, time) {
            self.pressed.push((key_id, SubmittedAction::IMService));
            self.autocorrect_update_strip();
            return;
        }
        self.flush_waiting();
        self.flush_pending();
        self.deliver_parked();

        if !mods_are_on && matches!(&data, SubmitData::Keycodes) && keycodes.first().map(|k| k.code) == Some(ENTER) {
            // (not in a text box: its last report may be older than what was written since, and the "i" is judged by what we sent)
            if let (Some(ac), Some(im)) = (&mut self.autocorrect, &self.imservice) { if im.is_active() && careful_place(im) { ac.begin_key(im, Some(time)); } }
            self.mend_i(false, time);
            if !self.at_agents_prompt() { if let Some(ac) = &mut self.autocorrect { ac.tracker.entered(); } }
        }
        let stop = matches!(&data, SubmitData::Text(t) if t.as_bytes() == b".");
        if !mods_are_on && (self.autocorrect_press(&data, keycodes.first().map(|k| k.code).unwrap_or(0), time) || (stop && self.mend_i(true, time))) {
            self.pressed.push((key_id, SubmittedAction::IMService));
            self.autocorrect_update_strip();
            return;
        }
        if mods_are_on {
            let letter = match &data { SubmitData::Text(t) => t.to_str().ok().and_then(|t| t.chars().next()), _ => self.control_letter.take() };
            let key = line_key_with(letter.filter(|_| self.is_modifier_active(Modifier::Control)));
            if let Some(ac) = &mut self.autocorrect { ac.with_modifier(key); }
        }

        let was_committed_as_text = match (&mut self.imservice, mods_are_on) {
            (Some(imservice), false) => {
                enum Outcome {
                    Submitted(Result<(), imservice::SubmitError>),
                    NotSubmitted,
                }

                let submit_outcome = match data {
                    SubmitData::Text(text) => {
                        Outcome::Submitted(imservice.commit_string(text))
                    },
                    SubmitData::Erase => {
                        /* Delete_surrounding_text takes byte offsets,
                         * so cannot work without get_surrounding_text.
                         * This is a bug in the protocol.
                         */
                        // imservice.delete_surrounding_text(1, 0),
                        Outcome::NotSubmitted
                    },
                    SubmitData::Keycodes => Outcome::NotSubmitted,
                };

                match submit_outcome {
                    Outcome::Submitted(result) => {
                        match result.and_then(|()| imservice.commit()) {
                            Ok(()) => true,
                            Err(imservice::SubmitError::NotActive) => false,
                        }
                    },
                    Outcome::NotSubmitted => false,
                }
            },
            (_, _) => false,
        };

        let submit_action = match was_committed_as_text {
            true => SubmittedAction::IMService,
            false => {
                let keycodes_count = keycodes.len();
                for keycode in keycodes.iter() {
                    self.select_keymap(keycode.keymap_idx, time);
                    let keycode = keycode.code;
                    match keycodes_count {
                        // Pressing a key made out of a single keycode is simple:
                        // press on press, release on release.
                        1 => self.virtual_keyboard.switch(
                            keycode,
                            PressType::Pressed,
                            time,
                        ),
                        // A key made of multiple keycodes
                        // has to submit them one after the other.
                        _ => {
                            self.virtual_keyboard.switch(
                                keycode.clone(),
                                PressType::Pressed,
                                time,
                            );
                            self.virtual_keyboard.switch(
                                keycode.clone(),
                                PressType::Released,
                                time,
                            );
                        },
                    };
                }
                SubmittedAction::VirtualKeyboard(keycodes.clone())
            },
        };
        
        let letters = matches!(submit_action, SubmittedAction::VirtualKeyboard(_));
        self.erasing = if erase && letters && !mods_are_on && self.erases_words() {
            self.imservice.as_ref().map(|im| Erasing {
                key: key_id.clone(), since: std::time::Instant::now(), field: im.activations(), words: 0, word: None, watched: false,
            })
        } else { None };
        if erase && letters && !mods_are_on { self.erase_down = Some((key_id.clone(), self.field())); self.erase_since = std::time::Instant::now(); }
        self.pressed.push((key_id, submit_action));
        self.autocorrect_update_strip();
    }

    fn let_go_of_erase(&mut self) {
        let here = self.field();
        match &self.erase_down { Some((_, field)) if *field != here => {}, _ => return };
        if let Some((key, _)) = self.erase_down.take() {
            self.erasing = None;
            let time = self.now();
            self.handle_release(key, time);
        }
    }

    /// Not where the text is hidden: a slow finger would change a password unseen
    fn holds_symbols(&self) -> bool {
        matches!((&self.autocorrect, &self.imservice), (Some(ac), Some(im)) if im.is_active() && ac.setting("hold-symbols")
            && !im.hint().intersects(imservice::ContentHint::HIDDEN_TEXT | imservice::ContentHint::SENSITIVE_DATA)
            && !matches!(im.purpose(), imservice::ContentPurpose::Password | imservice::ContentPurpose::Pin))
    }

    /// How long a key is held before its symbols show: read at each press, so
    /// Settings counts at once
    pub fn hold_ms(&self) -> u64 {
        self.autocorrect.as_ref().map(|ac| ac.hold_ms()).unwrap_or(SYMBOL_HOLD_MS)
    }

    /// The timer of a letter key ran out: is it still down?
    fn letter_held(&mut self) {
        match &self.held_letter { Some(h) if h.since.elapsed().as_millis() >= h.hold_ms as u128 => {}, _ => return };
        let held = match self.held_letter.take() { Some(h) => h, None => return };
        // (what it becomes is decided when the finger lifts, also with one
        // symbol only: a finger whose lift got lost chooses nothing)
        self.choices = Some(Choices { letter: held.letter, field: held.field, options: held.options, at: 0 });
        crate::drawing::redraw_last();
    }

    /// `with` takes the place of the letter just typed
    /// Swiping: the finger lifts from a letter that was held and nothing was
    /// typed yet, so what was chosen is typed, and not the letter first and
    /// then another in its place (Qt 6 had not reported the letter by then,
    /// and the sign was lost every other time). False: type the letter.
    pub fn type_held(&mut self, c: &Choices) -> bool {
        if c.letter == "." || c.options[c.at] == c.letter || !self.modifiers_active.is_empty() { return false; }
        let here = self.imservice.as_ref().filter(|im| im.is_active()).map(|im| im.activations());
        if !c.field.map(|f| same_field(f, here)).unwrap_or(false) { return false; }
        self.flush_waiting();
        self.flush_pending();
        self.deliver_parked();
        let edit = match &mut self.autocorrect { Some(ac) => ac.tracker.sign(&c.options[c.at]), None => return false };
        let time = self.now();
        self.paused = false;
        self.last_time = time;
        self.last_key = std::time::Instant::now();
        self.apply_edit(edit, false, String::new(), time);
        self.autocorrect_update_strip();
        true
    }

    fn swap_letter(&mut self, letter: &str, with: &str, field: Option<u32>) -> bool {
        let here = self.imservice.as_ref().filter(|im| im.is_active()).map(|im| im.activations());
        if !field.map(|f| same_field(f, here)).unwrap_or(false) { return false; }
        // an edit on its way has the letter in it: leave that alone
        if self.waiting.is_some() || self.pending.is_held() { return false; }
        let edit = match &mut self.autocorrect { Some(ac) => ac.tracker.hold_symbol(letter, with), None => None };
        if let Some(edit) = edit {
            let time = self.now();
            self.paused = false;
            // (no answer from the app: the letter stays, nothing is added)
            self.swaps_letter = true;
            self.apply_edit(edit, false, String::new(), time);
            self.swaps_letter = false;
            self.autocorrect_update_strip();
            return true;
        }
        false
    }

    /// The keys that were down are gone with their layout: nobody will tell
    /// when the finger lifts
    pub fn forget_held_keys(&mut self) {
        self.erasing = None;
        self.held_letter = None;
        self.choices = None;
        self.sliding = None;
        self.repeats = None;
    }

    /// The field and its text on both sides of the cursor
    fn around(&self) -> Option<(u32, String, String)> {
        let im = self.imservice.as_ref().filter(|im| im.is_active())?;
        let (_, right) = im.text_both_sides()?;
        Some((im.activations(), im.text_before_cursor()?, after_cursor(&right)))
    }

    /// ... once BackSpace is down. Qt 6 says nothing of a correction that was
    /// taken back when the cursor is where it was.
    fn around_erase(&self) -> Option<(u32, String, String)> {
        let (field, left, right) = self.around()?;
        let serial = self.imservice.as_ref()?.serial();
        match &self.erased {
            Some(e) if e.field == field && e.told_before_edit(&left, serial) => Some((field, e.left.clone(), right)),
            _ => Some((field, left, right)),
        }
    }

    /// The app has told its text since BackSpace went down
    fn told_since_erase(&self) -> bool {
        match (&self.erased, self.around_erase()) { (Some(e), Some((_, left, _))) => left != e.left || e.was.is_some(), _ => false }
    }

    /// As around(), with what we typed and the app has not told of: Chromium is
    /// a letter behind, Qt 6 silent in a full one-line box
    fn text_at_erase(&mut self, time: Timestamp) -> Option<(u32, String, String)> {
        let (field, left, right) = self.around()?;
        let (ac, im) = (self.autocorrect.as_mut()?, self.imservice.as_ref()?);
        ac.sync(im, Some(time));
        Some((field, ac.tracker.text_now(&left)?, right))
    }

    /// An app that tells its text only when asked
    fn ask_app(&mut self) -> bool {
        match self.imservice.as_mut().filter(|im| im.is_active() && !im.answers_at_once()) { Some(im) => { let _ = im.commit(); true }, None => false }
    }

    /// The finger has left BackSpace to the left. False: not in this app.
    /// None: not yet, an edit is on its way.
    pub fn erase_slide_begins(&mut self, key: KeyStateId, time: Timestamp) -> Option<bool> {
        let here = self.around().map(|(f, _, _)| f);
        if self.erased.is_none() || here.is_none() || self.erased.as_ref().map(|e| e.field) != here { return Some(false); }
        if self.waiting.is_some() || self.pending.is_held() { return None; }
        // a correction taken back on the way teaches nothing: the word is to go
        if let (Some(_), Some(ac)) = (self.erased.as_ref().and_then(|e| e.was.as_ref()), &mut self.autocorrect) { ac.engine.personal.forget_newest(); }
        self.landed = match (&self.erased, self.around()) {
            // (one letter gone, and no correction was taken back on the way)
            (Some(e), Some((_, left, _))) if e.was.is_none() && e.left.strip_prefix(&left[..]).map(|rest| rest.chars().count() == 1).unwrap_or(false) => Some((e.since, left)),
            _ => None,
        };
        // let go of the key: the app must not repeat it
        self.erasing = None;
        self.handle_release(key.clone(), time);
        self.pressed.push((key, SubmittedAction::IMService));
        self.ask_app();
        Some(true)
    }

    pub fn erase_slide(&mut self, words: usize) {
        self.sliding = Some(words);
        self.autocorrect_update_strip();
    }

    /// The finger is up. `known`: it went down on BackSpace, and nothing took it over
    pub fn erase_lifted(&mut self, known: bool) {
        let words = self.sliding.take();
        let since = match &self.erased { Some(e) if known => e.since, _ => { if words.is_some() { self.autocorrect_update_strip(); } return; } };
        if words.is_none() && since.elapsed().as_millis() < HOLD_MS { return; }
        let asked = self.ask_app();
        self.slid = words.filter(|n| *n > 0);
        let go = move |s: &mut Submission| {
            if s.erased.as_ref().map(|e| e.since) != Some(since) { return; }      // a key since: press() did it
            if let Some(n) = s.slid.take() { s.erase_words(n); }
            if let Some(e) = &mut s.erased { e.offered = true; }
            s.ask_app();
            s.autocorrect_update_strip();
        };
        if asked { later(PICK_ANSWER, go); } else { go(self); }
        // the app tells what is left, and later the offer is over
        for wait in [PICK_ANSWER * 2, PICK_ANSWER * 6, crate::erased::KEPT_FOR + PICK_ANSWER] {
            later(wait, move |s| {
                if s.erased.as_ref().map(|e| e.since) != Some(since) { return; }
                if wait == PICK_ANSWER * 6 {
                    match (s.restorable(), &mut s.erased) {
                        (Some(Pick::Restore(t)), Some(e)) => e.settled = Some(t),
                        _ => s.erased = None,
                    }
                }
                s.autocorrect_update_strip();
            });
        }
    }

    /// The words the finger slid over go, in one deletion
    fn erase_words(&mut self, words: usize) {
        if self.outside_comes() { return; }
        let (field, left, right) = match self.around_erase() { Some(a) => a, None => return };
        if !self.erased.as_ref().map(|e| e.field == field && e.follows(&left, &right)).unwrap_or(false) { return; }
        // The app is back at the text from before BackSpace, which it showed
        // without the letter a moment ago. It would work a deletion out from
        // the older one and drop it, so BackSpace takes the letters one by one.
        let since = self.erased.as_ref().map(|e| e.since);
        if let Some((_, shown)) = self.landed.take().filter(|(at, _)| Some(*at) == since && self.erased.as_ref().map(|e| e.left == left).unwrap_or(false)) {
            if self.erase_keycode.is_some() {
                let time = self.now();
                for _ in 0..crate::erased::last_words(&shown, words).chars().count() { self.press_erase(time); }
                if let Some(ac) = &mut self.autocorrect { ac.tracker.reset(); }
                return;
            }
        }
        let gone = crate::erased::last_words(&left, words);
        // (what stands there but was not told is our own)
        let told = self.around().map(|(_, l, _)| l == left).unwrap_or(false);
        let bytes = match self.imservice.as_ref().and_then(|im| if told { im.bytes_before_cursor(gone) } else { Some(gone.len() as u32) }) { Some(b) if b > 0 => b, _ => return };
        self.note_sent();
        if let Some(im) = self.imservice.as_mut() {
            let _ = im.delete_surrounding_text(bytes, 0).and_then(|()| im.commit());
            let serial = im.serial();
            if let Some(e) = self.erased.as_mut().filter(|e| im.answers_at_once() || e.undone == Some(serial)) { e.ours = Some((serial, left[..left.len() - gone.len()].to_string())); }
            if let Some(ac) = &mut self.autocorrect { ac.note_text(serial, None); ac.tracker.reset(); }
        }
    }

    /// What BackSpace took and can be put back
    fn restorable(&self) -> Option<Pick> {
        let e = self.erased.as_ref().filter(|e| e.offered && e.since.elapsed() < crate::erased::KEPT_FOR)?;
        let im = self.imservice.as_ref().filter(|im| im.is_active())?;
        let field = im.activations();
        let (left, right) = if e.words { im.text_outside_selection()? } else { im.text_both_sides()? };
        let (left, right) = match &e.ours { Some((serial, left)) if *serial == im.serial() => (left.clone(), e.right.clone()), _ => (left.replace('\u{a0}', " "), after_cursor(&right)) };
        if field != e.field || self.is_secret_field() { return None; }
        e.gone(&left, &right).map(|t| Pick::Restore(t.to_string()))
    }

    /// Puts it back, if the text is still as it was when that was offered
    fn restore(&mut self, text: &str) {
        let still = matches!(self.restorable(), Some(Pick::Restore(t)) if t == text);
        self.erased = None;
        self.type_unlearned(if still { Some(text.to_string()) } else { None });
    }

    pub fn erases_words(&self) -> bool {
        use imservice::{ContentHint, ContentPurpose::{Alpha, Email, Name, Normal, Url}};
        match (&self.autocorrect, &self.imservice) {
            (Some(ac), Some(im)) => im.is_active() && ac.setting("backspace-words")
                && !im.hint().intersects(ContentHint::HIDDEN_TEXT | ContentHint::SENSITIVE_DATA)
                && matches!(im.purpose(), Normal | Alpha | Email | Name | Url),
            _ => false,
        }
    }

    /// False once there is nothing more to watch
    fn poll_erase(&mut self) -> bool {
        let time = self.now();
        // (the focus moved: the finger that was down is not meant for this field)
        let (serial, before) = match (&self.erasing, self.imservice.as_ref().filter(|im| im.is_active())) {
            (Some(e), Some(im)) if same_field(e.field, Some(im.activations())) => (im.serial(), im.text_before_cursor()),
            _ => {
                // let go: the app would go on repeating the key in the other field
                if let Some(e) = self.erasing.take() { self.handle_release(e.key, time); }
                return false;
            },
        };
        let (key, field, words, held, since_word) = match &self.erasing {
            Some(e) => (e.key.clone(), e.field, e.words, e.since.elapsed().as_millis(),
                e.word.map(|(at, was)| (at.elapsed().as_millis(), was != serial))),
            None => return false,
        };
        match erase_step(held, since_word, words, before.as_deref()) {
            EraseStep::Wait => true,
            EraseStep::Stop => { self.erasing = None; false },
            EraseStep::Word => {
                // let go of the letter key: the app must not repeat it as well
                if since_word.is_none() {
                    self.handle_release(key.clone(), time);
                    self.pressed.push((key.clone(), SubmittedAction::IMService));
                }
                if let Some(kc) = self.erase_keycode.clone() {
                    self.select_keymap(kc.keymap_idx, time);
                    self.virtual_keyboard.set_modifiers_state(Modifiers::CONTROL);
                    self.virtual_keyboard.switch(kc.code, PressType::Pressed, time);
                    self.virtual_keyboard.switch(kc.code, PressType::Released, time);
                    self.update_modifiers();
                }
                self.note_sent();
                if let Some(ac) = &mut self.autocorrect { ac.tracker.reset(); }
                let now = std::time::Instant::now();
                if let Some(e) = &mut self.erased { e.words = true; }
                self.erasing = Some(Erasing { key, since: now, field, words: words + 1, word: Some((now, serial)), watched: true });
                self.autocorrect_update_strip();
                true
            },
        }
    }

    pub fn handle_release(&mut self, key_id: KeyStateId, time: Timestamp) {
        if self.comma.as_ref().map(|k| k.key == key_id).unwrap_or(false) { self.type_comma(time); }
        if self.erasing.as_ref().map(|e| e.key == key_id).unwrap_or(false) { self.erasing = None; }
        if self.erase_down.as_ref().map(|(k, _)| *k == key_id).unwrap_or(false) {
            self.erase_down = None;
            // (the terminal repeats a held key, and nobody tells how often)
            if self.at_agents_prompt() && self.erase_since.elapsed() >= REPEATS_AFTER {
                if let Some(ac) = &mut self.autocorrect { ac.tracker.line_key(LineKey::MayClear); }
            }
        }
        if self.held_letter.as_ref().map(|e| e.key == key_id).unwrap_or(false) { self.held_letter = None; }
        // a held commit with a known word waits for watch_held(), which the
        // layout's release entry starts; anything else goes out now
        if self.held_pick.is_none() {
            self.flush_pending();
        }
        let index = self.pressed.iter().position(|(id, _)| *id == key_id);
        if let Some(index) = index {
            let (_id, action) = self.pressed.remove(index);
            match action {
                // string already sent, nothing to do
                SubmittedAction::IMService => {},
                // no matter if the imservice got activated,
                // keys must be released
                SubmittedAction::VirtualKeyboard(keycodes) => {
                    let keycodes_count = keycodes.len();
                    match keycodes_count {
                        1 => {
                            let keycode = &keycodes[0];
                            self.select_keymap(keycode.keymap_idx, time);
                            self.virtual_keyboard.switch(
                                keycode.code,
                                PressType::Released,
                                time,
                            );
                        },
                        // Design choice here: submit multiple all at press time
                        // and do nothing at release time.
                        _ => {},
                    };
                },
            }
        };
        self.next_key_was();
    }

    /// Ctrl and Alt are for one key, unless they are locked
    fn next_key_was(&mut self) {
        if self.modifiers_active.iter().all(|(_, m)| self.modifiers_locked.contains(m)) { return; }
        let locked = &self.modifiers_locked;
        self.modifiers_active.retain(|(_, m)| locked.contains(m));
        self.update_modifiers();
    }

    /// Off, for the next key, or (tapped twice) until the next tap
    pub fn tap_modifier(&mut self, key_id: KeyStateId, modifier: Modifier, time: Timestamp) {
        let twice = self.modifier_tapped.take().map(|(m, at)| m == modifier && at.elapsed().as_millis() < LOCK_MS).unwrap_or(false);
        if !self.is_modifier_active(modifier) {
            self.handle_add_modifier(key_id, modifier, time);
            self.modifier_tapped = Some((modifier, std::time::Instant::now()));
        } else if twice {
            self.modifiers_locked.insert(modifier);
        } else {
            self.handle_drop_modifier(key_id, modifier, time);
        }
    }

    pub fn is_modifier_locked(&self, modifier: Modifier) -> bool { self.modifiers_locked.contains(&modifier) }
    
    pub fn handle_add_modifier(
        &mut self,
        key_id: KeyStateId,
        modifier: Modifier, _time: Timestamp,
    ) {
        self.modifiers_active.push((key_id, modifier));
        self.modifiers_field = self.field();
        self.update_modifiers();
    }

    pub fn handle_drop_modifier(
        &mut self,
        _key_id: KeyStateId,
        modifier: Modifier,
        _time: Timestamp,
    ) {
        vec_remove(&mut self.modifiers_active, |(_, m)| *m == modifier);
        self.modifiers_locked.remove(&modifier);
        self.update_modifiers();
    }

    fn update_modifiers(&mut self) {
        let raw_modifiers = self.modifiers_active.iter()
            .map(|(_id, m)| match m {
                Modifier::Shift => Modifiers::SHIFT,
                Modifier::Control => Modifiers::CONTROL,
                Modifier::Alt => Modifiers::MOD1,
                Modifier::Mod4 => Modifiers::MOD4,
            })
            .fold(Modifiers::empty(), |m, n| m | n);
        self.virtual_keyboard.set_modifiers_state(raw_modifiers);
    }

    pub fn is_modifier_active(&self, modifier: Modifier) -> bool {
        self.modifiers_active.iter()
            .position(|(_id, m)| *m == modifier)
            .is_some()
    }

    pub fn get_active_modifiers(&self) -> HashSet<Modifier> {
        HashSet::from_iter(
            self.modifiers_active.iter().map(|(_id, m)| m.clone())
        )
    }

    fn clear_all_modifiers(&mut self) {
        // Looks like an optimization,
        // but preemptive cleaning is needed before setting a new keymap,
        // so removing this check would break keymap setting.
        if self.modifiers_active.is_empty() {
            return;
        }
        self.modifiers_active = Vec::new();
        self.modifiers_locked.clear();
        self.virtual_keyboard.set_modifiers_state(Modifiers::empty())
    }

    fn release_all_virtual_keys(&mut self, time: Timestamp) {
        let virtual_pressed = self.pressed
            .clone().into_iter()
            .filter_map(|(id, action)| {
                match action {
                    SubmittedAction::VirtualKeyboard(_) => Some(id),
                    _ => None,
                }
            });
        for id in virtual_pressed {
            self.handle_release(id, time);
        }
    }


    /// Changes keymap and clears pressed keys and modifiers.
    ///
    /// It's not obvious if clearing is the right thing to do, 
    /// but keymap update may (or may not) do that,
    /// possibly putting self.modifiers_active and self.pressed out of sync,
    /// so a consistent stance is adopted to avoid that.
    /// Alternatively, modifiers could be restored on the new keymap.
    /// That approach might be difficult
    /// due to modifiers meaning different things in different keymaps.
    fn select_keymap(&mut self, idx: usize, time: Timestamp) {
        if self.keymap_idx != Some(idx) {
            self.keymap_idx = Some(idx);
            let (modifiers, locked) = (self.modifiers_active.clone(), self.modifiers_locked.clone());
            self.clear_all_modifiers();
            self.release_all_virtual_keys(time);
            let keymap = &self.keymap_fds[idx];
            self.virtual_keyboard.update_keymap(keymap);
            self.modifiers_active = modifiers;
            self.modifiers_locked = locked;
            self.update_modifiers();
        }
    }
    
    pub fn use_layout(&mut self, layout: &layout::LayoutData, time: Timestamp) {
        self.forget_held_keys();
        self.keymap_fds = layout.keymaps.iter()
            .map(|keymap_str| vkeyboard::c::KeyMap::from_cstr(
                keymap_str.as_c_str()
            ))
            .collect();
        self.keymap_idx = None;
        self.erase_keycode = layout.views.values()
            .flat_map(|(_, view)| view.get_rows().iter())
            .flat_map(|(_, row)| row.get_buttons().iter())
            .find(|(_, b)| b.action == crate::action::Action::Erase && !b.keycodes.is_empty())
            .map(|(_, b)| b.keycodes[0].clone());

        // This can probably be eliminated,
        // because key presses can trigger an update anyway.
        // However, self.keymap_idx needs to become Option<>
        // in order to force update on new layouts.
        self.select_keymap(0, time);

        // Reset modifiers when changing layouts.
        self.clear_all_modifiers();
    }
}


#[cfg(test)]
mod pending_tests {
    use super::*;

    #[test]
    fn held_letters_give_androids_signs_and_each_sign_once() {
        let corners = |row: &str| row.chars().map(|c| symbol_when_held(&c.to_string()).unwrap()).collect::<String>();
        assert_eq!(corners("qwertyuiop"), "1234567890");
        assert_eq!(corners("asdfghjkl"), "@#$_&-+()");
        assert_eq!(corners("zxcvbnm"), "*\"':;!?");
        assert_eq!(symbol_when_held("D"), Some("$"));
        assert_eq!((symbol_when_held("."), choices_when_held("1").len()), (None, 0));
        let mut all: Vec<&str> = HELD.iter().flat_map(|(_, signs)| signs.iter().copied()).collect();
        // nothing the table gave before is gone
        for c in "1234567890@#&*-+=()_$\"':;/!~`%^[{<]}>|\\éèêë®™ýüúùûíìîïöóòô°πäáàâß§–—±×÷≠≈€£₹ç©‘’•ñµ¡¿“”?".chars() {
            assert!(all.contains(&&*c.to_string()), "{} is lost", c);
        }
        let n = all.len(); all.sort(); all.dedup();
        assert_eq!(all.len(), n, "a sign stands there twice");
        assert_eq!(choices_when_held("N"), ["!", "\u{a1}", "\u{d1}"]);
        // a sign held without sliding stays that sign, and has none in its corner
        for (sign, more) in HELD_SIGNS {
            assert_eq!(choices_when_held(sign)[0], *sign);
            assert_eq!(choices_when_held(sign).len(), more.len() + 1);
            assert_eq!(symbol_when_held(sign), None, "{}", sign);
        }
        assert_eq!(choices_when_held("$")[1], "\u{20b9}");
        assert_eq!(choices_when_held("-"), ["-", "\u{2013}", "\u{2014}", "\u{b7}"]);
        assert_eq!(choices_when_held("M"), ["?", "/", "\u{bf}", "\u{b5}"]);
    }

    #[test]
    fn the_extra_row_of_a_terminal() {
        let all: String = [":-small", "/-small", "{-small", "|-small"].iter().flat_map(|k| row_choices(k.as_bytes()).unwrap().iter().copied()).collect();
        assert_eq!(all, ":$*%^/?\\~`{}[]|=<>");
        assert_eq!((row_choices(b"q"), control_letter("^R"), control_letter("^"), control_letter("^^x")), (None, Some('r'), None, None));
        assert_eq!((most_repeats(b"j"), most_repeats(b"x"), most_repeats("é".as_bytes())), (100, 40, 40));
        for (_, c) in ROW_CHOICES { assert!(c.len() > 1 && c.iter().all(|c| c.chars().count() <= 2)); }
    }

    #[test]
    fn a_held_backspace_takes_words() {
        assert_eq!(erase_step(1000, None, 0, Some("some text")), EraseStep::Wait);
        assert_eq!(erase_step(1700, None, 0, Some("some text")), EraseStep::Word);
        assert_eq!(erase_step(50, Some((50, true)), 1, Some("some ")), EraseStep::Wait);
        assert_eq!(erase_step(300, Some((300, true)), 1, Some("some ")), EraseStep::Word);
        assert_eq!(erase_step(300, Some((300, true)), 1, Some("")), EraseStep::Wait);
        assert_eq!(erase_step(1700, None, 0, None), EraseStep::Stop, "a terminal: letters");
        assert_eq!(erase_step(300, Some((300, true)), ERASE_MOST_WORDS, Some("some ")), EraseStep::Stop);
    }

    #[test]
    fn without_the_setting_a_key_is_held_as_long_as_before() {
        let schema = include_str!("../data/sm.puri.Squeekboard.gschema.xml");
        let key = schema.split("<key name='hold-ms' type='i'>").nth(1).unwrap().split("</key>").next().unwrap();
        assert!(key.contains(&format!("<default>{}</default>", SYMBOL_HOLD_MS)) && SYMBOL_HOLD_MS == 420);
        // (no range: Settings' gsettings backend reads only plain types)
        assert!(!key.contains("<range"));
    }

    #[test]
    fn a_held_key_ends_with_its_field() {
        assert!(same_field(3, Some(3)));
        assert!(!same_field(3, Some(4)) && !same_field(3, None));
    }

    #[test]
    fn a_hanging_app_is_not_sent_word_after_word() {
        // 2 s without a report: two words at most, not nine
        let (mut words, mut last) = (1, 0);
        for ms in (0..2000u128).step_by(40) {
            if erase_step(ms - last, Some((ms - last, false)), words, Some("a long text")) == EraseStep::Word { words += 1; last = ms; }
        }
        assert_eq!(words, 2);
    }

    /// The BackSpace-fallback commit is held until flushed, once
    #[test]
    fn commit_waits_for_the_backspaces() {
        let mut p = PendingCommit::default();
        assert_eq!(p.take(), None);
        p.hold(CString::new("the ").unwrap());
        // nothing is sent while held: take() is what the key's release calls
        assert_eq!(p.take(), Some(CString::new("the ").unwrap()));
        assert_eq!(p.take(), None, "a held commit goes out once");
    }

    #[test]
    fn held_strip_pick_goes_out_once_the_word_is_gone() {
        // Chromium: 'Weird recieve', strip tap 'receive': 7 BackSpaces as keys, the commit held
        let w = "recieve";
        assert!(!held_pick_due(Some("Weird recieve"), w, false, 1, HELD_PICK_TICKS), "no new report yet");
        assert!(!held_pick_due(Some("Weird recieve"), w, true, 1, HELD_PICK_TICKS), "the word is still there");
        assert!(!held_pick_due(Some("Weird rec"), w, false, 1, HELD_PICK_TICKS), "old report: wait for a done");
        assert!(!held_pick_due(Some("Weird rec"), w, true, 1, HELD_PICK_TICKS), "half erased (or stale): wait");
        assert!(held_pick_due(Some("Weird "), w, true, 1, HELD_PICK_TICKS), "BackSpaces landed");
        assert!(held_pick_due(Some(""), w, true, 2, HELD_PICK_TICKS), "field emptied");
    }

    #[test]
    fn held_strip_pick_goes_out_after_the_timeout() {
        // foot sends no surrounding text, a slow app may not report in time
        assert!(!held_pick_due(None, "teh", true, HELD_PICK_TICKS - 1, HELD_PICK_TICKS));
        assert!(held_pick_due(None, "teh", false, HELD_PICK_TICKS, HELD_PICK_TICKS));
        assert!(held_pick_due(Some("x teh"), "teh", false, HELD_PICK_TICKS, HELD_PICK_TICKS));
        assert_eq!(HELD_PICK_TICK_MS * HELD_PICK_TICKS as u64, 250, "a quarter second at most");
    }

    #[test]
    fn held_space_correction_waits_for_every_backspace() {
        // qt6-autocorrect-strays, 7T xhigh 2026-12-22: 'ogdr' + Space -> 'over ';
        // Qt6's reports while the BackSpaces travel
        let w = "ogdr";
        for stale in ["jumps o", "jumps og", "jumps ogd", "jumps ogdr"] {
            assert!(!held_pick_due(Some(stale), w, true, 1, HELD_PICK_TICKS), "{:?}", stale);
        }
        assert!(held_pick_due(Some("jumps "), w, true, 1, HELD_PICK_TICKS));
        assert!(held_pick_due(Some(""), w, true, 1, HELD_PICK_TICKS), "word at the field start");
        assert!(held_pick_due(Some("\""), w, true, 1, HELD_PICK_TICKS), "after opening punctuation");
    }

    fn c(t: &str) -> CString { CString::new(t).unwrap() }

    #[test]
    fn a_held_commit_never_goes_to_another_field() {
        assert_eq!(flush_decision(Some(c("the ")), Some(4), Some(4)), Flush::Send(c("the ")));
        assert_eq!(flush_decision(Some(c("the ")), Some(4), Some(5)), Flush::Park, "another field has the focus");
        assert_eq!(flush_decision(Some(c("the ")), Some(4), None), Flush::Park, "the field closed");
        assert_eq!(flush_decision(None, Some(4), Some(5)), Flush::Nothing);
    }

    #[test]
    fn a_parked_commit_goes_back_to_its_own_field_only() {
        let p = |before: Option<&str>| Parked {
            commit: c("receive "), before: before.map(String::from), since: std::time::Instant::now(), ticks: 0 };
        assert!(p(Some("so ")).belongs_in(Some("so ")), "the same field again");
        assert!(!p(Some("so ")).belongs_in(Some("")), "another, empty field");
        assert!(!p(Some("so ")).belongs_in(Some("so recieve")), "the word was not erased after all");
        assert!(!p(Some("so ")).belongs_in(Some("and so ")));
        assert!(!p(Some("so ")).belongs_in(None));
        assert!(!p(Some("")).belongs_in(Some("")), "any empty field looks like this");
        assert!(!p(None).belongs_in(Some("so ")));
    }

    #[test]
    fn the_text_before_a_held_word() {
        assert_eq!(text_before_word(Some("so teh"), Some("h"), "teh").as_deref(), Some("so "));
        assert_eq!(text_before_word(Some("so te"), Some("h"), "teh").as_deref(), Some("so "), "Chromium");
        assert_eq!(text_before_word(Some("so its "), Some("a"), "its a").as_deref(), Some("so "));
        assert_eq!(text_before_word(Some("so t"), Some("h"), "teh"), None, "too old to know");
        assert_eq!(text_before_word(None, Some("h"), "teh"), None);
    }

    #[test]
    fn an_app_that_stopped_reporting() {
        let short = SILENT_FOR - std::time::Duration::from_millis(1);
        assert!(silent(Some(7), 7, SILENT_TEXTS, SILENT_FOR));
        assert!(!silent(Some(7), 7, SILENT_TEXTS - 1, SILENT_FOR), "only late");
        assert!(!silent(Some(7), 7, 9, short), "perhaps it only hangs");
        assert!(!silent(Some(7), 8, 9, SILENT_FOR), "it reported since");
        assert!(!silent(None, 7, 0, SILENT_FOR));
    }

    #[test]
    fn the_strip_never_outlives_its_field() {
        let words: Strip = [Some(Pick::Word("one".into())), Some(Pick::Word("two".into())), None];
        assert!(outlived(&words, Some(7), Some(8), false), "another field");
        assert!(outlived(&words, Some(7), Some(8), true), "a password field, the lock");
        assert!(outlived(&words, Some(7), None, false), "no field: the phone locks");
        assert!(outlived(&words, Some(7), Some(7), true), "the same field hides its text now");
        assert!(!outlived(&words, Some(7), Some(7), false), "it is being typed in");
        assert!(!outlived(&[None, None, None], Some(7), Some(8), true), "nothing to take away");
        let code: Strip = [Some(Pick::Code(crate::sms_code::Code::made_up())), None, None];
        assert!(!outlived(&code, Some(7), Some(7), true) && outlived(&code, Some(7), Some(8), true));
    }

    #[test]
    fn what_a_recording_must_not_show() {
        use imservice::{ContentHint, ContentPurpose};
        assert!(is_secret(ContentHint::NONE, ContentPurpose::Password) && is_secret(ContentHint::NONE, ContentPurpose::Pin));
        assert!(is_secret(ContentHint::HIDDEN_TEXT, ContentPurpose::Normal) && is_secret(ContentHint::SENSITIVE_DATA, ContentPurpose::Terminal));
        assert!(!is_secret(ContentHint::NONE, ContentPurpose::Normal));
    }

    #[test]
    fn a_late_report_is_no_reason_to_edit() {
        let ms = std::time::Duration::from_millis;
        assert!(!too_late(ms(60), true, false), "Chromium, one or two keys behind");
        assert!(!too_late(TOO_LATE, true, false));
        assert!(too_late(TOO_LATE + ms(1), true, false), "it hung: a tap may be waiting in it");
        assert!(!too_late(TOO_LATE + ms(1), true, true), "a tapped suggestion gets longer");
        assert!(too_late(PICK_TOO_LATE + ms(1), true, true));
        assert!(!too_late(ms(900), false, false), "nothing reported: other rules decide");
    }

    #[test]
    fn the_space_goes_first() {
        let space = First::Text(" ".into());
        assert_eq!(space.after("wierd"), "wierd ");
        assert!(space.shown_in("ok so wierd ", "wierd ", None));
        assert!(!space.shown_in("ok so wierd", "wierd ", None), "the page has not applied the Space yet");
        assert!(!space.shown_in(" ", "wierd ", None), "another box got it");
        assert!(!space.shown_in("", "wierd ", None));
        let undo = First::Erase(' ');
        assert_eq!(undo.after("weird "), "weird");
        assert!(undo.shown_in("ok so weird", "weird", None));
        assert!(!undo.shown_in("ok so weird ", "weird", None), "the BackSpace has not landed yet");
    }

    #[test]
    fn a_capital_does_not_wait_for_a_report() {
        assert!(in_place("ok so.", "", None));
        assert!(!in_place("ok so", "wierd", None));
        // a held letter within a word: only with the whole text there
        let mut t = autocorrect::tracker::Tracker::new();
        t.adopt("ok hellom");
        t.hold_symbol("m", "/").unwrap();
        let mut e = t.expected().unwrap();
        assert!(!in_place("ok hellom", "m", Some(&e)));
        e.letter = true;
        assert!(in_place("ok hellom", "m", Some(&e)) && !in_place("ok m", "m", Some(&e)));
    }

    #[test]
    fn a_selection_deleted_by_our_question() {
        assert!(cut_out("so wierd", "so "));
        assert!(cut_out("so wierd one", "so  one"));
        assert!(cut_out("aaa", "aa"));
        assert!(!cut_out("so wierd", "so wierd"), "only the cursor moved");
        assert!(!cut_out("first line", "second"), "another line");
        assert!(!cut_out("so", "so wierd"));
    }

    #[test]
    fn an_edit_waits_for_a_report_that_shows_its_word() {
        // Chromium 159 reports one commit late: "wier" when "wierd" is there
        assert_eq!(waiting_step(Some("ok wier"), "wierd", false, false, 1), Wait::Keep);
        assert_eq!(waiting_step(Some("ok wierd"), "wierd", true, false, 2), Wait::Send);
        assert_eq!(waiting_step(Some("ok wier"), "wierd", true, false, 2), Wait::Keep, "still late");
        assert_eq!(waiting_step(Some("ok wier"), "wierd", true, false, REPORT_TICKS), Wait::BackSpaces);
        assert_eq!(waiting_step(None, "wierd", true, false, REPORT_TICKS), Wait::BackSpaces);
        // Backspace right after a correction in Qt6, which has not reported "I "
        assert_eq!(waiting_step(Some("ok i"), "I ", false, true, 1), Wait::Keep);
        assert_eq!(waiting_step(Some("ok i"), "I ", false, true, SILENT_TICKS), Wait::Send);
        assert_eq!(waiting_step(Some("ok i"), "I ", true, true, SILENT_TICKS), Wait::Keep, "it did report, and disagrees");
    }

    #[test]
    fn keys_join_an_edit_on_its_way() {
        let e = |d: &str, i: &str| Edit { delete_bytes: d.len() as u32, insert: i.into(), deleted: d.into() };
        let mut h = "I ".to_string();
        for c in ["t", "e", "h"] { assert!(join_held(&mut h, None, c)); }
        assert_eq!(h, "I teh");
        assert!(join_held(&mut h, Some(&e("teh", "the ")), " "), "a correction of a word not yet sent");
        assert_eq!(h, "I the ");
        assert!(join_held(&mut h, Some(&e("", "S")), "s"), "a capital");
        assert_eq!(h, "I the S");
        assert!(!join_held(&mut h, Some(&e("its a", "it's a ")), " "), "reaches into text already sent");
        assert_eq!(h, "I the S");
    }

    #[test]
    fn word_parts() {
        assert!(ends_with_part_of("jumps og", "ogdr"));
        assert!(ends_with_part_of("ogdr", "ogdr"));
        assert!(!ends_with_part_of("jumps ", "ogdr"));
        assert!(!ends_with_part_of("jumps d", "ogdr"), "a later letter alone is not a prefix");
        assert!(ends_with_part_of("x caf", "café"));
        assert!(ends_with_part_of("x café", "café"));
        assert!(!ends_with_part_of("", "a"));
    }

    #[test]
    fn pending_reports_whether_it_holds() {
        let mut p = PendingCommit::default();
        assert!(!p.is_held());
        p.hold(CString::new("receive ").unwrap());
        assert!(p.is_held());
        p.take();
        assert!(!p.is_held());
    }
}

#[cfg(test)]
mod outside_tests {
    use super::*;

    #[test]
    fn a_refused_edit_keeps_what_was_typed() {
        let rest = |d: &str, i: &str, typed: &str, report: Option<&str>| without_deleting(&Edit { delete_bytes: d.len() as u32, insert: i.into(), deleted: d.into() }, typed, report);
        assert_eq!(rest("i", "I weather", " weather", Some("so do i")).as_deref(), Some(" weather"));
        assert_eq!(rest("hel", "hello ", "", Some("ok hel")).as_deref(), Some("lo "));
        assert_eq!(rest("hel", "hello ", "", Some("ok hel want")), None);
        assert_eq!(rest("hel", "hello ", "", None), None);
        assert_eq!(rest("wierd", "weird ", "", Some("ok wierd")), None);
        assert_eq!(rest("wierd", "weird ", " ", Some("ok wierd")).as_deref(), Some(" "));
        assert!(adds_only(&Pick::Word("hello".into()), "hel") && !adds_only(&Pick::Word("weird".into()), "wierd"));
    }
}
