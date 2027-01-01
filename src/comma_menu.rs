/* SPDX-License-Identifier: GPL-3.0-or-later */

//! squeekboard-omamobile: the menu of a held comma key (drawn by panel.c).
//!
//! A tap still types the comma. It is typed when the finger lifts, or when the
//! next key goes down, so that nothing has to be taken back when it was held.
//!
//! Never in a password field, where the comma is an ordinary key, and never on
//! the lock screen: the menu opens only after the lock was asked and said no.
//!
//! The switches are the ones of Settings > Keyboard. The menu writes to the same
//! place and keeps nothing of its own.

use std::cell::RefCell;
use std::ffi::CString;
use std::rc::Rc;
use std::time::Duration;

use crate::keyboard::{KeyCode, KeyStateId};
use crate::submission::Submission;

/// The comma key's menu (the full stop's signs go by the setting `hold-ms`)
const HOLD_MS: u64 = 420;

/// The keys of data/keyboards that open it: the comma, and what stands in its
/// place for a web or an e-mail address
pub fn opens_menu(key: &[u8]) -> bool { matches!(key, b"comma" | b"comma-pad" | b"comma-slash" | b"comma-at") }

/// The comma key while it is down
pub struct HeldComma {
    pub key: KeyStateId,
    pub text: CString,
    pub keycodes: Vec<KeyCode>,
    /// The text field it went down in
    pub field: Option<u32>,
    /// Which press this is: a timer of an older one does nothing
    pub press: u32,
    pub watched: bool,
    /// It was held: no comma any more
    pub held: bool,
}

impl HeldComma {
    /// Its lift got lost, and the row of signs that is open for `letter`
    /// closes without a choice: the full stop is typed after all
    pub fn finger_gone(&mut self, letter: Option<&str>) {
        if letter == Some(".") && self.text.as_bytes() == b"." { self.held = false; }
    }
}

mod c {
    #[cfg(not(test))]
    extern "C" {
        pub fn squeek_menu_show();
        pub fn squeek_menu_hide();
    }
    #[cfg(test)]
    pub unsafe fn squeek_menu_show() {}
    #[cfg(test)]
    pub unsafe fn squeek_menu_hide() {}

    /// panel.c: the button "Settings"
    #[no_mangle]
    pub extern "C"
    fn squeek_menu_open_settings() {
        let argv: [&std::ffi::OsStr; 5] = ["setsid".as_ref(), "-f".as_ref(), "omamobile-settings".as_ref(), "--page".as_ref(), "keyboard".as_ref()];
        if let Err(e) = gio::Subprocess::newv(&argv, gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE) {
            eprintln!("can't open the settings: {}", e);
        }
    }
}

pub fn hide() { unsafe { c::squeek_menu_hide() } }

/// Starts the clock of a comma key that just went down
pub fn watch(submission: &Rc<RefCell<Submission>>) {
    let (press, hold) = match submission.try_borrow_mut() {
        Ok(mut s) => {
            // (the full stop's signs come up like a letter's; the menu keeps its own time)
            let signs = s.hold_ms();
            match s.comma.as_mut() {
                Some(k) if !k.watched => { k.watched = true; (k.press, if k.text.as_bytes() == b"." { signs } else { HOLD_MS }) },
                _ => return,
            }
        },
        Err(_) => return,
    };
    let submission = submission.clone();
    glib::timeout_add_local_once(Duration::from_millis(hold), move || {
        let field = match submission.try_borrow_mut() {
            Ok(mut s) => match s.comma.as_mut() {
                Some(k) if k.press == press => {
                    k.held = true;
                    // (the full stop waits the same way, for its row of signs)
                    if k.text.as_bytes() == b"." { s.open_signs(); return; }
                    s.field()
                },
                _ => return,
            },
            Err(_) => return,
        };
        crate::sms_code::if_unlocked(move || {
            // (the answer took a moment: still the same field, and no password)
            let same = submission.try_borrow().map(|s| s.field() == field && !s.is_secret_field()).unwrap_or(false);
            if same { unsafe { c::squeek_menu_show() } }
        });
    });
}

/// The keyboard's size and its row of digits follow their settings at once,
/// whoever changes them
pub fn watch_settings(state: crate::main::EventLoop) {
    use gio::prelude::SettingsExt;
    let schema = match gio::SettingsSchemaSource::default().and_then(|s| s.lookup("sm.puri.Squeekboard", true)) { Some(s) => s, None => return };
    let settings = gio::Settings::new("sm.puri.Squeekboard");
    for key in ["key-height", "number-row", "compact"] {
        if !schema.has_key(key) { continue; }
        let state = state.clone();
        settings.connect_changed(Some(key), move |s, k| {
            // (it tells of the next change only once this one was read)
            let _ = s.value(k);
            let _ = state.send(crate::state::Event::SettingsChanged);
        });
        let _ = settings.value(key);
    }
    std::mem::forget(settings);     // for as long as the keyboard runs
}

#[cfg(test)]
mod test {
    use super::*;

    fn held(text: &str) -> HeldComma {
        let key = (&crate::layout::ButtonPosition { view: "base".into(), row: 3, position_in_row: 4 }).into();
        HeldComma { key, text: CString::new(text).unwrap(), keycodes: Vec::new(), field: Some(1), press: 1, watched: true, held: true }
    }

    #[test]
    fn a_full_stop_whose_finger_is_gone_is_typed() {
        let mut stop = held(".");
        stop.finger_gone(Some("."));
        assert!(!stop.held);
    }

    #[test]
    fn a_finger_gone_types_no_comma_of_an_open_menu() {
        let mut comma = held(",");
        comma.finger_gone(None);
        assert!(comma.held);
        // another key's choices say nothing of the full stop
        let mut stop = held(".");
        stop.finger_gone(Some("e"));
        assert!(stop.held);
    }
}
