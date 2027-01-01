/*! Manages zwp_input_method_v2 protocol.
 * 
 * Library module.
 */

use std::boxed::Box;
use std::ffi::CString;
use std::fmt;
use std::num::Wrapping;
use std::string::String;
use std::time::Instant;

use crate::main;
use crate::state;
use crate::state::Event;
use crate::logging;
use crate::util::c::into_cstring;

// Traits
use std::convert::TryFrom;
use crate::logging::Warn;


/// Gathers stuff defined in C or called by C
pub mod c {
    use super::*;

    use std::os::raw::{c_char, c_void};
    use std::ptr;

    // The following defined in C
        
    /// struct zwp_input_method_v2*
    #[repr(transparent)]
    #[derive(PartialEq, Clone, Copy)]
    pub struct InputMethod(*const c_void);

    impl InputMethod {
        pub fn is_null(&self) -> bool {
            self.0.is_null()
        }
        pub fn null() -> Self {
            Self(ptr::null())
        }
    }

    extern "C" {
        fn imservice_destroy_im(im: InputMethod);

        #[allow(improper_ctypes)] // IMService will never be dereferenced in C
        pub fn imservice_connect_listeners(im: InputMethod, imservice: *const IMService);
        pub fn eek_input_method_commit_string(im: InputMethod, text: *const c_char);
        pub fn eek_input_method_delete_surrounding_text(im: InputMethod, before: u32, after: u32);
        pub fn eek_input_method_commit(im: InputMethod, serial: u32);
    }
    
    // The following defined in Rust. TODO: wrap naked pointers to Rust data inside RefCells to prevent multiple writers
    
    // TODO: is unsafe needed here?
    #[no_mangle]
    pub extern "C"
    fn imservice_handle_input_method_activate(imservice: *mut IMService,
        im: InputMethod)
    {
        let imservice = check_imservice(imservice, im).unwrap();
        imservice.preedit_string = String::new();
        imservice.fields.activate(imservice.pending.active);
        imservice.enabled_again = true;
        imservice.pending = IMProtocolState {
            active: true,
            ..IMProtocolState::default()
        }.keep_private_type(&imservice.current);
    }
    
    #[no_mangle]
    pub extern "C"
    fn imservice_handle_input_method_deactivate(imservice: *mut IMService,
        im: InputMethod)
    {
        let imservice = check_imservice(imservice, im).unwrap();
        imservice.pending = IMProtocolState {
            active: false,
            ..imservice.pending.clone()
        };
    }
    
    #[no_mangle]
    pub extern "C"
    fn imservice_handle_surrounding_text(imservice: *mut IMService,
        im: InputMethod,
        text: *const c_char, cursor: u32, anchor: u32)
    {
        let imservice = check_imservice(imservice, im).unwrap();
        imservice.pending = IMProtocolState {
            surrounding_text: into_cstring(text)
                .expect("Received invalid string")
                .expect("Received null string"),
            surrounding_cursor: cursor,
            surrounding_anchor: anchor,
            surrounding_known: true,
            ..imservice.pending.clone()
        };
        imservice.reported = true;
    }
    
    #[no_mangle]
    pub extern "C"
    fn imservice_handle_content_type(imservice: *mut IMService,
        im: InputMethod,
        hint: u32, purpose: u32)
    {
        let imservice = check_imservice(imservice, im).unwrap();
        imservice.pending = IMProtocolState {
            content_hint: {
                ContentHint::from_bits(hint)
                    .or_print(
                        logging::Problem::Warning,
                        "Received invalid hint flags",
                    )
                    .unwrap_or(ContentHint::NONE)
            },
            content_purpose: {
                ContentPurpose::try_from(purpose)
                    .or_print(
                        logging::Problem::Warning,
                        "Received invalid purpose value",
                    )
                    .unwrap_or(ContentPurpose::Normal)
            },
            ..imservice.pending.clone()
        };
    }
    
    #[no_mangle]
    pub extern "C"
    fn imservice_handle_text_change_cause(imservice: *mut IMService,
        im: InputMethod,
        cause: u32)
    {
        let imservice = check_imservice(imservice, im).unwrap();
        imservice.pending = IMProtocolState {
            text_change_cause: {
                ChangeCause::try_from(cause)
                    .or_print(
                        logging::Problem::Warning,
                        "Received invalid cause value",
                    )
                    .unwrap_or(ChangeCause::InputMethod)
            },
            ..imservice.pending.clone()
        };
    }
    
    #[no_mangle]
    pub extern "C"
    fn imservice_handle_done(imservice: *mut IMService,
        im: InputMethod)
    {
        let imservice = check_imservice(imservice, im).unwrap();

        let other_field = imservice.fields.done();
        if other_field { imservice.answers = Answers::default(); }
        let focus_moved = other_field || imservice.pending.active != imservice.current.active;
        if std::mem::take(&mut imservice.reported) {
            let p = &imservice.pending;
            let cursor = (p.surrounding_cursor as usize).min(p.surrounding_text.as_bytes().len());
            imservice.answers.report(&String::from_utf8_lossy(&p.surrounding_text.as_bytes()[..cursor]));
        }
        let tapped = imservice.pending.tapped_since(&imservice.current, std::mem::take(&mut imservice.enabled_again));
        // (a box that shows its password can hide it while it has the focus)
        let secret = |s: &IMProtocolState| crate::submission::is_secret(s.content_hint, s.content_purpose);
        let hides = secret(&imservice.pending) && !secret(&imservice.current);
        let left = !other_field && imservice.pending.cursor_left(&imservice.current);
        // the first a field tells of its text: the tap that gave it the focus
        // may have been on a word
        let first_text = imservice.pending.surrounding_known && (other_field || !imservice.current.surrounding_known);
        imservice.current = imservice.pending.clone();
        imservice.serial += Wrapping(1u32);
        imservice.send_event();
        if focus_moved { crate::submission::focus_moved(); }
        if focus_moved || hides { crate::sms_code::field_changed(); }
        if focus_moved && imservice.current.active { crate::submission::field_focused(); }
        if first_text || left { crate::submission::text_tapped(); }
        if tapped {
            crate::submission::text_tapped();
            imservice.sender.send(Event::Visibility(state::visibility::Event::FieldTapped))
                .or_warn(&mut logging::Print, logging::Problem::Warning, "Can't send to state manager");
        }
    }
    
    // TODO: this is really untested
    #[no_mangle]
    pub extern "C"
    fn imservice_handle_unavailable(imservice: *mut IMService,
        im: InputMethod)
    {
        let imservice = check_imservice(imservice, im).unwrap();
        unsafe { imservice_destroy_im(im); }

        // no need to care about proper double-buffering,
        // the keyboard is already decommissioned
        imservice.current.active = false;

        imservice.send_event();
    }    

    // FIXME: destroy and deallocate
    
    // Helpers
    
    /// Convenience method for referencing the IMService raw pointer,
    /// and for verifying that the input method passed along
    /// matches the one in the `imservice`.
    ///
    /// The lifetime of the returned value is 'static,
    /// due to the fact that the lifetime of a raw pointer is undefined.
    /// Care must be take
    /// not to exceed the lifetime of the pointer with the reference,
    /// especially not to store it.
    fn check_imservice(imservice: *mut IMService, im: InputMethod)
        -> Result<&'static mut IMService, &'static str>
    {
        if imservice.is_null() {
            return Err("Null imservice pointer");
        }
        let imservice: &mut IMService = unsafe { &mut *imservice };
        if im == imservice.im {
            Ok(imservice)
        } else {
            Err("Imservice doesn't contain the input method")
        }
    }
}


bitflags!{
    /// Map to `text_input_unstable_v3.content_hint` values
    pub struct ContentHint: u32 {
        const NONE = 0x0;
        const COMPLETION = 0x1;
        const SPELLCHECK = 0x2;
        const AUTO_CAPITALIZATION = 0x4;
        const LOWERCASE = 0x8;
        const UPPERCASE = 0x10;
        const TITLECASE = 0x20;
        const HIDDEN_TEXT = 0x40;
        const SENSITIVE_DATA = 0x80;
        const LATIN = 0x100;
        const MULTILINE = 0x200;
    }
}

/// Map to `text_input_unstable_v3.content_purpose` values
///
/// ```
/// use rs::imservice::ContentPurpose;
/// assert_eq!(ContentPurpose::Alpha as u32, 1);
/// ```
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum ContentPurpose {
    Normal = 0,
    Alpha = 1,
    Digits = 2,
    Number = 3,
    Phone = 4,
    Url = 5,
    Email = 6,
    Name = 7,
    Password = 8,
    Pin = 9,
    Date = 10,
    Time = 11,
    Datetime = 12,
    Terminal = 13,
}

// Utilities from ::logging need a printable error type
pub struct UnrecognizedValue;

impl fmt::Display for UnrecognizedValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Unrecognized value")
    }
}

impl TryFrom<u32> for ContentPurpose {
    type Error = UnrecognizedValue;
    fn try_from(num: u32) -> Result<Self, Self::Error> {
        use self::ContentPurpose::*;
        match num {
            0 => Ok(Normal),
            1 => Ok(Alpha),
            2 => Ok(Digits),
            3 => Ok(Number),
            4 => Ok(Phone),
            5 => Ok(Url),
            6 => Ok(Email),
            7 => Ok(Name),
            8 => Ok(Password),
            9 => Ok(Pin),
            10 => Ok(Date),
            11 => Ok(Time),
            12 => Ok(Datetime),
            13 => Ok(Terminal),
            _ => Err(UnrecognizedValue),
        }
    }
}

/// Map to `text_input_unstable_v3.change_cause` values
#[derive(Debug, Clone)]
pub enum ChangeCause {
    InputMethod = 0,
    Other = 1,
}

impl TryFrom<u32> for ChangeCause {
    type Error = UnrecognizedValue;
    fn try_from(num: u32) -> Result<Self, Self::Error> {
        match num {
            0 => Ok(ChangeCause::InputMethod),
            1 => Ok(ChangeCause::Other),
            _ => Err(UnrecognizedValue)
        }
    }
}

/// Describes the desired state of the input method as requested by the server
#[derive(Clone)]
struct IMProtocolState {
    surrounding_text: CString,
    surrounding_cursor: u32,
    /// The other end of the selection; the cursor itself when nothing is selected
    surrounding_anchor: u32,
    /// The app sent surrounding text since activation
    surrounding_known: bool,
    content_purpose: ContentPurpose,
    content_hint: ContentHint,
    text_change_cause: ChangeCause,
    active: bool,
}

impl Default for IMProtocolState {
    fn default() -> IMProtocolState {
        IMProtocolState {
            surrounding_text: CString::default(),
            surrounding_cursor: 0, // TODO: mark that there's no cursor
            surrounding_anchor: 0,
            surrounding_known: false,
            content_hint: ContentHint::NONE,
            content_purpose: ContentPurpose::Normal,
            text_change_cause: ChangeCause::InputMethod,
            active: false,
        }
    }
}

impl IMProtocolState {
    fn has_selection(&self) -> bool { self.surrounding_known && self.surrounding_cursor != self.surrounding_anchor }

    /// The cursor went elsewhere, whatever was typed just before: our typing
    /// leaves the text after the cursor as it is. (An app that is asked now and
    /// then tells of the last letter and of the tap in one report.)
    fn cursor_left(&self, before: &IMProtocolState) -> bool {
        fn after(s: &IMProtocolState) -> &[u8] {
            let text = s.surrounding_text.as_bytes();
            &text[(s.surrounding_cursor as usize).min(text.len())..]
        }
        self.active && before.active && self.surrounding_known && before.surrounding_known && after(self) != after(before)
    }

    /// Was the field that already had the focus tapped? No app says so. GTK3
    /// enables its field once more; Qt 6 reports the cursor in another place
    /// of the same text (wire logs, 2026-12-23). A changed text is no tap:
    /// dictation or a real keyboard writes while ours is hidden.
    fn tapped_since(&self, old: &Self, enabled_again: bool) -> bool {
        self.active && old.active && (enabled_again
            || (self.surrounding_known && old.surrounding_known
                && self.surrounding_text == old.surrounding_text
                && self.surrounding_cursor != old.surrounding_cursor))
    }

    /// The field's content type as `activate` leaves it.
    ///
    /// The protocol resets the content type on every activation and the
    /// compositor sends a new one only when the text input committed one in
    /// that cycle. Qt 6 sends it once per field, so when a password field
    /// is re-entered (a lock screen after the display was off) the
    /// activation arrives with no content type and the field looked like
    /// plain text: the suggestion strip showed the password being typed
    /// (osk-lock-password-strip, Hyprland + Qt 6.12, 2026-12-21). A private
    /// type (hidden text, sensitive data, password or PIN) therefore
    /// survives an activation that brings no content type of its own. The
    /// cost is the safe direction: a later field that never states its type
    /// gets no suggestions until it does.
    fn keep_private_type(self, previous: &IMProtocolState) -> IMProtocolState {
        let private = previous.content_hint
            .intersects(ContentHint::HIDDEN_TEXT | ContentHint::SENSITIVE_DATA)
            || matches!(previous.content_purpose, ContentPurpose::Password | ContentPurpose::Pin);
        if private {
            IMProtocolState {
                content_hint: previous.content_hint,
                content_purpose: previous.content_purpose,
                ..self
            }
        } else {
            self
        }
    }
}

#[cfg(test)]
mod keep_private_type_tests {
    use super::*;

    fn state(hint: ContentHint, purpose: ContentPurpose) -> IMProtocolState {
        IMProtocolState { content_hint: hint, content_purpose: purpose, ..IMProtocolState::default() }
    }

    #[test]
    fn sensitive_hint_survives_activation() {
        let s = IMProtocolState { active: true, ..IMProtocolState::default() }
            .keep_private_type(&state(ContentHint::SENSITIVE_DATA, ContentPurpose::Normal));
        assert!(s.content_hint.contains(ContentHint::SENSITIVE_DATA));
        assert!(s.active);
    }

    #[test]
    fn password_purpose_survives_activation() {
        let s = IMProtocolState::default()
            .keep_private_type(&state(ContentHint::NONE, ContentPurpose::Password));
        assert_eq!(s.content_purpose, ContentPurpose::Password);
    }

    #[test]
    fn plain_type_resets() {
        let s = IMProtocolState::default()
            .keep_private_type(&state(ContentHint::SPELLCHECK, ContentPurpose::Email));
        assert_eq!(s.content_hint, ContentHint::NONE);
        assert_eq!(s.content_purpose, ContentPurpose::Normal);
    }
}

pub struct IMService {
    /// Owned reference (still created and destroyed in C)
    pub im: c::InputMethod,
    sender: main::EventLoop,

    pending: IMProtocolState,
    current: IMProtocolState, // turn current into an idiomatic representation?
    preedit_string: String,
    serial: Wrapping<u32>,
    /// Counts activations (a new text field), for the autocorrect tracker
    fields: FieldCounter,
    answers: Answers,
    /// A surrounding text came since the last `done`
    reported: bool,
    /// An activate came since the last `done`
    enabled_again: bool,
}

/// Counts text fields. A deactivate and an activate can arrive before one
/// `done`: that is another field too, although `current` never showed an
/// inactive state. The count changes with `done`, together with the text.
#[derive(Default)]
struct FieldCounter { count: Wrapping<u32>, new: bool }

impl FieldCounter {
    fn activate(&mut self, was_active: bool) { self.new |= !was_active; }
    /// True: another field from here on
    fn done(&mut self) -> bool {
        let new = std::mem::take(&mut self.new);
        if new { self.count += Wrapping(1u32); }
        new
    }
}

/// How this field answers a text of ours. Chromium's first report after it is
/// the text from before it, and it deletes from the text it last reported: a
/// deletion sent while it hangs deletes nothing ("wierdweird", galadriel
/// 2026-12-23). GTK3 and Qt 6 report the new text at once and delete from the
/// text they have. Only a field seen to do that may be edited unseen.
#[derive(Default)]
struct Answers {
    /// Our texts the app has not reported yet, in order
    sent: std::cell::RefCell<String>,
    /// The next text follows a deletion: an app may report between the two
    edit: std::cell::Cell<bool>,
    /// The text of the last report
    last: String,
    right: u32,
    behind: bool,
}

/// Right answers a field gives before it is trusted
const TRUSTED_AFTER: u32 = 3;

impl Answers {
    fn sent(&self, text: &str) {
        if self.edit.take() { self.sent.take(); return; }
        self.sent.borrow_mut().push_str(&text.replace('\u{a0}', " "));
    }
    fn deleted(&self) { self.edit.set(true); }
    /// Two keys can go out before one report: it then ends with the first.
    /// The text as it was before is a late answer, whatever it ends with; and
    /// a letter that only repeats the one before it proves nothing.
    fn report(&mut self, before: &str) {
        let before = before.replace('\u{a0}', " ");
        let last = std::mem::replace(&mut self.last, before.clone());
        let sent = self.sent.take();
        if sent.is_empty() { return; }
        if before == last { self.behind = true; return; }
        let shown = sent.char_indices().map(|(i, c)| i + c.len_utf8()).filter(|n| before.ends_with(&sent[..*n])).last();
        match shown {
            Some(n) => {
                if !last.ends_with(&sent[..n]) { self.right += 1; }
                *self.sent.borrow_mut() = sent[n..].to_string();
            },
            None => self.behind = true,
        }
    }
    fn prompt(&self) -> bool { !self.behind && self.right >= TRUSTED_AFTER }
}

#[cfg(test)]
mod answers_pending_tests {
    use super::*;

    #[test]
    fn only_an_app_that_answers_at_once_is_trusted() {
        let mut a = Answers::default();
        for (t, b) in [("o", "o"), ("k", "ok")] { a.sent(t); a.report(b); }
        assert!(!a.prompt(), "too few");
        a.report("ok");
        assert!(!a.prompt(), "nothing of ours since: says nothing");
        a.sent(" "); a.report("ok ");
        assert!(a.prompt());
        a.sent(""); a.report("ok ");
        assert!(a.prompt(), "only asked");
        a.sent("w"); a.sent("i"); a.report("ok w"); a.report("ok wi");
        assert!(a.prompt(), "two keys at once, reported one by one");
        a.deleted(); a.sent("weird "); a.report("ok "); a.report("ok weird ");
        assert!(a.prompt(), "a correction, reported in two steps");
        a.sent("w"); a.report("ok weird ");
        assert!(!a.prompt(), "one behind");
        for (t, b) in [("i", "ok wi"), ("e", "ok wie"), ("r", "ok wier")] { a.sent(t); a.report(b); }
        assert!(!a.prompt(), "and stays so in this field");
        // Chromium, the same letter again and again: each report ends with it
        for with_first in [true, false] {
            let mut a = Answers::default();
            if with_first { a.report("aa"); }
            for b in ["aa", "aaa", "aaaa", "aaaaa"] { a.sent("a"); a.report(b); }
            assert!(!a.prompt(), "one behind all the time");
        }
        // an app that is right, the same letters
        let mut a = Answers::default();
        for (t, b) in [("h", "h"), ("e", "he"), ("l", "hel"), ("l", "hell"), ("o", "hello")] { a.sent(t); a.report(b); }
        assert!(a.prompt());
    }
}

#[cfg(test)]
mod field_counter_pending_tests {
    use super::*;

    #[test]
    fn counts_fields() {
        let mut f = FieldCounter::default();
        f.activate(false);
        assert_eq!(f.count.0, 0, "not before done");
        assert!(f.done());
        assert_eq!(f.count.0, 1);
        assert!(!f.done());
        f.activate(true);   // the same field enabled again
        f.done();
        assert_eq!(f.count.0, 1);
        f.activate(false);  // deactivate + activate in one done
        f.done();
        assert_eq!(f.count.0, 2);
    }
}

#[cfg(test)]
mod tapped_pending_tests {
    use super::*;

    #[test]
    fn a_tap_on_the_field_in_focus() {
        let s = |text: &str, cursor: u32| IMProtocolState { surrounding_text: CString::new(text).unwrap(), surrounding_cursor: cursor, surrounding_anchor: cursor, surrounding_known: true, active: true, ..IMProtocolState::default() };
        assert!(s("hello", 2).tapped_since(&s("hello", 5), false), "the cursor moved");
        assert!(s("hello", 5).tapped_since(&s("hello", 5), true), "enabled once more");
        assert!(!s("hello", 5).tapped_since(&s("hello", 5), false), "nothing new");
        assert!(!s("hello ", 6).tapped_since(&s("hello", 5), false), "typed or dictated");
        assert!(!s("", 0).tapped_since(&s("hello", 5), false), "sent and emptied");
        let off = IMProtocolState { active: false, ..s("hello", 5) };
        assert!(!s("hello", 2).tapped_since(&off, true), "another field: shown anyway");
        assert!(!off.tapped_since(&s("hello", 2), false));
        let unknown = IMProtocolState { surrounding_known: false, ..s("", 0) };
        assert!(!s("hello", 5).tapped_since(&unknown, false), "the first report is no move");
        assert!(s("so wierd one", 3).cursor_left(&s("so wierd on", 11)), "the last letter and the tap in one report");
        assert!(!s("so wierd one", 12).cursor_left(&s("so wierd on", 11)), "typed at the end");
        assert!(!s("so wieerd", 6).cursor_left(&s("so wierd", 5)), "typed inside a word");
        assert!(!s("so wird", 5).cursor_left(&s("so wierd", 6)), "Backspace inside a word");
        assert!(!s("hello", 2).cursor_left(&unknown));
        assert!(!s("ok so wierd one", 11).has_selection());
        let selected = IMProtocolState { surrounding_anchor: 6, ..s("ok so wierd one", 11) };
        assert!(selected.has_selection(), "a double tap on wierd");
        assert!(IMProtocolState { surrounding_anchor: 11, ..s("ok so wierd one", 6) }.has_selection(), "from the other end");
        assert!(!IMProtocolState { surrounding_known: false, ..selected }.has_selection(), "an app that tells nothing");
    }
}

/// The byte length of `tail` at the end of `text`, a non-breaking space
/// counting as a space
fn tail_bytes(text: &str, tail: &str) -> Option<u32> {
    let mut rest = text.chars().rev();
    let mut n = 0;
    for t in tail.chars().rev() {
        let c = rest.next()?;
        if c != t && !(c == '\u{a0}' && t == ' ') { return None; }
        n += c.len_utf8() as u32;
    }
    Some(n)
}

#[cfg(test)]
mod tail_pending_tests {
    #[test]
    fn non_breaking_spaces() {
        use super::tail_bytes;
        assert_eq!(tail_bytes("so weird\u{a0}", "weird "), Some(7));
        assert_eq!(tail_bytes("so weird ", "weird "), Some(6));
        assert_eq!(tail_bytes("so wier", "weird "), None);
        assert_eq!(tail_bytes("d ", "weird "), None);
        assert_eq!(tail_bytes("x", ""), Some(0));
    }
}

pub enum SubmitError {
    /// The input method had not been activated
    NotActive,
}

impl IMService {
    pub fn new(
        im: c::InputMethod,
        sender: main::EventLoop,
    ) -> Box<IMService> {
        // IMService will be referenced to by C,
        // so it needs to stay in the same place in memory via Box
        let imservice = Box::new(IMService {
            im,
            sender,
            pending: IMProtocolState::default(),
            current: IMProtocolState::default(),
            preedit_string: String::new(),
            serial: Wrapping(0u32),
            fields: FieldCounter::default(),
            answers: Answers::default(),
            reported: false,
            enabled_again: false,
        });
        unsafe {
            c::imservice_connect_listeners(
                im,
                imservice.as_ref() as *const IMService,
            );
        }
        imservice
    }

    pub fn commit_string(&self, text: &CString) -> Result<(), SubmitError> {
        match self.current.active {
            true => {
                unsafe {
                    c::eek_input_method_commit_string(self.im, text.as_ptr())
                }
                self.answers.sent(&text.to_string_lossy());
                Ok(())
            },
            false => Err(SubmitError::NotActive),
        }
    }

    pub fn delete_surrounding_text(
        &self,
        before: u32, after: u32,
    ) -> Result<(), SubmitError> {
        match self.current.active {
            true => {
                unsafe {
                    c::eek_input_method_delete_surrounding_text(
                        self.im,
                        before, after,
                    )
                }
                self.answers.deleted();
                Ok(())
            },
            false => Err(SubmitError::NotActive),
        }
    }

    pub fn commit(&mut self) -> Result<(), SubmitError> {
        match self.current.active {
            true => {
                unsafe {
                    c::eek_input_method_commit(self.im, self.serial.0)
                }
                Ok(())
            },
            false => Err(SubmitError::NotActive),
        }
    }

    pub fn is_active(&self) -> bool {
        self.current.active
    }

    /// The app's text before the cursor, if it sends surrounding text
    /// Non-breaking spaces, which web pages use for a space at the end of a
    /// rich text box, read as spaces.
    pub fn text_before_cursor(&self) -> Option<String> {
        self.raw_text_before_cursor().map(|t| t.replace('\u{a0}', " "))
    }

    /// All the app told of its text, on both sides of the cursor
    pub fn text_around_cursor(&self) -> Option<String> {
        if self.current.surrounding_known { Some(String::from_utf8_lossy(self.current.surrounding_text.as_bytes()).into_owned()) } else { None }
    }

    /// Is text selected? An app deletes the letters "before the cursor" before
    /// the whole selection, and the selection with them.
    pub fn has_selection(&self) -> bool { self.current.has_selection() }

    /// The app's text before and after the cursor. None while text is selected.
    pub fn text_both_sides(&self) -> Option<(String, String)> {
        if self.has_selection() { return None; }
        let before = self.raw_text_before_cursor()?;
        let all = std::str::from_utf8(self.current.surrounding_text.as_bytes()).ok()?;
        let after = all.get(before.len()..)?.to_string();
        Some((before, after))
    }

    /// The app's text before and after what is selected (or the cursor)
    pub fn text_outside_selection(&self) -> Option<(String, String)> {
        if !self.current.surrounding_known { return None; }
        let all = std::str::from_utf8(self.current.surrounding_text.as_bytes()).ok()?;
        let (c, a) = (self.current.surrounding_cursor as usize, self.current.surrounding_anchor as usize);
        Some((all.get(..c.min(a))?.to_string(), all.get(c.max(a)..)?.to_string()))
    }

    /// How many bytes `text` takes before the cursor in the app's own text,
    /// if that is what stands there
    pub fn bytes_before_cursor(&self, text: &str) -> Option<u32> { tail_bytes(&self.raw_text_before_cursor()?, text) }

    fn raw_text_before_cursor(&self) -> Option<String> {
        if !self.current.surrounding_known { return None; }
        let bytes = self.current.surrounding_text.as_bytes();
        let cursor = (self.current.surrounding_cursor as usize).min(bytes.len());
        std::str::from_utf8(&bytes[..cursor]).ok().map(String::from)
    }

    /// The last surrounding-text change was not ours (cursor moved, app edit)
    pub fn changed_by_other(&self) -> bool {
        matches!(self.current.text_change_cause, ChangeCause::Other)
    }

    pub fn serial(&self) -> u32 { self.serial.0 }
    /// This field has shown that it reports our texts at once
    pub fn answers_at_once(&self) -> bool { self.answers.prompt() }
    /// Seen to report the text from before ours, as Chromium does
    pub fn answers_behind(&self) -> bool { self.answers.behind }
    pub fn activations(&self) -> u32 { self.fields.count.0 }
    pub fn purpose(&self) -> ContentPurpose { self.current.content_purpose }
    pub fn hint(&self) -> ContentHint { self.current.content_hint }

    fn send_event(&self) {
        let state = &self.current;
        let timestamp = Instant::now();
        let message = if state.active {
            state::InputMethod::Active(
                state::InputMethodDetails {
                    hint: state.content_hint,
                    purpose: state.content_purpose,
                }
            )
        } else {
            state::InputMethod::InactiveSince(timestamp)
        };
        self.sender.send(Event::InputMethod(message))
            .or_warn(&mut logging::Print, logging::Problem::Warning, "Can't send to state manager");
    }
}
