/*! Minimal hunspell binding (libhunspell-1.7), no crate needed.
 *
 * Linked by meson (dependency 'hunspell') for the program
 * and by the #[link] attribute for cargo tests.
 */

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::Path;

#[link(name = "hunspell-1.7")]
extern "C" {
    fn Hunspell_create(affpath: *const c_char, dpath: *const c_char) -> *mut c_void;
    fn Hunspell_destroy(h: *mut c_void);
    fn Hunspell_spell(h: *mut c_void, word: *const c_char) -> c_int;
    fn Hunspell_suggest(h: *mut c_void, slst: *mut *mut *mut c_char, word: *const c_char) -> c_int;
    fn Hunspell_free_list(h: *mut c_void, slst: *mut *mut *mut c_char, n: c_int);
    fn Hunspell_get_dic_encoding(h: *mut c_void) -> *const c_char;
}

pub struct Hunspell {
    handle: *mut c_void,
}

/// Directories searched for <lang>.aff/.dic
const DIC_DIRS: &[&str] = &["/usr/share/hunspell", "/usr/share/myspell/dicts", "/usr/share/myspell"];

impl Hunspell {
    pub fn open(base: &Path) -> Option<Hunspell> {
        let aff = base.with_extension("aff");
        let dic = base.with_extension("dic");
        if !aff.exists() || !dic.exists() {
            return None;
        }
        let aff = CString::new(aff.to_str()?).ok()?;
        let dic = CString::new(dic.to_str()?).ok()?;
        let handle = unsafe { Hunspell_create(aff.as_ptr(), dic.as_ptr()) };
        if handle.is_null() {
            return None;
        }
        let h = Hunspell { handle };
        // We pass UTF-8. en_US is UTF-8 or ASCII-compatible; refuse others.
        let enc = unsafe { CStr::from_ptr(Hunspell_get_dic_encoding(h.handle)) };
        let enc = enc.to_string_lossy().to_uppercase();
        if !(enc == "UTF-8" || enc == "ISO8859-1" || enc == "ISO-8859-1") {
            return None;
        }
        Some(h)
    }

    /// Finds a dictionary for a language like "en_US".
    pub fn find(lang: &str) -> Option<Hunspell> {
        let dirs: Vec<String> = match std::env::var("SQUEEKBOARD_HUNSPELL_DIR") {
            Ok(d) => vec![d],
            Err(_) => DIC_DIRS.iter().map(|s| s.to_string()).collect(),
        };
        dirs.iter()
            .filter_map(|d| Hunspell::open(&Path::new(d).join(lang)))
            .next()
    }

    pub fn spell(&self, word: &str) -> bool {
        match CString::new(word) {
            Ok(w) => unsafe { Hunspell_spell(self.handle, w.as_ptr()) != 0 },
            Err(_) => false,
        }
    }

    pub fn suggest(&self, word: &str) -> Vec<String> {
        let w = match CString::new(word) {
            Ok(w) => w,
            Err(_) => return Vec::new(),
        };
        let mut list: *mut *mut c_char = std::ptr::null_mut();
        let n = unsafe { Hunspell_suggest(self.handle, &mut list, w.as_ptr()) };
        let mut out = Vec::new();
        if n > 0 && !list.is_null() {
            for i in 0..n as isize {
                let s = unsafe { CStr::from_ptr(*list.offset(i)) };
                out.push(s.to_string_lossy().into_owned());
            }
            unsafe { Hunspell_free_list(self.handle, &mut list, n) };
        }
        out
    }
}

impl Drop for Hunspell {
    fn drop(&mut self) {
        unsafe { Hunspell_destroy(self.handle) }
    }
}
