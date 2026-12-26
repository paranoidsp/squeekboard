/*! Drawing the UI */

use cairo;

use crate::action::{ Action, Modifier };
use crate::keyboard;
use crate::layout::{ Button, ButtonPosition, Label, LatchedState, Layout };
use crate::layout::Size;
use crate::layout::c::{ Bounds, EekGtkKeyboard, Point };
use crate::submission::c::Submission as CSubmission;

use glib::object::ObjectExt;
use glib::translate::FromGlibPtrNone;
use gtk::prelude::WidgetExt;

use std::collections::HashSet;
use std::ffi::CStr;
use std::ptr;

mod c {
    use super::*;

    use cairo_sys;
    use std::os::raw::{ c_char, c_void };
    
    // This is constructed only in C, no need for warnings
    #[allow(dead_code)]
    #[repr(transparent)]
    #[derive(Clone, Copy)]
    pub struct EekRenderer(*const c_void);

    // This is constructed only in C, no need for warnings
    /// Just don't clone this for no reason.
    #[allow(dead_code)]
    #[repr(transparent)]
    #[derive(Clone, Copy)]
    pub struct GtkStyleContext(*const c_void);


    extern "C" {
        #[allow(improper_ctypes)]
        pub fn eek_renderer_get_scale_factor(
            renderer: EekRenderer,
        ) -> u32;

        #[allow(improper_ctypes)]
        pub fn eek_render_button_in_context(
            scale_factor: u32,
            cr: *mut cairo_sys::cairo_t,
            ctx: GtkStyleContext,
            bounds: Bounds,
            icon_name: *const c_char,
            label: *const c_char,
        );

        #[allow(improper_ctypes)]
        pub fn eek_render_hint_in_context(
            cr: *mut cairo_sys::cairo_t,
            ctx: GtkStyleContext,
            bounds: Bounds,
            hint: *const c_char,
        );
        pub fn eek_render_line_in_context(
            cr: *mut cairo_sys::cairo_t,
            ctx: GtkStyleContext,
            bounds: Bounds);

        #[allow(improper_ctypes)]
        pub fn eek_get_style_context_for_button(
            renderer: EekRenderer,
            name: *const c_char,
            outline_name: *const c_char,
            locked_class: *const c_char,
            pressed: u64,
        ) -> GtkStyleContext;

        #[allow(improper_ctypes)]
        pub fn eek_put_style_context_for_button(
            ctx: GtkStyleContext,
            outline_name: *const c_char,
            locked_class: *const c_char,
        );
    }

    /// Draws all buttons that are not in the base state
    #[no_mangle]
    pub extern "C"
    fn squeek_layout_draw_all_changed(
        layout: *mut Layout,
        renderer: EekRenderer,
        cr: *mut cairo_sys::cairo_t,
        submission: CSubmission,
    ) {
        let layout = unsafe { &mut *layout };
        let submission = submission.clone_ref();
        let submission = submission.borrow();
        let cr = unsafe { cairo::Context::from_raw_none(cr) };
        let active_modifiers = submission.get_active_modifiers();
        let locked = |a: &Action| matches!(a, Action::ApplyModifier(m) if submission.is_modifier_locked(*m));
        let hides_presses = submission.hides_presses();

        layout.foreach_visible_button(|offset, button, (row, position_in_row)| {
            // TODO: this iterator copies string indices way too much.
            // For efficiency, it would be better to draw pressed buttons from the list first,
            // and then iterate the rest without having to look up their indices.
            let state = layout.state.active_buttons.get(&ButtonPosition {
                view: layout.state.current_view.clone(),
                row,
                position_in_row,
            });

            let locked_style = LockedStyle::from_action(
                &button.action,
                &active_modifiers,
                layout.get_view_latched(),
                &layout.state.current_view,
            );
            let locked = if locked(&button.action) { LockedStyle::Locked } else { locked_style };
            let pressed = if hides_presses { keyboard::PressType::Released } else { state.pressed };
            if pressed == keyboard::PressType::Pressed
                || locked != LockedStyle::Free
            {
                render_button_at_position(
                    renderer, &cr,
                    offset,
                    button,
                    pressed, locked, true,
                );
            }
        })
    }
    
    /// Draws the pressed letters large above their keys. `top`: how far up
    /// there is room, in the layout's measure
    #[no_mangle]
    pub extern "C"
    fn squeek_layout_draw_popup(
        layout: *mut Layout,
        renderer: EekRenderer,
        cr: *mut cairo_sys::cairo_t,
        submission: CSubmission,
        top: f64,
    ) {
        let layout = unsafe { &*layout };
        // (called from GTK's drawing, never from inside a key's handling)
        if layout.state.active_buttons.iter_pressed().next().is_none() || layout.is_swiping() { return; }
        let submission = submission.clone_ref();
        let submission = submission.borrow();
        if submission.choices().is_none() && !wanted("key-popups", false) { return; }
        if submission.is_secret_field() { return; }
        let cr = unsafe { cairo::Context::from_raw_none(cr) };
        let width = layout.shape.calculate_size().width;
        layout.foreach_visible_button(|offset, button, (row, position_in_row)| {
            let at = ButtonPosition { view: layout.state.current_view.clone(), row, position_in_row };
            if layout.state.active_buttons.get(&at).pressed != keyboard::PressType::Pressed { return; }
            let label = match (&button.action, &button.label) {
                (_, Label::Text(l)) if submission.choices().is_some() => l.clone(),
                (Action::Submit { text: Some(t), .. }, Label::Text(l)) if has_popup(t.to_str().unwrap_or("")) => l.clone(),
                _ => return,
            };
            if let Some((options, chosen)) = submission.choices() {
                let cell = choice_cell(button.size.width, options, width);
                let (left, turned) = choices_place(offset.x, cell, options.len(), width);
                let size = Size { width: cell, height: button.size.height * 1.1 };
                let y = (offset.y - size.height).max(top);
                // one ground for the whole row: no key shows between the choices
                let ground = Button { size: Size { width: size.width * options.len() as f64, height: size.height }, label: Label::Text(Default::default()), outline_name: std::ffi::CString::new("popup").unwrap(), ..button.clone() };
                render_button_at_position(renderer, &cr, Point { x: left, y }, &ground, keyboard::PressType::Released, LockedStyle::Free, false);
                for (i, option) in options.iter().enumerate() {
                    let cell = if turned { options.len() - 1 - i } else { i };
                    let label = match std::ffi::CString::new(option.as_str()) { Ok(l) => l, Err(_) => continue };
                    let b = Button { size: size.clone(), label: Label::Text(label), outline_name: std::ffi::CString::new("popup").unwrap(), ..button.clone() };
                    render_button_at_position(renderer, &cr, Point { x: left + cell as f64 * size.width, y }, &b, if i == chosen { keyboard::PressType::Pressed } else { keyboard::PressType::Released }, LockedStyle::Free, false);
                }
                return;
            }
            let (at, size) = popup_place(offset, &button.size, width, top);
            let popup = Button { size, label: Label::Text(label), outline_name: std::ffi::CString::new("popup").unwrap(), ..button.clone() };
            render_button_at_position(renderer, &cr, at, &popup, keyboard::PressType::Pressed, LockedStyle::Free, false);
        });
    }

    #[no_mangle]
    pub extern "C"
    fn squeek_trail_colour(rgb: *mut [f64; 3]) {
        let theme = std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state/omarchy/current/theme/colors.toml"));
        let accent = theme.and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| accent(&t));
        // (without a theme: GTK's blue)
        unsafe { *rgb = accent.unwrap_or([0.21, 0.52, 0.89]); }
    }

    #[no_mangle]
    pub extern "C"
    fn squeek_draw_layout_base_view(
        layout: *mut Layout,
        renderer: EekRenderer,
        cr: *mut cairo_sys::cairo_t,
    ) {
        let layout = unsafe { &mut *layout };
        let cr = unsafe { cairo::Context::from_raw_none(cr) };
        
        layout.foreach_visible_button(|offset, button, _index| {
            render_button_at_position(
                renderer, &cr,
                offset,
                button,
                keyboard::PressType::Released,
                LockedStyle::Free,
                true,
            );
        })
    }
}

/// The line `accent = "#rrggbb"` of an Omarchy theme
fn accent(colors: &str) -> Option<[f64; 3]> {
    let value = colors.lines().filter_map(|l| l.split_once('=')).find(|(k, _)| k.trim() == "accent")?.1;
    let hex = value.trim().trim_start_matches(['"', '\'']).strip_prefix('#')?.get(..6)?;
    let c = u32::from_str_radix(hex, 16).ok()?;
    Some([16, 8, 0].map(|s| (c >> s & 0xff) as f64 / 255.0))
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum LockedStyle {
    Free,
    Latched,
    Locked,
}

impl LockedStyle {
    fn from_action(
        action: &Action,
        mods: &HashSet<Modifier>,
        latched_view: &LatchedState,
        current_view: &str,
    ) -> LockedStyle {
        let active_mod = match action {
            Action::ApplyModifier(m) => mods.contains(m),
            _ => false,
        };
        
        let active_view = action.is_active(current_view);
        let latched_button = match latched_view {
            LatchedState::Not => false,
            LatchedState::FromView(view) => !action.has_locked_appearance_from(view),
        };
        match (active_mod, active_view, latched_button) {
            // (for the next key; the caller knows of those that are locked)
            (true, _, _) => LockedStyle::Latched,
            (false, true, false) => LockedStyle::Locked,
            (false, true, true) => LockedStyle::Latched,
            _ => LockedStyle::Free,
        }
    }
}

pub(crate) fn wanted(key: &str, without_schema: bool) -> bool {
    thread_local! {
        static SETTINGS: Option<gio::Settings> = gio::SettingsSchemaSource::default()
            .and_then(|s| s.lookup("sm.puri.Squeekboard", true))
            .filter(|s| s.has_key("hold-symbols") && s.has_key("key-popups"))
            .map(|_| gio::Settings::new("sm.puri.Squeekboard"));
    }
    use gio::prelude::SettingsExt;
    SETTINGS.with(|s| s.as_ref().map(|s| s.boolean(key)).unwrap_or(without_schema))
}

fn hints_wanted() -> bool { wanted("hold-symbols", false) }

/// One sign, and one that can be seen
fn has_popup(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().filter(|c| !c.is_control()).count() <= 2
}

/// The choices of a held letter: where their row begins, and whether it runs to
/// the left. The first one is over the key, if there is room.
pub fn choices_place(key: f64, cell: f64, count: usize, width: f64) -> (f64, bool) {
    let row = cell * count as f64;
    if key + row <= width + 0.5 { return (key, false); }
    ((key + cell - row).max(0.0), true)
}

/// How wide a choice is: as its key, or enough for ".com"
pub fn choice_cell(key: f64, options: &[String], width: f64) -> f64 {
    let wide = options.iter().any(|o| o.chars().count() > 2);
    (if wide { key.max(68.0) } else { key }).min(width / options.len().max(1) as f64)
}

/// Which choice is under a finger at `x`
pub fn choice_at(x: f64, key: f64, cell: f64, count: usize, width: f64) -> usize {
    let (left, turned) = choices_place(key, cell, count, width);
    let i = (((x - left) / cell).floor().max(0.0) as usize).min(count - 1);
    if turned { count - 1 - i } else { i }
}

/// Where the letter shows: above its key, a little larger, inside the
/// keyboard's width and below `top`
fn popup_place(key: Point, size: &Size, width: f64, top: f64) -> (Point, Size) {
    let popup = Size { width: size.width * 1.4, height: size.height * 1.1 };
    let x = (key.x + (size.width - popup.width) / 2.0).min(width - popup.width).max(0.0);
    let y = (key.y - popup.height).max(top);
    (Point { x, y }, popup)
}

/// Renders a button at a position (button's own bounds ignored)
fn render_button_at_position(
    renderer: c::EekRenderer,
    cr: &cairo::Context,
    position: Point,
    button: &Button,
    pressed: keyboard::PressType,
    locked: LockedStyle,
    corner: bool,
) {
    cr.save().unwrap();
    cr.translate(position.x, position.y);
    cr.rectangle(
        0.0, 0.0,
        button.size.width, button.size.height
    );
    cr.clip();

    let scale_factor = unsafe {
        c::eek_renderer_get_scale_factor(renderer)
    };
    let bounds = button.get_bounds();
    // the dictation key of the compact keyboard says how far it is
    let mic = if button.name.to_bytes() == crate::compact::MIC { Some(crate::compact::mic()) } else { None };
    let locked = if mic == Some(crate::compact::Mic::Listening) { LockedStyle::Locked } else { locked };
    let mic = mic.and_then(|m| std::ffi::CString::new(m.label()).ok());
    let (label_c, icon_name_c) = match &button.label {
        Label::Text(_) if mic.is_some() => (mic.as_ref().unwrap().as_ptr(), ptr::null()),
        Label::Text(text) => (text.as_ptr(), ptr::null()),
        Label::IconName(name) => {
            let l = unsafe {
                // CStr doesn't allocate anything, so it only points to
                // the 'static str, avoiding a memory leak
                CStr::from_bytes_with_nul_unchecked(b"icon\0")
            };
            (l.as_ptr(), name.as_ptr())
        },
    };

    let hint = match &button.action {
        // (a terminal's extra row: what the first step of a slide gives)
        _ if corner && crate::submission::row_choices(button.name.to_bytes()).is_some() =>
            crate::submission::row_choices(button.name.to_bytes()).and_then(|c| std::ffi::CString::new(c[1]).ok()),
        Action::Submit { text: Some(t), .. } if corner && hints_wanted() => t.to_str().ok()
            // (held, the comma opens a menu)
            .and_then(|t| if t == "," || crate::comma_menu::opens_menu(button.name.to_bytes()) { Some("\u{2699}\u{fe0e}") } else if t == "." { Some("?") } else { crate::submission::symbol_when_held(t) })
            .and_then(|h| std::ffi::CString::new(h).ok()),
        _ => None,
    };

    with_button_context(
        renderer,
        button,
        pressed,
        locked,
        |ctx| unsafe {
            // TODO: split into separate procedures:
            // draw outline, draw label, draw icon.
            c::eek_render_button_in_context(
                scale_factor,
                cairo::Context::to_raw_none(&cr),
                *ctx,
                bounds,
                icon_name_c,
                label_c,
            );
            if let Some(hint) = &hint {
                c::eek_render_hint_in_context(cairo::Context::to_raw_none(&cr), *ctx, button.get_bounds(), hint.as_ptr());
            }
            // Ctrl or Alt that stays on: a line under its name
            if locked == LockedStyle::Locked && matches!(button.action, Action::ApplyModifier(_)) {
                c::eek_render_line_in_context(cairo::Context::to_raw_none(&cr), *ctx, button.get_bounds());
            }
        }
    );

    cr.restore().unwrap();
}

fn with_button_context<R, F: FnOnce(&c::GtkStyleContext) -> R>(
    renderer: c::EekRenderer,
    button: &Button,
    pressed: keyboard::PressType,
    locked: LockedStyle,
    operation: F,
) -> R {
    // (the keys of a terminal's extra row look alike, whatever their width)
    let outline_name_c = if button.outline_name.to_bytes().starts_with(b"term-") { unsafe { CStr::from_bytes_with_nul_unchecked(b"term-key\0").as_ptr() } } else { button.outline_name.as_ptr() };
    let locked_class_c = match locked {
        LockedStyle::Free => ptr::null(),
        LockedStyle::Locked => unsafe {
            CStr::from_bytes_with_nul_unchecked(b"locked\0").as_ptr()
        },
        LockedStyle::Latched => unsafe {
            CStr::from_bytes_with_nul_unchecked(b"latched\0").as_ptr()
        },
    };
    
    let ctx = unsafe {
        c::eek_get_style_context_for_button(
            renderer,
            button.name.as_ptr(),
            outline_name_c,
            locked_class_c,
            pressed as u64,
        )
    };
    
    let r = operation(&ctx);

    unsafe {
        c::eek_put_style_context_for_button(
            ctx,
            outline_name_c,
            locked_class_c,
        )
    };

    r
}

pub fn queue_redraw(keyboard: EekGtkKeyboard) {
    let widget = unsafe { gtk::Widget::from_glib_none(keyboard.0) };
    // the letter above the finger reaches over the strip
    widget.parent().unwrap_or(widget.clone()).queue_draw();
    LAST.with(|l| *l.borrow_mut() = Some(widget.downgrade()));
}

thread_local! {
    static LAST: std::cell::RefCell<Option<glib::object::WeakRef<gtk::Widget>>> = std::cell::RefCell::new(None);
}

/// The keyboard on the screen, when a timer changed what a pressed key shows
pub fn redraw_last() {
    if let Some(w) = LAST.with(|l| l.borrow().as_ref().and_then(|w| w.upgrade())) {
        w.parent().unwrap_or(w).queue_draw();
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn the_accent_of_a_theme() {
        assert_eq!(accent("# x\nforeground = \"#cccccc\"\naccent = \"#ff0080\"  # y\n"), Some([1.0, 0.0, 128.0 / 255.0]));
        assert_eq!(accent("accent='#00ff00'"), Some([0.0, 1.0, 0.0]));
        for bad in ["", "accent = \"blue\"", "accent = \"#12\"", "my_accent = \"#ff0080\""] { assert_eq!(accent(bad), None); }
    }

    #[test]
    fn popup_stays_on_the_keyboard() {
        let key = Size { width: 36.0, height: 52.0 };
        let (at, size) = popup_place(Point { x: 0.0, y: 0.0 }, &key, 360.0, -40.0);
        assert_eq!((at.x, at.y), (0.0, -40.0));
        let (at, _) = popup_place(Point { x: 324.0, y: 104.0 }, &key, 360.0, -40.0);
        assert!((at.x + size.width - 360.0).abs() < 0.01);
        assert!((at.y + size.height - 104.0).abs() < 0.01);
    }

    #[test]
    fn choices_start_over_the_key() {
        for row in 0..3 {
            for column in 0..10 {
                let key = [0.0, 18.0, 54.0][row] + 36.0 * column as f64;
                if key + 36.0 > 360.0 { continue; }
                for count in 2..=5 { assert_eq!(choice_at(key + 18.0, key, 36.0, count, 360.0), 0, "{} {}", key, count); }
            }
        }
        // to the right, and at the right edge to the left; past the end is the last
        assert_eq!(choice_at(18.0 + 40.0, 0.0, 36.0, 4, 360.0), 1);
        assert_eq!(choice_at(342.0 - 40.0, 324.0, 36.0, 4, 360.0), 1);
        assert_eq!(choice_at(900.0, 0.0, 36.0, 4, 360.0), 3);
        assert_eq!(choice_at(-50.0, 324.0, 36.0, 4, 360.0), 3);
    }

    #[test]
    fn popup_only_for_signs() {
        assert!(has_popup("q") && has_popup("é") && has_popup("?"));
        assert!(!has_popup(" ") && !has_popup("") && !has_popup("\n") && !has_popup(".com"));
    }

    #[test]
    fn test_exit_only() {
        assert_eq!(
            LockedStyle::from_action(
                &Action::LockView {
                    lock: "ab".into(), 
                    unlock: "a".into(),
                    latches: true,
                    looks_locked_from: vec!["b".into()],
                },
                &HashSet::new(),
                &LatchedState::FromView("b".into()),
                "ab",
            ),
            LockedStyle::Locked,
        );
    }
}
