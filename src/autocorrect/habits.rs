/*! What the owner writes: which word after which, and words no list knows.
 *
 * Counts only, in alphabetical order, so the file does not tell what was
 * written when. A word that is in no list stays in memory until it has been
 * typed three times; it may be a typo, or a password in the wrong field.
 * Nothing leaves the phone. Never fed from private fields (submission.rs).
 */

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::PathBuf;

use super::pairs::After;

/// One pair of the owner's weighs as much as this many in the general list
const OWN: u32 = 25;
/// More pairs than this: the rare ones go, the others count half
const MOST_PAIRS: usize = 20000;
const SAVE_EVERY: u32 = 20;
/// An unknown word typed this often is one of the owner's
const OWN_WORD: u32 = 3;

#[derive(Default)]
pub struct Habits {
    pairs: BTreeMap<String, BTreeMap<String, u32>>,
    size: usize,
    unknown: HashMap<String, u32>,
    path: Option<PathBuf>,
    unsaved: u32,
}

impl Habits {
    pub fn load(path: Option<PathBuf>) -> Habits {
        let mut h = Habits::default();
        h.path = path;
        let text = h.path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        for l in text.lines() {
            let mut it = l.split(' ');
            if let (Some(a), Some(b), Some(Ok(n))) = (it.next(), it.next(), it.next().map(str::parse::<u32>)) { h.add(a, b, n); }
        }
        h
    }

    fn add(&mut self, prev: &str, word: &str, n: u32) {
        let c = self.pairs.entry(prev.to_string()).or_default().entry(word.to_string()).or_insert(0);
        if *c == 0 { self.size += 1; }
        *c += n;
    }

    /// The owner wrote `word` after `prev`. True if a word unknown so far has
    /// come often enough to be learned.
    pub fn note(&mut self, prev: Option<&str>, word: &str, known: bool, prev_known: bool) -> bool {
        let lower = word.to_lowercase();
        if !known {
            if word.chars().count() < 3 { return false; }
            if self.unknown.len() > 500 { self.unknown.clear(); }
            let n = self.unknown.entry(lower.clone()).or_insert(0);
            *n += 1;
            if *n < OWN_WORD { return false; }
            self.unknown.remove(&lower);
        }
        if let Some(p) = prev.filter(|_| prev_known) {
            self.add(p, &lower, 1);
            self.unsaved += 1;
            if self.size > MOST_PAIRS { self.thin(); }
            if self.unsaved >= SAVE_EVERY { self.save(); }
        }
        !known
    }

    fn thin(&mut self) {
        for w in self.pairs.values_mut() { w.retain(|_, n| { *n /= 2; *n > 0 }); }
        self.pairs.retain(|_, w| !w.is_empty());
        self.size = self.pairs.values().map(BTreeMap::len).sum();
    }

    /// The general list's words after `prev` together with the owner's own
    pub fn merge(&self, prev: &str, general: Option<After>) -> Option<After> {
        let own = match self.pairs.get(prev) { Some(o) => o, None => return general };
        let mut a = general.unwrap_or_default();
        for (w, n) in own {
            // (once is chance)
            if *n < 2 { continue; }
            if !a.words.contains_key(w) { a.order.push(w.clone()); }
            *a.words.entry(w.clone()).or_insert(0) += n * OWN;
            a.total += n * OWN;
        }
        let words = &a.words;
        a.order.sort_by(|x, y| words[y].cmp(&words[x]));
        Some(a)
    }

    /// Written in one go: a full disk or a crash costs only what is new
    pub fn save(&mut self) {
        if self.unsaved == 0 { return; }
        self.unsaved = 0;
        let path = match &self.path { Some(p) => p, None => return };
        let mut text = String::new();
        for (p, w) in &self.pairs { for (w, n) in w { text.push_str(&format!("{} {} {}\n", p, w, n)); } }
        if let Some(d) = path.parent() { let _ = std::fs::create_dir_all(d); }
        let new = path.with_extension("new");
        use std::os::unix::fs::OpenOptionsExt;
        let done = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&new)
            .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|()| f.sync_all()));
        if done.is_ok() { let _ = std::fs::rename(&new, path); } else { let _ = std::fs::remove_file(&new); }
    }

    /// Everything, on the disk too
    pub fn forget(&mut self) {
        if let Some(p) = &self.path { let _ = std::fs::remove_file(p); }
        // (not `*self = ..`: dropping the old one would save it again)
        self.pairs.clear();
        self.unknown.clear();
        self.size = 0;
        self.unsaved = 0;
    }
}

impl Drop for Habits { fn drop(&mut self) { self.save(); } }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_after_a_while_and_forgets() {
        let p = std::env::temp_dir().join(format!("habits-{}.txt", std::process::id()));
        let mut h = Habits::load(Some(p.clone()));
        assert!(h.merge("on", None).is_none());
        h.note(Some("on"), "Keyboard", true, true);
        assert!(h.merge("on", None).unwrap().order.is_empty(), "once is chance");
        h.note(Some("on"), "keyboard", true, true);
        assert_eq!(h.merge("on", None).unwrap().order, ["keyboard"]);
        // an unknown word: nothing on the disk before the third time
        assert!(!h.note(Some("on"), "hunter", false, true) && !h.note(Some("on"), "hunter", false, true));
        h.save();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "on keyboard 2\n");
        assert!(h.note(Some("on"), "hunter", false, true));
        h.save();
        let h2 = Habits::load(Some(p.clone()));
        assert_eq!((h2.size, h2.pairs["on"]["hunter"]), (2, 1));
        h.forget();
        assert!(!p.exists() && h.merge("on", None).is_none());
    }
}
