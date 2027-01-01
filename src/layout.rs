/*!
 * Layout-related data.
 *
 * The `View` contains `Row`s and each `Row` contains `Button`s.
 * They carry data relevant to their positioning only,
 * except the Button, which also carries some data
 * about its appearance and function.
 *
 * The layout is determined bottom-up, by measuring `Button` sizes,
 * deriving `Row` sizes from them, and then centering them within the `View`.
 *
 * That makes the `View` position immutable,
 * and therefore different than the other positions.
 *
 * Note that it might be a better idea
 * to make `View` position depend on its contents,
 * and let the renderer scale and center it within the widget.
 */

use gdk::prelude::SettingsExt;
use gio::Settings;
use std::cmp;
use std::collections::HashMap;
use std::ffi::CString;
use std::fmt;
use std::vec::Vec;

use crate::action::{ Action, Modifier };
use crate::actors;
use crate::drawing;
use crate::float_ord::FloatOrd;
use crate::keyboard::{KeyState, KeyCode, PressType};
use crate::logging;
use crate::popover;
use crate::receiver;
use crate::submission::{ Submission, SubmitData, Timestamp };
use crate::util::find_max_double;

use crate::imservice::ContentPurpose;

// Traits
use crate::logging::Warn;

/// Gathers stuff defined in C or called by C
pub mod c {
    use super::*;
    
    use crate::receiver;
    use crate::submission::c::Submission as CSubmission;

    use gtk_sys;
    use std::ops::{ Add, Sub };
    use std::os::raw::c_void;
    
    use crate::util::CloneOwned;
    
    // The following defined in C
    #[repr(transparent)]
    #[derive(Copy, Clone)]
    pub struct EekGtkKeyboard(pub *const gtk_sys::GtkWidget);

    extern "C" {
        #[allow(improper_ctypes)]
        pub fn eek_gtk_keyboard_emit_feedback(
            keyboard: EekGtkKeyboard,
        );
    }

    /// Defined in eek-types.h
    #[repr(C)]
    #[derive(Clone, Debug, PartialEq)]
    pub struct Point {
        pub x: f64,
        pub y: f64,
    }

    impl Add for Point {
        type Output = Self;
        fn add(self, other: Self) -> Self {
            &self + other
        }
    }

    impl Add<Point> for &Point {
        type Output = Point;
        fn add(self, other: Point) -> Point {
            Point {
                x: self.x + other.x,
                y: self.y + other.y,
            }
        }
    }

    impl Sub<&Point> for Point {
        type Output = Point;
        fn sub(self, other: &Point) -> Point {
            Point {
                x: self.x - other.x,
                y: self.y - other.y,
            }
        }
    }

    /// Defined in eek-types.h
    #[repr(C)]
    #[derive(Clone, Debug, PartialEq)]
    pub struct Bounds {
        pub x: f64,
        pub y: f64,
        pub width: f64,
        pub height: f64
    }

    impl Bounds {
        pub fn contains(&self, point: &Point) -> bool {
            point.x > self.x && point.x < self.x + self.width
                && point.y > self.y && point.y < self.y + self.height
        }
    }

    /// Translate and then scale
    #[repr(C)]
    pub struct Transformation {
        pub origin_x: f64,
        pub origin_y: f64,
        pub scale_x: f64,
        pub scale_y: f64,
    }

    impl Transformation {
        /// Applies the new transformation after this one
        pub fn chain(self, next: Transformation) -> Transformation {
            Transformation {
                origin_x: self.origin_x + self.scale_x * next.origin_x,
                origin_y: self.origin_y + self.scale_y * next.origin_y,
                scale_x: self.scale_x * next.scale_x,
                scale_y: self.scale_y * next.scale_y,
            }
        }
        fn forward(&self, p: Point) -> Point {
            Point {
                x: (p.x - self.origin_x) / self.scale_x,
                y: (p.y - self.origin_y) / self.scale_y,
            }
        }
        fn reverse(&self, p: Point) -> Point {
            Point {
                x: p.x * self.scale_x + self.origin_x,
                y: p.y * self.scale_y + self.origin_y,
            }
        }
        pub fn reverse_bounds(&self, b: Bounds) -> Bounds {
            let start = self.reverse(Point { x: b.x, y: b.y });
            let end = self.reverse(Point {
                x: b.x + b.width,
                y: b.y + b.height,
            });
            Bounds {
                x: start.x,
                y: start.y,
                width: end.x - start.x,
                height: end.y - start.y,
            }
        }
    }

    // This is constructed only in C, no need for warnings
    #[allow(dead_code)]
    #[repr(transparent)]
    pub struct LevelKeyboard(*const c_void);

    // The following defined in Rust. TODO: wrap naked pointers to Rust data inside RefCells to prevent multiple writers

    /// Positions the layout contents within the available space.
    /// The origin of the transformation is the point inside the margins.
    #[no_mangle]
    pub extern "C"
    fn squeek_layout_calculate_transformation(
        layout: *const Layout,
        allocation_width: f64,
        allocation_height: f64,
    ) -> Transformation {
        let layout = unsafe { &*layout };
        layout.shape.calculate_transformation(Size {
            width: allocation_width,
            height: allocation_height,
        })
    }

    #[no_mangle]
    pub extern "C"
    fn squeek_layout_get_kind(layout: *const Layout) -> u32 {
        let layout = unsafe { &*layout };
        layout.shape.kind.clone() as u32
    }

    #[no_mangle]
    pub extern "C"
    fn squeek_layout_get_purpose(layout: *const Layout) -> u32 {
        let layout = unsafe { &*layout };
        layout.shape.purpose.clone() as u32
    }

    #[no_mangle]
    pub extern "C"
    fn squeek_layout_free(layout: *mut Layout) {
        unsafe { Box::from_raw(layout) };
    }

    /// Entry points for more complex procedures and algorithms which span multiple modules
    pub mod procedures {
        use super::*;

        /// Release pointer in the specified position
        #[no_mangle]
        pub extern "C"
        fn squeek_layout_release(
            layout: *mut Layout,
            submission: CSubmission,
            widget_to_layout: Transformation,
            time: u32,
            popover: actors::popover::c::Actor,
            app_state: receiver::c::State,
            ui_keyboard: EekGtkKeyboard,
        ) {
            let time = Timestamp(time);
            let layout = unsafe { &mut *layout };
            let submission_rc = submission.clone_ref();
            // after the borrow ends: watch a commit held behind BackSpaces
            let _watch = crate::submission::WatchHeldOnDrop(submission_rc.clone());
            let mut submission = submission_rc.borrow_mut();
            let app_state = app_state.clone_owned();
            let popover_state = popover.clone_owned();
            
            let ui_backend = UIBackend {
                widget_to_layout,
                keyboard: ui_keyboard,
            };

            let erase = layout.state.erase.take();
            let repeated = submission.has_repeated();
            submission.repeat(None);
            // (a held letter: it is typed first, then gives way to what was chosen)
            let mut choice = submission.take_choice();

            if let Some(space) = layout.state.space.take() {
                layout.state.active_buttons.remove(&space.button);
                // a tap: pressed now, released below
                if !space.sliding { seat::handle_press_key(layout, &mut submission, time, &space.button); }
            }

            if let Some(swipe) = layout.state.swipe.take() {
                layout.state.active_buttons.remove(&swipe.button);
                if repeated {
                    // (the finger rested above its letter: that was the repeat)
                } else if swipe.moving {
                    let action = layout.shape.get_button(&swipe.button).map(|b| b.action.clone());
                    let shifted = layout.shape.get_button(&swipe.button).and_then(key_letter).map(|l| l.is_uppercase()).unwrap_or(false);
                    submission.submit_swipe(&swipe.keys, &swipe.path, shifted, time);
                    // as after a key: a latched shift lets go
                    if let Some(action) = action { layout.apply_view_transition(&action); }
                } else if choice.as_ref().map(|c| submission.type_held(c)).unwrap_or(false) {
                    // (held: the sign went out, the letter never did)
                    choice = None;
                    let action = layout.shape.get_button(&swipe.button).map(|b| b.action.clone());
                    if let Some(action) = action { layout.apply_view_transition(&action); }
                } else {
                    // a tap: pressed now, released below
                    submission.note_tap(swipe.tap);
                    seat::handle_press_key(layout, &mut submission, time, &swipe.button);
                }
            }

            let choice = match layout.state.waits.take() {
                Some(waits) => { layout.type_waiting(&mut submission, waits, choice, time); None },
                None => choice,
            };

            if let Some(choice) = choice { submission.apply_choice(choice); }

            // The list must be copied,
            // because it will be mutated in the loop
            let pressed_buttons
                = layout.state.active_buttons.clone();
            for (button, _key_state) in pressed_buttons.iter_pressed() {
                seat::handle_release_key(
                    layout,
                    &mut submission,
                    Some(&ui_backend),
                    time,
                    Some((&popover_state, app_state.clone())),
                    button,
                );
            }
            submission.erase_lifted(erase.is_some());
            drawing::queue_redraw(ui_keyboard);
        }

        /// The finger of a swipe was taken over (another finger, a gesture of
        /// the system): half a word is not typed. One still on its key is a tap.
        #[no_mangle]
        pub extern "C"
        fn squeek_layout_drop_swipe(layout: *mut Layout) {
            let layout = unsafe { &mut *layout };
            layout.state.drop_moving_swipe();
            layout.state.erase = None;
        }

        /// The system took the finger over: what it was choosing in a terminal
        /// (^C, ^D) is not typed. One still on its key is a tap.
        #[no_mangle]
        pub extern "C"
        fn squeek_layout_touch_cancelled(layout: *mut Layout, submission: CSubmission) {
            let layout = unsafe { &mut *layout };
            let submission = submission.clone_ref();
            let mut submission = submission.borrow_mut();
            let choosing = layout.state.waits.as_ref().map(|w| w.slid || (!w.repeats && submission.choices().is_some())).unwrap_or(false);
            if !choosing { return; }
            submission.take_choice();
            if let Some(waits) = layout.state.waits.take() { layout.state.active_buttons.remove(&waits.button); }
        }

        /// The next finger is down, and the lift of the one before never came
        #[no_mangle]
        pub extern "C"
        fn squeek_layout_finger_gone(submission: CSubmission) {
            submission.clone_ref().borrow_mut().finger_gone();
        }

        #[no_mangle]
        pub extern "C"
        fn squeek_layout_is_swiping(layout: *const Layout) -> glib::ffi::gboolean {
            unsafe { &*layout }.is_swiping() as glib::ffi::gboolean
        }

        /// Release all buttons but don't redraw
        #[no_mangle]
        pub extern "C"
        fn squeek_layout_release_all_only(
            layout: *mut Layout,
            submission: CSubmission,
            time: u32,
        ) {
            let layout = unsafe { &mut *layout };
            let submission_rc = submission.clone_ref();
            // after the borrow ends: watch a commit held behind BackSpaces
            let _watch = crate::submission::WatchHeldOnDrop(submission_rc.clone());
            let mut submission = submission_rc.borrow_mut();
            // an unfinished swipe is dropped, its key was never sent
            if let Some(swipe) = layout.state.swipe.take() {
                layout.state.active_buttons.remove(&swipe.button);
            }
            if let Some(space) = layout.state.space.take() {
                layout.state.active_buttons.remove(&space.button);
            }
            if let Some(waits) = layout.state.waits.take() {
                layout.state.active_buttons.remove(&waits.button);
            }
            layout.state.erase = None;
            // The list must be copied,
            // because it will be mutated in the loop
            let pressed_buttons = layout.state.active_buttons.clone();
            for (button, _key_state) in pressed_buttons.iter_pressed() {
                seat::handle_release_key(
                    layout,
                    &mut submission,
                    None, // don't update UI
                    Timestamp(time),
                    None, // don't switch layouts
                    button,
                );
            }
            // a key held since before the layout changed is not in this list
            submission.forget_held_keys();
        }

        #[no_mangle]
        pub extern "C"
        fn squeek_layout_depress(
            layout: *mut Layout,
            submission: CSubmission,
            x_widget: f64, y_widget: f64,
            widget_to_layout: Transformation,
            time: u32,
            ui_keyboard: EekGtkKeyboard,
        ) {
            let layout = unsafe { &mut *layout };
            let submission_rc = submission.clone_ref();
            // after the borrow ends: watch a commit held behind BackSpaces
            let _watch = crate::submission::WatchHeldOnDrop(submission_rc.clone());
            let mut submission = submission_rc.borrow_mut();
            let point = widget_to_layout.forward(
                Point { x: x_widget, y: y_widget }
            );

            let tap = layout.tap_at(&point);
            let start = (point.x as f32, point.y as f32);
            let index = layout.find_index_by_position(point.clone());
            // between two letters: the one the word goes on with
            let (index, tap) = match index.and_then(|i| layout.aimed(&point, i, || submission.next_letters())) {
                Some((i, tap)) => (Some(i), Some(tap)),
                None => (index, tap),
            };

            if let Some((row, position_in_row)) = index {
                let button = ButtonPosition {
                    view: layout.state.current_view.clone(),
                    row,
                    position_in_row,
                };
                if submission.space_slides() && layout.shape.get_button(&button).map(is_space).unwrap_or(false) {
                    layout.state.active_buttons.insert(button.clone(), KeyState { pressed: PressType::Pressed });
                    layout.state.space = Some(SpaceSlide { button, x: start.0 as f64, sliding: false });
                    drawing::queue_redraw(ui_keyboard);
                    unsafe { eek_gtk_keyboard_emit_feedback(ui_keyboard); }
                    return;
                }
                if layout.shape.get_button(&button).map(|b| matches!(b.action, Action::Erase)).unwrap_or(false) && submission.erases_words() {
                    layout.state.erase = Some((button.clone(), crate::erased::EraseSlide::new(point.x)));
                }
                if let Some((slides, options)) = layout.shape.get_button(&button).and_then(may_become).filter(|_| submission.types_at_lift()) {
                    layout.state.active_buttons.insert(button.clone(), KeyState { pressed: PressType::Pressed });
                    submission.note_tap(tap);
                    submission.key_waits((&button).into(), options);
                    // a letter can also be the start of a swiped word
                    let letter = layout.shape.get_button(&button).and_then(key_letter).is_some();
                    let swipe = if letter && submission.swipe_wanted() { layout.swipe_keys() } else { None }
                        .map(|keys| Swipe { button: button.clone(), keys, path: vec![start], moving: false, tap, rest: start });
                    layout.state.waits = Some(Waits { button, x: point.x, y: point.y, slides, repeats: false, slid: false, swipe });
                    drawing::queue_redraw(ui_keyboard);
                    unsafe { eek_gtk_keyboard_emit_feedback(ui_keyboard); }
                    return;
                }
                if layout.shape.get_button(&button).map(|b| b.name.to_bytes() == crate::compact::MIC).unwrap_or(false) { crate::compact::pressed(); }
                if let Some(keycodes) = layout.shape.get_button(&button).filter(|b| b.name.to_bytes() == crate::compact::INTERRUPT).map(|b| b.keycodes.clone()) {
                    submission.press_with_control((&button).into(), &keycodes, Timestamp(time));
                    layout.state.active_buttons.insert(button.clone(), KeyState { pressed: PressType::Pressed });
                    drawing::queue_redraw(ui_keyboard);
                    unsafe { eek_gtk_keyboard_emit_feedback(ui_keyboard); }
                    return;
                }
                let letter = layout.shape.get_button(&button).and_then(key_letter).is_some();
                let keys = if letter && submission.swipe_wanted() { layout.swipe_keys() } else { None };
                match keys {
                    Some(keys) => {
                        // looks pressed; what it types is decided when the finger lifts
                        layout.state.active_buttons.insert(button.clone(), KeyState { pressed: PressType::Pressed });
                        let letter = layout.shape.get_button(&button).and_then(key_letter).map(|l| l.to_string());
                        if let Some(l) = letter { submission.letter_down((&button).into(), &l); }
                        layout.state.swipe = Some(Swipe { button, keys, path: vec![start], moving: false, tap, rest: start });
                    },
                    None => {
                        submission.note_tap(tap);
                        seat::handle_press_key(layout, &mut submission, Timestamp(time), &button);
                    },
                }
                // maybe TODO: draw on the display buffer here
                drawing::queue_redraw(ui_keyboard);
                unsafe {
                    eek_gtk_keyboard_emit_feedback(ui_keyboard);
                }
            };
        }

        // FIXME: this will work funny
        // when 2 touch points are on buttons and moving one after another
        // Solution is to have separate pressed lists for each point
        #[no_mangle]
        pub extern "C"
        fn squeek_layout_drag(
            layout: *mut Layout,
            submission: CSubmission,
            x_widget: f64, y_widget: f64,
            widget_to_layout: Transformation,
            time: u32,
            popover: actors::popover::c::Actor,
            app_state: receiver::c::State,
            ui_keyboard: EekGtkKeyboard,
        ) {
            let time = Timestamp(time);
            let layout = unsafe { &mut *layout };
            let submission_rc = submission.clone_ref();
            // after the borrow ends: watch a commit held behind BackSpaces
            let _watch = crate::submission::WatchHeldOnDrop(submission_rc.clone());
            let mut submission = submission_rc.borrow_mut();
            // We only need to query state here, not update.
            // A copy is enough.
            let popover_state = popover.clone_owned();
            let app_state = app_state.clone_owned();
            let ui_backend = UIBackend {
                widget_to_layout,
                keyboard: ui_keyboard,
            };
            let point = ui_backend.widget_to_layout.forward(
                Point { x: x_widget, y: y_widget }
            );

            if let Some(space) = &mut layout.state.space {
                let steps = space.drag(point.x);
                submission.move_cursor(steps, time);
                return;
            }

            if let Some((button, slide)) = &mut layout.state.erase {
                let was = slide.sliding;
                let other = slide.drag(point.x);
                let begun = if slide.sliding && !was { submission.erase_slide_begins((&*button).into(), time) } else { Some(was) };
                // (not yet: with the finger's next step)
                if begun.is_none() { slide.sliding = false; slide.words = 0; return; }
                if begun == Some(true) {
                    if other {
                        submission.erase_slide(slide.words);
                        unsafe { eek_gtk_keyboard_emit_feedback(ui_keyboard); }
                    }
                    return;
                }
                // (an app that does not tell its text: as without it)
                if slide.sliding { layout.state.erase = None; }
            }

            // the choices of a held letter are open: the finger picks one
            if let Some(at) = submission.choices().map(|(options, _)| layout.choice_under(&point, options)) {
                if let Some(at) = at { submission.choose(at); }
                drawing::queue_redraw(ui_keyboard);
                drawing::redraw_last();
                return;
            }

            // a finger that leaves a terminal's letter begins a word
            if layout.state.leaves_for_a_swipe((point.x as f32, point.y as f32)) {
                submission.swipe_begins();
                layout.rest_to_repeat(&mut submission);
                drawing::queue_redraw(ui_keyboard);
                return;
            }

            if let Some(waits) = &mut layout.state.waits {
                let (dx, up) = (point.x - waits.x, waits.y - point.y);
                match waits.slides {
                    Some(options) => if dx.abs() > ROW_SLIDES {
                        waits.slid = true;
                        let options: Vec<String> = options.iter().map(|o| o.to_string()).collect();
                        // (a quick finger is over its choice already, and may not move again)
                        let at = layout.choice_under(&point, &options);
                        submission.open_choices(options);
                        if let Some(at) = at { submission.choose(at); }
                        drawing::queue_redraw(ui_keyboard);
                    },
                    None => if waits.swipe.is_none() && !waits.repeats && up > REPEATS_UP && up > dx.abs() {
                        let button = waits.button.clone();
                        let letter = layout.shape.get_button(&button).filter(|b| key_letter(b).is_some()).map(|b| b.action.clone());
                        if let Some(Action::Submit { text: Some(t), .. }) = letter {
                            waits.repeats = true;
                            layout.state.active_buttons.remove(&button);
                            seat::handle_press_key(layout, &mut submission, time, &button);
                            submission.repeat(Some(&t));
                        }
                    },
                }
                return;
            }

            if let Some(swipe) = &mut layout.state.swipe {
                let was = swipe.moving;
                swipe.drag((point.x as f32, point.y as f32));
                if swipe.moving && !was {
                    let button = swipe.button.clone();
                    submission.swipe_begins();
                    layout.state.active_buttons.remove(&button);
                    drawing::queue_redraw(ui_keyboard);
                }
                if submission.in_terminal() { layout.rest_to_repeat(&mut submission); }
                return;
            }

            let pressed_buttons = layout.state.active_buttons.clone();
            let pressed_buttons = pressed_buttons.iter_pressed();
            // One touch types one key, the one it landed on. A thumb rolls a
            // little while it is down; pressing whatever key it rolls onto
            // typed that one too ("hio", or a space, a "v" and a space).
            // Slid well away, the key is let go: that stops a repeating BackSpace.
            for (button, _key_state) in pressed_buttons {
                if !layout.is_near_button(button, &point) {
                    seat::handle_release_key(
                        layout,
                        &mut submission,
                        Some(&ui_backend),
                        time,
                        Some((&popover_state, app_state.clone())),
                        button,
                    );
                }
            }
            drawing::queue_redraw(ui_keyboard);
        }

        #[cfg(test)]
        mod test {
            use super::*;

            fn near(a: f64, b: f64) -> bool {
                (a - b).abs() < ((a + b) * 0.001f64).abs()
            }

            #[test]
            fn transform_back() {
                let transform = Transformation {
                    origin_x: 10f64,
                    origin_y: 11f64,
                    scale_x: 12f64,
                    scale_y: 13f64,
                };
                let point = Point { x: 1f64, y: 1f64 };
                let transformed = transform.reverse(transform.forward(point.clone()));
                assert!(near(point.x, transformed.x));
                assert!(near(point.y, transformed.y));
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Label {
    /// Text used to display the symbol
    Text(CString),
    /// Icon name used to render the symbol
    IconName(CString),
}

/// The definition of an interactive button
#[derive(Clone, Debug, PartialEq)]
pub struct Button {
    /// ID string, e.g. for CSS
    pub name: CString,
    /// Label to display to the user
    pub label: Label,
    pub size: Size,
    /// The name of the visual class applied
    pub outline_name: CString,
    // action-related stuff
    /// A cache of raw keycodes derived from Action::Submit given a keymap
    pub keycodes: Vec<KeyCode>,
    /// Static description of what the key does when pressed or released
    pub action: Action,
}

impl Button {
    pub fn get_bounds(&self) -> c::Bounds {
        c::Bounds {
            x: 0.0, y: 0.0,
            width: self.size.width, height: self.size.height,
        }
    }
}

/// The representation of a row of buttons
#[derive(Clone, Debug)]
pub struct Row {
    /// Buttons together with their offset from the left relative to the row.
    /// ie. the first button always start at 0.
    buttons: Vec<(f64, Button)>,

    /// Total size of the row
    size: Size,
}

impl Row {
    pub fn new(buttons: Vec<(f64, Button)>) -> Row {
        // Make sure buttons are sorted by offset.
        debug_assert!({
            let mut sorted = buttons.clone();
            sorted.sort_by(|(f1, _), (f2, _)| f1.partial_cmp(f2).unwrap());

            sorted.iter().map(|(f, _)| *f).collect::<Vec<_>>()
                == buttons.iter().map(|(f, _)| *f).collect::<Vec<_>>()
        });

        let width = buttons.iter().next_back()
            .map(|(x_offset, button)| button.size.width + x_offset)
            .unwrap_or(0.0);

        let height = find_max_double(
            buttons.iter(),
            |(_offset, button)| button.size.height,
        );

        Row { buttons, size: Size { width, height } }
    }

    pub fn get_size(&self) -> Size {
        self.size.clone()
    }

    pub fn get_buttons(&self) -> &Vec<(f64, Button)> {
        &self.buttons
    }

    /// Finds the first button that covers the specified point
    /// relative to row's position's origin.
    /// Returns its index too.
    fn find_button_by_position(&self, x: f64) -> (&Button, usize)
    {
        // Buttons are sorted so we can use a binary search to find the clicked
        // button. Note this doesn't check whether the point is actually within
        // a button. This is on purpose as we want a click past the left edge of
        // the left-most button to register as a click.
        let result = self.buttons.binary_search_by(
            |&(f, _)| f.partial_cmp(&x).unwrap()
        );

        let index = result.unwrap_or_else(|r| r);
        let index = if index > 0 { index - 1 } else { 0 };

        (&self.buttons[index].1, index)
    }
}

#[derive(Clone, Debug)]
pub struct Spacing {
    pub row: f64,
    pub button: f64,
}

#[derive(Clone)]
pub struct View {
    /// Rows together with their offsets from the top left
    rows: Vec<(c::Point, Row)>,

    /// Total size of the view
    size: Size,
}

impl View {
    pub fn new(rows: Vec<(f64, Row)>) -> View {
        // Make sure rows are sorted by offset.
        debug_assert!({
            let mut sorted = rows.clone();
            sorted.sort_by(|(f1, _), (f2, _)| f1.partial_cmp(f2).unwrap());

            sorted.iter().map(|(f, _)| *f).collect::<Vec<_>>()
                == rows.iter().map(|(f, _)| *f).collect::<Vec<_>>()
        });

        // No need to call `get_rows()`,
        // as the biggest row is the most far reaching in both directions
        // because they are all centered.
        let width = find_max_double(rows.iter(), |(_offset, row)| row.size.width);

        let height = rows.iter().next_back()
            .map(|(y_offset, row)| row.size.height + y_offset)
            .unwrap_or(0.0);

        // Center the rows
        let rows = rows.into_iter().map(|(y_offset, row)| {(
                c::Point {
                    x: (width - row.size.width) / 2.0,
                    y: y_offset,
                },
                row,
            )}).collect::<Vec<_>>();

        View { rows, size: Size { width, height } }
    }
    /// A thumb that aims at a letter of the top row often lands a little high.
    /// Where the row above is lower than the letters' (the action row: voice
    /// typing, the one-row keyboard, paste, hide), its lowest quarter belongs
    /// to the letters: a slip there must not start the microphone.
    fn reaches_below_actions(&self, y: f64) -> bool {
        match (self.rows.get(0), self.rows.get(1)) {
            (Some((_, actions)), Some((top, letters))) =>
                actions.size.height < letters.size.height
                    && y >= top.y - actions.size.height / 4.0,
            _ => false,
        }
    }

    /// Finds the first button that covers the specified point
    /// relative to view's position's origin.
    /// Returns also (row, column) index.
    fn find_button_by_position(&self, point: c::Point)
        -> Option<(&Button, (usize, usize))>
    {
        // Only test bounds of the view here, letting rows/column search extend
        // to the edges of these bounds.
        let bounds = c::Bounds {
            x: 0.0,
            y: 0.0,
            width: self.size.width,
            height: self.size.height,
        };
        if !bounds.contains(&point) {
            return None;
        }

        // Rows are sorted so we can use a binary search to find the row.
        let result = self.rows.binary_search_by(
            |(f, _)| f.y.partial_cmp(&point.y).unwrap()
        );

        let index = result.unwrap_or_else(|r| r);
        let index = if index > 0 { index - 1 } else { 0 };
        let index = if index == 0 && self.reaches_below_actions(point.y) { 1 } else { index };

        let row = &self.rows[index];
        let (button, button_index)
            = row.1.find_button_by_position(point.x - row.0.x);

        Some((
            &button,
            (index, button_index),
        ))
    }

    pub fn get_size(&self) -> Size {
        self.size.clone()
    }

    /// Returns positioned rows, with appropriate x offsets (centered)
    pub fn get_rows(&self) -> &Vec<(c::Point, Row)> {
        &self.rows
    }

    /// Returns a size which contains all the views
    /// if they are all centered on the same point.
    pub fn calculate_super_size(views: Vec<&View>) -> Size {
        Size {
            height: find_max_double(
                views.iter(),
                |view| view.size.height,
            ),
            width: find_max_double(
                views.iter(),
                |view| view.size.width,
            ),
        }
    }
}

/// The physical characteristic of layout for the purpose of styling
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ArrangementKind {
    Base = 0,
    Wide = 1,
}

#[derive(Debug, PartialEq)]
pub struct Margins {
    pub top: f64,
    pub bottom: f64,
    pub left: f64,
    pub right: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LatchedState {
    /// Holds view to return to.
    FromView(String),
    Not,
}

/// Associates the state of a layout with its definition.
/// Contains everything necessary to present this layout to the user
/// and to determine its reactions to inputs.
pub struct Layout {
    pub state: LayoutState,
    pub shape: LayoutData,
}

/// Button position for the pressed buttons list
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ButtonPosition {
    // There's only ever going to be a handul of pressed buttons,
    // so as inefficient as String is, it won't make a difference.
    // In the worst case, views can turn into indices in the description.
    pub view: String,
    /// Index to the view's row.
    pub row: usize,
    /// Index to the row's button.
    pub position_in_row: usize,
}

#[derive(Clone)]
pub struct ActiveButtons(HashMap<ButtonPosition, KeyState>);

enum Presence {
    Missing,
    Present,
}

static RELEASED: KeyState = KeyState { pressed: PressType::Released };

impl ActiveButtons {
    fn insert(&mut self, button: ButtonPosition, state: KeyState) -> Presence {
        match self.0.insert(button, state) {
            Some(_) => Presence::Present,
            None => Presence::Missing,
        }
    }
    
    pub fn get(&self, button: &ButtonPosition) -> &KeyState {
        self.0.get(button)
            .unwrap_or(&RELEASED)
    }
    fn remove(&mut self, button: &ButtonPosition) -> Presence {
        match self.0.remove(button) {
            Some(_) => Presence::Present,
            None => Presence::Missing,
        }
    }
    pub fn iter_pressed(&self) -> impl Iterator<Item=(&ButtonPosition, &KeyState)> {
        self.0.iter().filter(|(_p, s)| s.pressed == PressType::Pressed)
    }
}

/// Changeable state that can't be derived from the definition of the layout.
pub struct LayoutState {
    pub current_view: String,

    // If current view is latched,
    // clicking any button that emits an action (erase, submit, set modifier)
    // will cause lock buttons to unlatch.
    view_latched: LatchedState,
    // a Vec would be enough, but who cares, this will be small & fast enough
    // TODO: turn those into per-input point *_buttons to track dragging.
    // The renderer doesn't need the list of pressed keys any more,
    // because it needs to iterate
    // through all buttons of the current view anyway.
    // When the list tracks actual location,
    // it becomes possible to place popovers and other UI accurately.
    /// Buttons not in this list are in their base state:
    /// not pressed.
    /// Latched/locked appearance is derived from current view
    /// and button metadata.
    pub active_buttons: ActiveButtons,
    /// A finger that went down on a letter while swipe typing is on
    swipe: Option<Swipe>,
    /// A finger on the space bar, while sliding moves the cursor
    space: Option<SpaceSlide>,
    /// A finger on a key of a terminal that can become something else
    waits: Option<Waits>,
    /// A finger on Backspace, while sliding takes words
    erase: Option<(ButtonPosition, crate::erased::EraseSlide)>,
}

/// A touch on the space bar: a space when the finger lifts, unless it slid
struct SpaceSlide {
    button: ButtonPosition,
    x: f64,
    sliding: bool,
}

/// How far a finger slides, in layout units (a letter key is 36 wide), before
/// it moves the cursor, and how far for each letter after that. A thumb that
/// hits the space bar rolls less than half a key.
const SLIDE_STARTS: f64 = 22.0;
const SLIDE_STEP: f64 = 9.0;

impl SpaceSlide {
    /// Letters to move for a finger that is now at `x`
    fn drag(&mut self, x: f64) -> i32 {
        let far = x - self.x;
        if !self.sliding {
            if far.abs() < SLIDE_STARTS { return 0; }
            // the way to here counts as one letter
            self.sliding = true;
            self.x = x;
            return far.signum() as i32;
        }
        let steps = (far / SLIDE_STEP).trunc();
        self.x += steps * SLIDE_STEP;
        steps as i32
    }
}

impl LayoutState {
    /// The finger is far enough from a letter that waits to be swiping: the
    /// letter gives way to the swipe. True if it just did.
    fn leaves_for_a_swipe(&mut self, p: (f32, f32)) -> bool {
        let moving = match self.waits.as_mut().and_then(|w| w.swipe.as_mut()) {
            Some(swipe) => { swipe.drag(p); swipe.moving },
            None => false,
        };
        if !moving { return false; }
        if let Some(waits) = self.waits.take() {
            self.active_buttons.remove(&waits.button);
            self.swipe = waits.swipe;
        }
        true
    }

    fn drop_moving_swipe(&mut self) {
        if self.swipe.as_ref().map(|s| s.moving).unwrap_or(false) {
            if let Some(s) = self.swipe.take() { self.active_buttons.remove(&s.button); }
        }
    }
}

/// A touch that is a tap until it has moved off its key, then a swipe. The
/// letter waits for the finger to lift: typed at once it would have to be
/// taken back from the app when the finger moves on.
struct Swipe {
    button: ButtonPosition,
    keys: crate::swipe::Keys,
    /// Where on the key it went down
    tap: Option<(f32, f32)>,
    path: Vec<(f32, f32)>,
    moving: bool,
    /// Where the finger last came to rest, about
    rest: (f32, f32),
}

/// A resting finger trembles; this far, in key widths, it has moved on
const REST_WITHIN: f32 = 0.25;


/// A key of a terminal that is typed when the finger lifts
struct Waits {
    button: ButtonPosition,
    x: f64,
    y: f64,
    /// What it can become without being held
    slides: Option<&'static [&'static str]>,
    repeats: bool,
    /// Its choices came up under a sliding finger
    slid: bool,
    /// The word this letter may begin, while swiping is on
    swipe: Option<Swipe>,
}

/// This far sideways the extra row's choices open, this far up a letter repeats
const ROW_SLIDES: f64 = 14.0;
const REPEATS_UP: f64 = 24.0;

/// How far from where it went down, in key widths, a finger is swiping.
/// A tap's roll stays below half a key.
const SWIPE_STARTS: f32 = 0.8;

impl Swipe {
    fn drag(&mut self, p: (f32, f32)) {
        let far = |a: (f32, f32)| ((a.0 - p.0).powi(2) + (a.1 - p.1).powi(2)).sqrt() / self.keys.unit();
        if self.path.last().map(|l| far(*l) < 0.03).unwrap_or(false) { return; }
        self.moving = self.moving || far(self.path[0]) > SWIPE_STARTS;
        self.path.push(p);
    }

    /// Has the finger moved on since it was last asked?
    fn moved_on(&mut self) -> bool {
        let (x, y) = match self.path.last() { Some(p) => *p, None => return false };
        let far = ((x - self.rest.0).powi(2) + (y - self.rest.1).powi(2)).sqrt() / self.keys.unit();
        if far > REST_WITHIN { self.rest = (x, y); }
        far > REST_WITHIN
    }

    /// The finger has only gone up from its key so far
    fn only_up(&self) -> bool {
        let ((x0, y0), (x, y)) = match (self.path.first(), self.path.last()) { (Some(a), Some(b)) => (*a, *b), _ => return false };
        y0 - y > (x - x0).abs() && (y0 - y) as f64 > REPEATS_UP
    }
}

/// What a key of a terminal can become: by sliding at once, and when held
fn may_become(button: &Button) -> Option<(Option<&'static [&'static str]>, Vec<String>)> {
    if let Some(row) = crate::submission::row_choices(button.name.to_bytes()) {
        return Some((Some(row), row.iter().map(|o| o.to_string()).collect()));
    }
    match &button.action {
        Action::Submit { text: Some(t), .. } => {
            let options = crate::submission::choices_when_held(t.to_str().ok()?);
            if options.is_empty() { None } else { Some((None, options)) }
        },
        _ => None,
    }
}

fn is_space(button: &Button) -> bool {
    matches!(&button.action, Action::Submit { text: Some(t), .. } if t.as_bytes() == b" ")
}

/// How tall the row of digits is, of a letter row
pub const NUMBER_ROW_HEIGHT: f64 = 0.65;
/// ... and what it adds to a keyboard of four rows
pub const NUMBER_ROW_GROWTH: f64 = 1.0 + NUMBER_ROW_HEIGHT / 4.0;

/// The letter a key types, if it types one
fn key_letter(button: &Button) -> Option<char> {
    match &button.action {
        Action::Submit { text: Some(t), .. } => {
            let mut c = t.to_str().ok()?.chars();
            c.next().filter(|l| c.next().is_none() && l.is_ascii_alphabetic())
        },
        _ => None,
    }
}

/// Where the keys begin, and how wide they are together
fn one_side(hand: &str, width: f64) -> (f64, f64) {
    const SHARE: f64 = 0.82;
    match hand {
        "left" => (0.0, width * SHARE),
        "right" => (width * (1.0 - SHARE), width * SHARE),
        _ => (0.0, width),
    }
}

/// A builder structure for picking up layout data from storage
pub struct LayoutParseData {
    /// Point is the offset within the panel
    /// (transformed to layout's coordinate space).
    pub views: HashMap<String, (c::Point, View)>,
    /// xkb keymaps applicable to the contained keys
    pub keymaps: Vec<CString>,
    pub margins: Margins,
}

/// Static, cacheable information for the layout
pub struct LayoutData {
    pub margins: Margins,
    pub kind: ArrangementKind,
    pub purpose: ContentPurpose,

    // Views own the actual buttons which have state
    // Maybe they should own UI only,
    // and keys should be owned by a dedicated non-UI-State?
    /// Point is the offset within the layout
    pub views: HashMap<String, (c::Point, View)>,

    // Non-UI stuff
    /// xkb keymaps applicable to the contained keys. Unchangeable
    pub keymaps: Vec<CString>,
}

#[derive(Debug)]
struct NoSuchView;

impl fmt::Display for NoSuchView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "No such view")
    }
}


impl LayoutData {
    fn get_button(&self, button: &ButtonPosition) -> Option<&Button> {
        let (_, view) = self.views.get(&button.view)?;
        let (_, row) = view.rows.get(button.row)?;
        let (_, key) = row.buttons.get(button.position_in_row)?;
        Some(key)
    }

    /// The keys that type this letter when a modifier is on
    fn keycodes_of(&self, letter: char) -> Vec<KeyCode> {
        self.views.values().flat_map(|(_, view)| view.rows.iter()).flat_map(|(_, row)| row.buttons.iter())
            .find(|(_, b)| key_letter(b) == Some(letter)).map(|(_, b)| b.keycodes.clone()).unwrap_or_default()
    }

    fn find_button_place(&self, button: &ButtonPosition) -> Option<procedures::Place> {
        let (_, view) = self.views.get(&button.view)?;
        procedures::find_button_place(view, (button.row, button.position_in_row))
    }
    
    /// Calculates size without margins
    fn calculate_inner_size(&self) -> Size {
        View::calculate_super_size(
            self.views.iter().map(|(_, (_offset, v))| v).collect()
        )
    }

    /// Size including margins
    pub fn calculate_size(&self) -> Size {
        let inner_size = self.calculate_inner_size();
        Size {
            width: self.margins.left + inner_size.width + self.margins.right,
            height: (
                self.margins.top
                + inner_size.height
                + self.margins.bottom
            ),
        }
    }

    pub fn calculate_transformation(
        &self,
        available: Size,
    ) -> c::Transformation {
        // for one thumb: the keys keep to one side of an upright phone
        let hand = if self.kind == ArrangementKind::Base { crate::state::choice("one-handed") } else { String::new() };
        let (left, wide) = one_side(&hand, available.width);
        let mut place = self.calculate_transformation_in(Size { width: wide, height: available.height });
        place.origin_x += left;
        place
    }

    fn calculate_transformation_in(&self, available: Size) -> c::Transformation {
        let gsettings = Settings::new("sm.puri.Squeekboard");
        let stretch_layout_to_fit_panel = gsettings.boolean ("layout-shape-changes-to-fit-panel");

        let layout_stretching_limit: f64;
        if stretch_layout_to_fit_panel == true {
            // The "Base"-layout-shape is intended for use on small displays,
            // and thus should fill the available space.
            if self.kind == ArrangementKind::Base { layout_stretching_limit = 5.0 }
            // The "Wide"-layout-shape is also used on monitors,
            // and thus should not stretch more than necessary.
            else { layout_stretching_limit = 1.4 }
        }
        else { layout_stretching_limit = 1.0 }

        let size = self.calculate_size();
        let h_scale = available.width / size.width;
        let v_scale = available.height / size.height;
        // Stretch layouts to fill available space, up to some reasonable limits.
        // TODO: On screens that are too large to be held during normal use (such as monitors),
        // layouts should probably not stretch to fit the panel.
        let scale_x = if stretch_layout_to_fit_panel == true {
                          if (h_scale / v_scale) <= layout_stretching_limit { h_scale }
                          else { v_scale }
                      }
                      else if h_scale / v_scale < 1.0 { h_scale }
                      else { v_scale };
        let scale_y = if stretch_layout_to_fit_panel == true && h_scale / v_scale > 0.49 { v_scale }
                      else { cmp::min(FloatOrd(h_scale), FloatOrd(v_scale)).0 };
        let outside_margins = c::Transformation {
            origin_x: (available.width - (scale_x * size.width)) / 2.0,
            origin_y: (available.height - (scale_y * size.height)) / 2.0,
            scale_x,
            scale_y,
        };
        outside_margins.chain(c::Transformation {
            origin_x: self.margins.left,
            origin_y: self.margins.top,
            scale_x: 1.0,
            scale_y: 1.0,
        })
    }
}

// Unfortunately, changes are not atomic due to mutability :(
// An error will not be recoverable
// The usage of &mut on Rc<RefCell<KeyState>> doesn't mean anything special.
// Cloning could also be used.
impl Layout {
    pub fn new(data: LayoutParseData, kind: ArrangementKind, purpose: ContentPurpose) -> Layout {
        Layout {
            shape: LayoutData {
                kind,
                views: data.views,
                keymaps: data.keymaps,
                margins: data.margins,
                purpose,
            },
            state: LayoutState {
                current_view: "base".to_owned(),
                view_latched: LatchedState::Not,
                active_buttons: ActiveButtons(HashMap::new()),
                swipe: None,
                space: None,
                waits: None,
                erase: None,
            },
        }
    }

    pub fn get_current_view_position(&self) -> &(c::Point, View) {
        &self.shape.views
            .get(&self.state.current_view).expect("Selected nonexistent view")
    }

    pub fn get_current_view(&self) -> &View {
        &self.shape.views.get(&self.state.current_view).expect("Selected nonexistent view").1
    }

    fn set_view(&mut self, view: String) -> Result<(), NoSuchView> {
        if self.shape.views.contains_key(&view) {
            self.state.current_view = view;
            Ok(())
        } else {
            Err(NoSuchView)
        }
    }

    // Layout is passed around mutably,
    // so better keep the field away from direct access.
    pub fn get_view_latched(&self) -> &LatchedState {
        &self.state.view_latched
    }
    
    /// Returns index within current view
    /// Where on its letter key a touch landed: from the centre, in units of
    /// the distance to the next key and the next row
    fn tap_at(&self, point: &c::Point) -> Option<(f32, f32)> {
        let mut best: Option<(f64, (f32, f32))> = None;
        self.foreach_visible_button(|offset, button, _| {
            let (dx, dy) = (point.x - offset.x - button.size.width / 2.0, point.y - offset.y - button.size.height / 2.0);
            let far = (dx / button.size.width).powi(2) + (dy / button.size.height).powi(2);
            if best.map(|b| far < b.0).unwrap_or(true) {
                best = Some((far, ((dx / button.size.width) as f32, (dy / button.size.height) as f32)));
            }
        });
        best.map(|b| b.1)
    }

    /// The letters on screen, for swipe typing
    fn swipe_keys(&self) -> Option<crate::swipe::Keys> {
        let mut letters = Vec::new();
        self.foreach_visible_button(|offset, button, _| {
            if let Some(l) = key_letter(button) {
                letters.push((l.to_ascii_lowercase(), (offset.x + button.size.width / 2.0) as f32, (offset.y + button.size.height / 2.0) as f32));
            }
        });
        crate::swipe::Keys::new(letters)
    }

    /// The letter key that a tap on the key `hit` was meant for, and where the
    /// tap is from its centre. None: the key that was hit.
    fn aimed(&self, point: &c::Point, hit: (usize, usize), next: impl FnOnce() -> Option<(crate::autocorrect::aim::Next, crate::autocorrect::thumb::Lean)>) -> Option<((usize, usize), (f32, f32))> {
        use crate::autocorrect::aim::{aim, AimWeights, Near};
        let mut near = Vec::new();
        self.foreach_visible_button(|offset, button, index| {
            let dx = ((point.x - offset.x - button.size.width / 2.0) / button.size.width) as f32;
            let dy = ((point.y - offset.y - button.size.height / 2.0) / button.size.height) as f32;
            if dx.abs() < 1.0 && dy.abs() < 1.0 {
                if let Some(letter) = key_letter(button) { near.push((index, Near { letter, dx, dy })); }
            }
        });
        let at = near.iter().find(|n| n.0 == hit)?.1;
        let w = AimWeights::default();
        if at.dx.abs() <= w.core && at.dy.abs() <= w.core { return None; }
        let others: Vec<Near> = near.iter().filter(|n| n.0 != hit).map(|n| n.1).collect();
        let (next, lean) = next()?;
        let to = aim(at, &others, &next, &lean, &w);
        near.iter().find(|n| n.1 == to && n.0 != hit).map(|n| (n.0, (to.dx, to.dy)))
    }

    fn find_index_by_position(&self, point: c::Point) -> Option<(usize, usize)> {
        let (offset, view) = self.get_current_view_position();
        view.find_button_by_position(point - offset)
            .map(|(_b, i)| i)
    }

    /// Is the point on this button of the current view, or less than a
    /// letter key away from it?
    fn is_near_button(&self, pos: &ButtonPosition, point: &c::Point) -> bool {
        const AWAY_X: f64 = 40.0;
        const AWAY_Y: f64 = 50.0;
        if pos.view != self.state.current_view { return false; }
        let mut near = false;
        self.foreach_visible_button(|offset, button, index| {
            if index == (pos.row, pos.position_in_row) {
                near = point.x > offset.x - AWAY_X && point.x < offset.x + button.size.width + AWAY_X
                    && point.y > offset.y - AWAY_Y && point.y < offset.y + button.size.height + AWAY_Y;
            }
        });
        near
    }

    /// The finger lifts from a key that has typed nothing yet
    fn type_waiting(&mut self, submission: &mut Submission, waits: Waits, choice: Option<crate::submission::Choices>, time: Timestamp) {
        // (typed when the finger went up; released with the other keys)
        if waits.repeats { return; }
        // (the lift got lost and its choice went with it, finger_gone(): not a
        // tap, Ctrl would stay on for the next letter)
        if waits.slid && choice.is_none() { self.state.active_buttons.remove(&waits.button); return; }
        // (its own key in the extra row: a tap)
        let choice = choice.filter(|c| waits.slides.is_none() || !c.is_first());
        let choice = match choice {
            // (what a tap does next happens when the caller releases the key)
            None => { self.state.active_buttons.remove(&waits.button); seat::handle_press_key(self, submission, time, &waits.button); return; },
            Some(c) => c,
        };
        self.state.active_buttons.remove(&waits.button);
        let button = match self.shape.get_button(&waits.button) { Some(b) => b.clone(), None => return };
        let control = if waits.slides.is_some() { crate::submission::control_letter(choice.chosen()) } else { None };
        let (keycodes, modifier) = match control {
            Some(letter) => (self.shape.keycodes_of(letter), Some(Modifier::Control)),
            None if choice.chosen() == crate::submission::BACKTAB => (button.keycodes.clone(), Some(Modifier::Shift)),
            None => (Vec::new(), None),
        };
        submission.type_choice((&waits.button).into(), &choice, &keycodes, modifier, time);
        // as after a key: a latched shift lets go
        if !matches!(button.action, Action::ApplyModifier(_)) { self.apply_view_transition(&button.action); }
    }

    /// With swiping on in a terminal, up from a letter is the way into a word
    /// as well: the letter repeats once the finger rests there
    fn rest_to_repeat(&mut self, submission: &mut Submission) {
        let swipe = match &mut self.state.swipe { Some(s) if s.moving => s, _ => return };
        if submission.has_repeated() || !swipe.moved_on() { return; }
        let letter = if swipe.only_up() { self.shape.get_button(&swipe.button).map(|b| b.action.clone()) } else { None };
        match letter {
            Some(Action::Submit { text: Some(t), .. }) => submission.repeat_after_rest(&t),
            _ => submission.repeat(None),
        }
    }

    /// Which of the choices of the held letter is under the finger
    fn choice_under(&self, point: &c::Point, options: &[String]) -> Option<usize> {
        let (held, _) = self.state.active_buttons.iter_pressed().next()?;
        let width = self.shape.calculate_size().width;
        let mut at = None;
        self.foreach_visible_button(|offset, button, index| {
            if index == (held.row, held.position_in_row) { 
                // over its own key: the first one
                let over = point.x >= offset.x && point.x < offset.x + button.size.width;
                at = Some(if over { 0 } else { drawing::choice_at(point.x, offset.x, drawing::choice_cell(button.size.width, options, width), options.len(), width) });
            }
        });
        at
    }

    /// Is a finger drawing a word?
    pub fn is_swiping(&self) -> bool { self.state.swipe.as_ref().map(|s| s.moving).unwrap_or(false) }

    /// Returns index within current view too.
    pub fn foreach_visible_button<F>(&self, mut f: F)
        where F: FnMut(c::Point, &Button, (usize, usize))
    {
        let (view_offset, view) = self.get_current_view_position();
        let rows = view.get_rows().iter().enumerate();
        for (row_idx, (row_offset, row)) in rows {
            let buttons = row.buttons.iter().enumerate();
            for (button_idx, (x_offset, button)) in buttons {
                let offset = view_offset
                    + row_offset.clone()
                    + c::Point { x: *x_offset, y: 0.0 };
                f(offset, button, (row_idx, button_idx));
            }
        }
    }

    fn apply_view_transition(
        &mut self,
        action: &Action,
    ) {
        let (transition, new_latched) = Layout::process_action_for_view(
            action,
            &self.state.current_view,
            &self.state.view_latched,
        );

        match transition {
            ViewTransition::UnlatchAll => self.unstick_locks(),
            ViewTransition::ChangeTo(view) => try_set_view(self, view.into()),
            ViewTransition::NoChange => {},
        };

        self.state.view_latched = new_latched;
    }

    /// Unlatch all latched keys,
    /// so that the new view is the one before first press.
    fn unstick_locks(&mut self) {
        if let LatchedState::FromView(name) = self.state.view_latched.clone() {
            match self.set_view(name.clone()) {
                Ok(_) => { self.state.view_latched = LatchedState::Not; }
                Err(e) => log_print!(
                    logging::Level::Bug,
                    "Bad view {}, can't unlatch ({:?})",
                    name,
                    e,
                ),
            }
        }
    }

    /// Last bool is new latch state.
    /// It doesn't make sense when the result carries UnlatchAll,
    /// but let's not be picky.
    ///
    /// Although the state is not defined at the keys
    /// (it's in the relationship between view and action),
    /// keys go through the following stages when clicked repeatedly:
    /// unlocked+unlatched -> locked+latched -> locked+unlatched
    /// -> unlocked+unlatched
    fn process_action_for_view<'a>(
        action: &'a Action,
        current_view: &str,
        latched: &LatchedState,
    ) -> (ViewTransition<'a>, LatchedState) {
        match action {
            Action::Submit { text: _, keys: _ }
                | Action::Erase
                | Action::ApplyModifier(_)
            => {
                let t = match latched {
                    LatchedState::FromView(_) => ViewTransition::UnlatchAll,
                    LatchedState::Not => ViewTransition::NoChange,
                };
                (t, LatchedState::Not)
            },
            Action::SetView(view) => (
                ViewTransition::ChangeTo(view),
                LatchedState::Not,
            ),
            Action::LockView { lock, unlock, latches, looks_locked_from: _ } => {
                use self::ViewTransition as VT;
                let locked = action.is_locked(current_view);
                match (locked, latched, latches) {
                    // Was unlocked, now make locked but latched.
                    (false, LatchedState::Not, true) => (
                        VT::ChangeTo(lock),
                        LatchedState::FromView(current_view.into()),
                    ),
                    // Layout is latched for reason other than this button.
                    (false, LatchedState::FromView(view), true) => (
                        VT::ChangeTo(lock),
                        LatchedState::FromView(view.clone()),
                    ),
                    // Was latched, now only locked.
                    (true, LatchedState::FromView(_), true)
                        => (VT::NoChange, LatchedState::Not),
                    // Was unlocked, can't latch so now make fully locked.
                    (false, _, false)
                        => (VT::ChangeTo(lock), LatchedState::Not),
                    // Was locked, now make unlocked.
                    (true, _, _)
                        => (VT::ChangeTo(unlock), LatchedState::Not),
                }
            },
            _ => (ViewTransition::NoChange, latched.clone()),
        }
    }
}

#[derive(Debug, PartialEq)]
enum ViewTransition<'a> {
    ChangeTo(&'a str),
    UnlatchAll,
    NoChange,
}

fn try_set_view(layout: &mut Layout, view_name: &str) {
    layout.set_view(view_name.into())
        .or_print(
            logging::Problem::Bug,
            &format!("Bad view {}, ignoring", view_name),
        );
}


mod procedures {
    use super::*;

    pub type Place<'v> = (c::Point, &'v Button);

    /// Finds the canvas offset of the button.
    pub fn find_button_place<'v>(
        view: &'v View,
        (row, position_in_row): (usize, usize),
    ) -> Option<Place<'v>> {
        let (row_offset, row) = view.get_rows().get(row)?;
        let (x_offset, button) = row.get_buttons()
            .get(position_in_row)?;
        Some((
            row_offset + c::Point { x: *x_offset, y: 0.0 },
            button,
        ))
    }

    #[cfg(test)]
    mod test {
        use super::*;

        use crate::layout::test::*;

        /// Checks indexing of buttons
        #[test]
        fn view_has_button() {
            let button = make_button("1".into());

            let row = Row::new(vec!((0.1, button)));

            let view = View::new(vec!((1.2, row)));

            assert_eq!(
                find_button_place(&view, (0, 0)),
                Some((
                    c::Point { x: 0.1, y: 1.2 },
                    &make_button("1".into()),
                ))
            );

            let view = View::new(vec![]);
            assert_eq!(
                find_button_place(&view, (0, 0)),
                None,
            );
        }
    }
}

pub struct UIBackend {
    widget_to_layout: c::Transformation,
    keyboard: c::EekGtkKeyboard,
}

/// Top level procedures, dispatching to everything
mod seat {
    use super::*;

    fn handle_press_key_cleaner(
        shape: &LayoutData,
        submission: &mut Submission,
        time: Timestamp,
        button_pos: &ButtonPosition,
    ) {
        let button = shape.get_button(button_pos).unwrap();
        let action = button.action.clone();
        submission.menu_key = crate::comma_menu::opens_menu(button.name.to_bytes());
        match action {
            Action::Submit {
                text: Some(text),
                keys: _,
            } => submission.handle_press(
                button_pos.into(),
                SubmitData::Text(&text),
                &button.keycodes,
                time,
            ),
            Action::Submit {
                text: None,
                keys: _,
            } => submission.handle_press(
                button_pos.into(),
                SubmitData::Keycodes,
                &button.keycodes,
                time,
            ),
            Action::Erase => submission.handle_press(
                button_pos.into(),
                SubmitData::Erase,
                &button.keycodes,
                time,
            ),
            _ => {},
        };
    }
    
    pub fn handle_press_key(
        layout: &mut Layout,
        submission: &mut Submission,
        time: Timestamp,
        button_pos: &ButtonPosition,
    ) {
        // Send messages
        handle_press_key_cleaner(&layout.shape, submission, time, button_pos);
    
        // Update state
        let find = layout.state.active_buttons.get(button_pos);
        if let KeyState { pressed: PressType::Pressed } = find {
            log_print!(
                logging::Level::Bug,
                "Button {:?} was already pressed", button_pos,
            );
        } else {
            layout.state.active_buttons.insert(
                button_pos.clone(),
                KeyState { pressed: PressType::Pressed },
            );
        }
    }

    fn handle_release_key_cleaner(
        shape: &LayoutData,
        submission: &mut Submission,
        ui: Option<&UIBackend>,
        time: Timestamp,
        // TODO: intermediate measure:
        // passing state conditionally because it's only used for popover.
        // Eventually, it should be used for sumitting button events,
        // and passed always.
        manager: Option<(&actors::popover::State, receiver::State)>,
        button_pos: &ButtonPosition,
    ) -> Action{
        let button = shape.get_button(&button_pos).unwrap();
        let action = button.action.clone();

        // process non-view switching
        match action.clone() {
            Action::Submit { text: _, keys: _ }
                | Action::Erase
            => {
                submission.handle_release(button_pos.into(), time);
            },
            Action::ApplyModifier(modifier) => {
                // FIXME: key id is unneeded with stateless locks
                submission.tap_modifier(button_pos.into(), modifier, time);
            }
            // (not from a password field, or with no field: nothing would change
            // there now, and the next field would come as a surprise)
            Action::Compact(compact) => if ui.is_some() && (!compact || submission.compact_fits()) {
                crate::compact::choose(compact);
            },
            // only show when UI is present
            Action::ShowPreferences => if let Some(ui) = &ui {
                // only show when layout manager is available
                if let Some((manager, app_state)) = manager {
                    let place = shape.find_button_place(button_pos);

                    if let Some((position, button)) = place {
                        let bounds = c::Bounds {
                            x: position.x,
                            y: position.y,
                            width: button.size.width,
                            height: button.size.height,
                        };
                        popover::show(
                            ui.keyboard,
                            ui.widget_to_layout.reverse_bounds(bounds),
                            manager,
                            app_state,
                        );
                    }
                }
            },
            // Other keys are handled in view switcher before.
            _ => {}
        };
        
        action
    }
    
    /// Mutates layout and sends events.
    /// This split away from handle_release_key
    /// in order to pull at least some of the mutation away
    /// from what should some day be core functional logic.
    pub fn handle_release_key(
        layout: &mut Layout,
        submission: &mut Submission,
        ui: Option<&UIBackend>,
        time: Timestamp,
        // TODO: intermediate measure:
        // passing state conditionally because it's only used for popover.
        // Eventually, it should be used for sumitting button events,
        // and passed always.
        manager: Option<(&actors::popover::State, receiver::State)>,
        button_pos: &ButtonPosition,
    ) {
        // Send events
        let action = handle_release_key_cleaner(
            &layout.shape,
            submission,
            ui,
            time,
            manager,
            button_pos,
        );
        
        // Apply state changes
        layout.apply_view_transition(&action);
        
        if let Presence::Missing = layout.state.active_buttons.remove(&button_pos) {
            log_print!(
                logging::Level::Bug,
                "No button to remove from pressed list: {:?}", button_pos
            );
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use std::ffi::CString;

    pub fn make_button(
        name: String,
    ) -> Button {
        Button {
            name: CString::new(name.clone()).unwrap(),
            size: Size { width: 0f64, height: 0f64 },
            outline_name: CString::new("test").unwrap(),
            label: Label::Text(CString::new(name).unwrap()),
            action: Action::SetView("default".into()),
            keycodes: Vec::new(),
        }
    }

    #[test]
    fn latch_lock_unlock() {
        let action = Action::LockView {
            lock: "lock".into(),
            unlock: "unlock".into(),
            latches: true,
            looks_locked_from: vec![],
        };

        assert_eq!(
            Layout::process_action_for_view(&action, "unlock", &LatchedState::Not),
            (ViewTransition::ChangeTo("lock"), LatchedState::FromView("unlock".into())),
        );

        assert_eq!(
            Layout::process_action_for_view(&action, "lock", &LatchedState::FromView("unlock".into())),
            (ViewTransition::NoChange, LatchedState::Not),
        );

        assert_eq!(
            Layout::process_action_for_view(&action, "lock", &LatchedState::Not),
            (ViewTransition::ChangeTo("unlock"), LatchedState::Not),
        );

        assert_eq!(
            Layout::process_action_for_view(&Action::Erase, "lock", &LatchedState::FromView("base".into())),
            (ViewTransition::UnlatchAll, LatchedState::Not),
        );
    }

    #[test]
    fn latch_pop_layout() {
        let switch = Action::LockView {
            lock: "locked".into(),
            unlock: "base".into(),
            latches: true,
            looks_locked_from: vec![],
        };

        let submit = Action::Erase;

        let view = View::new(vec![(
            0.0,
            Row::new(vec![
                (
                    0.0,
                    Button {
                        action: switch.clone(),
                        ..make_button("switch".into())
                    },
                ),
                (
                    1.0,
                    Button {
                        action: submit.clone(),
                        ..make_button("submit".into())
                    },
                ),
            ]),
        )]);

        let mut layout = Layout {
            state: LayoutState {
                current_view: "base".into(),
                view_latched: LatchedState::Not,
                active_buttons: ActiveButtons(HashMap::new()),
                swipe: None,
                space: None,
                waits: None,
                erase: None,
            },
            shape: LayoutData {
                keymaps: Vec::new(),
                kind: ArrangementKind::Base,
                margins: Margins {
                    top: 0.0,
                    left: 0.0,
                    right: 0.0,
                    bottom: 0.0,
                },
                views: hashmap! {
                    // Both can use the same structure.
                    // Switching doesn't depend on the view shape
                    // as long as the switching button is present.
                    "base".into() => (c::Point { x: 0.0, y: 0.0 }, view.clone()),
                    "locked".into() => (c::Point { x: 0.0, y: 0.0 }, view),
                },
                purpose: ContentPurpose::Normal,
            },
        };

        // Basic cycle
        layout.apply_view_transition(&switch);
        assert_eq!(&layout.state.current_view, "locked");
        layout.apply_view_transition(&switch);
        assert_eq!(&layout.state.current_view, "locked");
        layout.apply_view_transition(&submit);
        assert_eq!(&layout.state.current_view, "locked");
        layout.apply_view_transition(&switch);
        assert_eq!(&layout.state.current_view, "base");
        layout.apply_view_transition(&switch);
        // Unlatch
        assert_eq!(&layout.state.current_view, "locked");
        layout.apply_view_transition(&submit);
        assert_eq!(&layout.state.current_view, "base");
    }

    #[test]
    fn reverse_unlatch_layout() {
        let switch = Action::LockView {
            lock: "locked".into(),
            unlock: "base".into(),
            latches: true,
            looks_locked_from: vec![],
        };

        let unswitch = Action::LockView {
            lock: "locked".into(),
            unlock: "unlocked".into(),
            latches: false,
            looks_locked_from: vec![],
        };

        let submit = Action::Erase;

        let view = View::new(vec![(
            0.0,
            Row::new(vec![
                (
                    0.0,
                    Button {
                        action: switch.clone(),
                        ..make_button("switch".into())
                    },
                ),
                (
                    1.0,
                    Button {
                        action: submit.clone(),
                        ..make_button("submit".into())
                    },
                ),
            ]),
        )]);

        let mut layout = Layout {
            state: LayoutState {
                current_view: "base".into(),
                view_latched: LatchedState::Not,
                active_buttons: ActiveButtons(HashMap::new()),
                swipe: None,
                space: None,
                waits: None,
                erase: None,
            },
            shape: LayoutData {
                keymaps: Vec::new(),
                kind: ArrangementKind::Base,
                margins: Margins {
                    top: 0.0,
                    left: 0.0,
                    right: 0.0,
                    bottom: 0.0,
                },
                views: hashmap! {
                    // Both can use the same structure.
                    // Switching doesn't depend on the view shape
                    // as long as the switching button is present.
                    "base".into() => (c::Point { x: 0.0, y: 0.0 }, view.clone()),
                    "locked".into() => (c::Point { x: 0.0, y: 0.0 }, view.clone()),
                    "unlocked".into() => (c::Point { x: 0.0, y: 0.0 }, view),
                },
                purpose: ContentPurpose::Normal,
            },
        };

        layout.apply_view_transition(&switch);
        assert_eq!(&layout.state.current_view, "locked");
        layout.apply_view_transition(&unswitch);
        assert_eq!(&layout.state.current_view, "unlocked");
    }

    #[test]
    fn latch_twopop_layout() {
        let switch = Action::LockView {
            lock: "locked".into(),
            unlock: "base".into(),
            latches: true,
            looks_locked_from: vec![],
        };

        let switch_again = Action::LockView {
            lock: "ĄĘ".into(),
            unlock: "locked".into(),
            latches: true,
            looks_locked_from: vec![],
        };

        let submit = Action::Erase;

        let view = View::new(vec![(
            0.0,
            Row::new(vec![
                (
                    0.0,
                    Button {
                        action: switch.clone(),
                        ..make_button("switch".into())
                    },
                ),
                (
                    1.0,
                    Button {
                        action: submit.clone(),
                        ..make_button("submit".into())
                    },
                ),
            ]),
        )]);

        let mut layout = Layout {
            state: LayoutState {
                current_view: "base".into(),
                view_latched: LatchedState::Not,
                active_buttons: ActiveButtons(HashMap::new()),
                swipe: None,
                space: None,
                waits: None,
                erase: None,
            },
            shape: LayoutData {
                keymaps: Vec::new(),
                kind: ArrangementKind::Base,
                margins: Margins {
                    top: 0.0,
                    left: 0.0,
                    right: 0.0,
                    bottom: 0.0,
                },
                views: hashmap! {
                    // All can use the same structure.
                    // Switching doesn't depend on the view shape
                    // as long as the switching button is present.
                    "base".into() => (c::Point { x: 0.0, y: 0.0 }, view.clone()),
                    "locked".into() => (c::Point { x: 0.0, y: 0.0 }, view.clone()),
                    "ĄĘ".into() => (c::Point { x: 0.0, y: 0.0 }, view),
                },
                purpose: ContentPurpose::Normal,
            },
        };

        // Latch twice, then Ąto-unlatch across 2 levels
        layout.apply_view_transition(&switch);
        println!("{:?}", layout.state.view_latched);
        assert_eq!(&layout.state.current_view, "locked");
        layout.apply_view_transition(&switch_again);
        println!("{:?}", layout.state.view_latched);
        assert_eq!(&layout.state.current_view, "ĄĘ");
        layout.apply_view_transition(&submit);
        println!("{:?}", layout.state.view_latched);
        assert_eq!(&layout.state.current_view, "base");
    }

    #[test]
    fn check_centering() {
        //    A B
        // ---bar---
        let view = View::new(vec![
            (
                0.0,
                Row::new(vec![
                    (
                        0.0,
                        Button {
                            size: Size { width: 5.0, height: 10.0 },
                            ..make_button("A".into())
                        },
                    ),
                    (
                        5.0,
                        Button {
                            size: Size { width: 5.0, height: 10.0 },
                            ..make_button("B".into())
                        },
                    ),
                ]),
            ),
            (
                10.0,
                Row::new(vec![
                    (
                        0.0,
                        Button {
                            size: Size { width: 30.0, height: 10.0 },
                            ..make_button("bar".into())
                        },
                    ),
                ]),
            )
        ]);
        assert!(
            view.find_button_by_position(c::Point { x: 5.0, y: 5.0 })
                .unwrap().0.name.to_str().unwrap() == "A"
        );
        assert!(
            view.find_button_by_position(c::Point { x: 14.99, y: 5.0 })
                .unwrap().0.name.to_str().unwrap() == "A"
        );
        assert!(
            view.find_button_by_position(c::Point { x: 15.01, y: 5.0 })
                .unwrap().0.name.to_str().unwrap() == "B"
        );
        assert!(
            view.find_button_by_position(c::Point { x: 25.0, y: 5.0 })
                .unwrap().0.name.to_str().unwrap() == "B"
        );
    }

    #[test]
    fn the_foot_of_a_lower_action_row_belongs_to_the_letters() {
        let row = |name: &str, height| Row::new(vec![(0.0, Button {
            size: Size { width: 10.0, height },
            ..make_button(name.into())
        })]);
        let hit = |view: &View, y| view.find_button_by_position(c::Point { x: 5.0, y })
            .unwrap().0.name.to_str().unwrap().to_string();
        let view = View::new(vec![(0.0, row("mic", 40.0)), (40.0, row("q", 52.0))]);
        assert_eq!(hit(&view, 1.0), "mic");
        assert_eq!(hit(&view, 29.9), "mic");
        assert_eq!(hit(&view, 30.0), "q");
        assert_eq!(hit(&view, 41.0), "q");
        // rows of one height share nothing: a number row above the letters stays whole
        let even = View::new(vec![(0.0, row("1", 52.0)), (52.0, row("q", 52.0))]);
        assert_eq!(hit(&even, 51.9), "1");
    }

    #[test]
    fn a_swipe_taken_over_types_nothing_rolling() {
        let button = ButtonPosition { view: "base".into(), row: 0, position_in_row: 0 };
        let keys = || crate::swipe::Keys::new(('a'..='z').enumerate().map(|(i, c)| (c, (i % 10) as f32 * 36.0, (i / 10) as f32 * 52.0)).collect::<Vec<_>>()).unwrap();
        let state = |moving| LayoutState { waits: None, erase: None,
            current_view: "base".into(), view_latched: LatchedState::Not, active_buttons: ActiveButtons(HashMap::new()),
            swipe: Some(Swipe { button: button.clone(), keys: keys(), tap: None, path: vec![(0.0, 0.0)], moving, rest: (0.0, 0.0) }),
            space: None,
        };
        let mut s = state(true);
        s.drop_moving_swipe();
        assert!(s.swipe.is_none());
        let mut s = state(false);
        s.drop_moving_swipe();
        assert!(s.swipe.is_some(), "a tap is typed when the next finger lands");
    }

    #[test]
    fn a_letter_of_a_terminal_begins_a_word() {
        let button = ButtonPosition { view: "base".into(), row: 0, position_in_row: 0 };
        let keys = || crate::swipe::Keys::new(('a'..='z').enumerate().map(|(i, c)| (c, (i % 10) as f32 * 36.0, (i / 10) as f32 * 52.0)).collect::<Vec<_>>()).unwrap();
        let state = |swipes: bool| {
            let swipe = if swipes { Some(Swipe { button: button.clone(), keys: keys(), tap: None, path: vec![(0.0, 0.0)], moving: false, rest: (0.0, 0.0) }) } else { None };
            LayoutState {
                waits: Some(Waits { button: button.clone(), x: 0.0, y: 0.0, slides: None, repeats: false, slid: false, swipe }), erase: None,
                current_view: "base".into(), view_latched: LatchedState::Not, active_buttons: ActiveButtons(HashMap::new()), swipe: None, space: None,
            }
        };
        let mut s = state(true);
        assert!(!s.leaves_for_a_swipe((10.0, 5.0)) && s.waits.is_some() && s.swipe.is_none(), "a rolling thumb: still a tap");
        assert!(s.leaves_for_a_swipe((40.0, 5.0)) && s.waits.is_none());
        let swipe = s.swipe.as_ref().unwrap();
        assert!(swipe.moving && swipe.path.len() == 3 && !swipe.only_up());
        assert!(!s.leaves_for_a_swipe((80.0, 5.0)), "once");
        let mut s = state(true);
        assert!(s.leaves_for_a_swipe((4.0, -40.0)) && s.swipe.as_ref().unwrap().only_up(), "up: a word, or a repeat when it rests");
        let up = s.swipe.as_mut().unwrap();
        assert!(up.moved_on() && !up.moved_on());
        up.drag((5.0, -44.0));
        assert!(!up.moved_on(), "a trembling finger rests");
        up.drag((40.0, -44.0));
        assert!(up.moved_on() && up.only_up());
        up.drag((60.0, -44.0));
        assert!(!up.only_up(), "on to the next letter");
        let mut s = state(false);
        assert!(!s.leaves_for_a_swipe((40.0, 5.0)) && s.waits.is_some(), "swiping is off");
    }

    #[test]
    fn a_rolling_thumb_on_the_space_bar_does_not_slide() {
        let mut s = SpaceSlide { button: ButtonPosition { view: "base".into(), row: 3, position_in_row: 2 }, x: 100.0, sliding: false };
        assert_eq!(s.drag(100.0 + SLIDE_STARTS - 1.0), 0);
        assert_eq!(s.drag(90.0), 0);
        assert!(!s.sliding);
        assert_eq!(s.drag(100.0 - SLIDE_STARTS), -1);
        assert_eq!(s.drag(100.0 - SLIDE_STARTS - 2.0 * SLIDE_STEP), -2);
        assert_eq!(s.drag(100.0 - SLIDE_STARTS + 1.0), 2, "and back, wherever the finger is");
    }

    #[test]
    fn a_rolling_finger_stays_on_its_key() {
        let key = |n: &str| Button { size: Size { width: 36.0, height: 52.0 }, ..make_button(n.into()) };
        let view = View::new(vec![(0.0, Row::new(vec![(0.0, key("i")), (40.0, key("o")), (80.0, key("p"))]))]);
        let layout = Layout { state: LayoutState { current_view: "base".into(), view_latched: LatchedState::Not, swipe: None, space: None, waits: None, erase: None, active_buttons: ActiveButtons(HashMap::new()) }, shape: LayoutData {
            keymaps: Vec::new(),
            kind: ArrangementKind::Base,
            margins: Margins { top: 0.0, left: 0.0, right: 0.0, bottom: 0.0 },
            views: hashmap! { "base".into() => (c::Point { x: 0.0, y: 0.0 }, view) },
            purpose: ContentPurpose::Normal,
        } };
        let i = ButtonPosition { view: "base".into(), row: 0, position_in_row: 0 };
        for (x, y, near) in [(18.0, 26.0, true), (44.0, 26.0, true), (74.0, 26.0, true), (18.0, 90.0, true), (90.0, 26.0, false), (18.0, 120.0, false)] {
            assert_eq!(layout.is_near_button(&i, &c::Point { x, y }), near, "{} {}", x, y);
        }
        assert!(!layout.is_near_button(&ButtonPosition { view: "upper".into(), ..i }, &c::Point { x: 18.0, y: 26.0 }), "another view");
    }

    #[test]
    fn check_bottom_margin() {
        // TODO: This should work correctly independent from the current settings on the system.
        let gsettings = Settings::new("sm.puri.Squeekboard");
        let stretch_layout_to_fit_panel = gsettings.boolean("layout-shape-changes-to-fit-panel");
        // Just one button
        let view = View::new(vec![
            (
                0.0,
                Row::new(vec![(
                    0.0,
                    Button {
                        size: Size { width: 1.0, height: 1.0 },
                        ..make_button("foo".into())
                    },
                )]),
            ),
        ]);
        let layout = LayoutData {
            keymaps: Vec::new(),
            kind: ArrangementKind::Base,
            // Lots of bottom margin
            margins: Margins {
                top: 0.0,
                left: 0.0,
                right: 0.0,
                bottom: 1.0,
            },
            views: hashmap! {
                String::new() => (c::Point { x: 0.0, y: 0.0 }, view),
            },
            purpose: ContentPurpose::Normal,
        };
        assert_eq!(
            layout.calculate_inner_size(),
            Size { width: 1.0, height: 1.0 }
        );
        assert_eq!(
            layout.calculate_size(),
            Size { width: 1.0, height: 2.0 }
        );
        // Do not change these values randomly,
        // because these are comparable due to incidentally precise float-representation.
        let transformation = layout.calculate_transformation(
            Size { width: 2.0, height: 2.0 } // Panel with a size of 2x2 pixels.
        );
        let scale_x_comparison = if stretch_layout_to_fit_panel == true { 2.0 } else { 1.0 };
        let origin_x_comparison = if stretch_layout_to_fit_panel == true { 0.0 } else { 0.5 };
        assert_eq!(transformation.scale_x, scale_x_comparison, "transformation.scale_x changed.");
        assert_eq!(transformation.scale_y, 1.0, "transformation.scale_y changed.");
        assert_eq!(transformation.origin_x, origin_x_comparison, "transformation.origin_x changed.");
        assert_eq!(transformation.origin_y, 0.0, "transformation.origin_y changed.");
    }

    #[test]
    fn one_hand_keeps_the_keys_on_its_side() {
        assert_eq!(one_side("off", 1000.0), (0.0, 1000.0));
        assert_eq!(one_side("", 1000.0), (0.0, 1000.0));
        let (at, wide) = one_side("right", 1000.0);
        assert!((at + wide - 1000.0).abs() < 0.001 && wide < 900.0);
        assert_eq!(one_side("left", 1000.0).0, 0.0);
    }

    #[test]
    fn check_stretching() {
        // TODO: This should work correctly independent from the current settings on the system.
        let gsettings = Settings::new("sm.puri.Squeekboard");
        let stretch_layout_to_fit_panel = gsettings.boolean("layout-shape-changes-to-fit-panel");
        // Just one button
        let view = View::new(vec![
            (
                0.0,
                Row::new(vec![(
                    0.0,
                    Button {
                        size: Size { width: 1.0, height: 1.0 },
                        ..make_button("foo".into())
                    },
                )]),
            ),
        ]);
        let layout = LayoutData {
            keymaps: Vec::new(),
            kind: ArrangementKind::Base,
            margins: Margins {
                top: 0.0,
                left: 0.0,
                right: 0.0,
                bottom: 0.0,
            },
            views: hashmap! {
                String::new() => (c::Point { x: 0.0, y: 0.0 }, view),
            },
            purpose: ContentPurpose::Normal,
        };
        // Test that layouts will keep their defined proportions,
        // if those fit the panel precisely.
        let transformation = layout.calculate_transformation(
            Size { width: 100.0, height: 100.0 }
        );
        assert_eq!(transformation.scale_x, 100.0,
            "Layout-width changed when it was supposed to not change.");
        assert_eq!(transformation.scale_y, 100.0,
            "Layout-height changed when it was supposed to not change.");
        // Test that layouts will keep their defined proportions when their size decreases,
        // if layout-stretching is off.
        if stretch_layout_to_fit_panel == false {
            let transformation = layout.calculate_transformation(
                Size { width: 95.0, height: 100.0 }
            );
            assert_eq!(transformation.scale_x, 95.0,
                "Layout-width did not decrease by the expected amount.");
            assert_eq!(transformation.scale_y, 95.0,
                "Layout-height did not decrease by the expected amount.");
        }
        // Test that layouts adjust to the panel-size, if layout-stretching is on.
        if stretch_layout_to_fit_panel == true {
            let transformation = layout.calculate_transformation(
                Size { width: 500.0, height: 100.0 }
            );
            assert_eq!(transformation.scale_x, 500.0,
                "Layout-width did not increase by the expected amount.");
            assert_eq!(transformation.scale_y, 100.0,
                "Layout-height changed when it was supposed to not change.");
            let transformation = layout.calculate_transformation(
                Size { width: 100.0, height: 204.0 }
            );
            assert_eq!(transformation.scale_x, 100.0,
                "Layout-width changed when it was supposed to not change.");
            assert_eq!(transformation.scale_y, 204.0,
                "Layout-height did not increase by the expected amount.");
            // Test that layouts will keep their defined proportions,
            // if those cannot reach the borders of the screen without stretching by more than the limit.
            let transformation = layout.calculate_transformation(
                Size { width: 501.0, height: 100.0 }
            );
            assert_eq!(transformation.scale_x, 100.0,
                "Layout-width changed when it was supposed to not change.");
            assert_eq!(transformation.scale_y, 100.0,
                "Layout-height changed when it was supposed to not change.");
            let transformation = layout.calculate_transformation(
                Size { width: 100.0, height: 205.0 }
            );
            assert_eq!(transformation.scale_x, 100.0,
                "Layout-width changed when it was supposed to not change.");
            assert_eq!(transformation.scale_y, 100.0,
                "Layout-height changed when it was supposed to not change.");
        }
    }
}
