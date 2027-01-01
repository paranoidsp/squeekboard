/*! The owner's say over the suggestions: words never to offer again, and short
 * forms ("omw" for "On my way").
 *
 * Two plain files in the keyboard's data folder, for the owner's eyes only.
 * Settings edits them, so they are read again when a text field gets the focus.
 * Nothing in them is learned, and "Forget what was learned" leaves them alone.
 */

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

use super::engine::is_word_char;

/// Limits (Settings has the same ones)
const MAX_SHORT: usize = 24;
const MAX_TEXT: usize = 500;
const MAX_FILE: u64 = 1 << 18;

#[derive(Default)]
pub struct Own {
    hidden: HashSet<String>,
    short: HashMap<String, String>,
    hidden_path: Option<PathBuf>,
    short_path: Option<PathBuf>,
    /// The files as they were when read
    stamps: [Stamp; 2],
}

type Stamp = Option<(u64, u64, i64, i64)>;

fn stamp(p: &Option<PathBuf>) -> Stamp {
    let m = fs::metadata(p.as_ref()?).ok()?;
    Some((m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

fn read(p: &Option<PathBuf>) -> String {
    let mut t = Vec::new();
    if let Some(f) = p.as_ref().and_then(|p| fs::File::open(p).ok()) { let _ = f.take(MAX_FILE).read_to_end(&mut t); }
    String::from_utf8_lossy(&t).into_owned()
}

/// What a short form may be: letters, digits, apostrophes
fn is_short(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= MAX_SHORT && s.chars().all(|c| is_word_char(c) || c.is_numeric()) && !s.starts_with('\'')
}

impl Own {
    pub fn load(hidden: Option<PathBuf>, short: Option<PathBuf>) -> Own {
        let mut o = Own { hidden_path: hidden, short_path: short, ..Own::default() };
        o.read_again();
        o
    }

    fn read_again(&mut self) {
        self.stamps = [stamp(&self.hidden_path), stamp(&self.short_path)];
        self.hidden = read(&self.hidden_path).lines().map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()).collect();
        self.short = read(&self.short_path).lines().filter_map(|l| l.split_once('\t'))
            // (a line break would send a message or run a command)
            .filter(|(s, t)| is_short(s) && !t.trim().is_empty() && t.len() <= MAX_TEXT && !t.chars().any(char::is_control))
            .map(|(s, t)| (s.to_lowercase(), t.trim().to_string())).collect();
    }

    /// True if Settings changed something
    pub fn refresh(&mut self) -> bool {
        if self.stamps == [stamp(&self.hidden_path), stamp(&self.short_path)] { return false; }
        self.read_again();
        true
    }

    /// Any word of `text` is never to be offered
    pub fn hides(&self, text: &str) -> bool {
        !self.hidden.is_empty() && (self.hidden.contains(&text.to_lowercase()) || text.split(' ').any(|w| self.hidden.contains(&w.to_lowercase())))
    }

    /// How many hidden words begin like this
    pub fn hidden_like(&self, prefix: &str) -> usize { self.hidden.iter().filter(|w| w.starts_with(prefix)).count() }

    pub fn hide(&mut self, word: &str) {
        if !self.hidden.insert(word.to_lowercase()) { return; }
        if let Some(p) = &self.hidden_path {
            if let Some(dir) = p.parent() { let _ = fs::create_dir_all(dir); }
            let done = fs::OpenOptions::new().create(true).append(true).mode(0o600).open(p).and_then(|mut f| f.write_all(format!("{}\n", word).as_bytes()));
            if done.is_err() { eprintln!("squeekboard: cannot write the list of hidden words"); }
        }
        self.stamps[0] = stamp(&self.hidden_path);
    }

    /// The short form at the end of `token`, and what it stands for. All of the
    /// token, but for a bracket or quote before it: not a part of an address.
    pub fn expand(&self, token: &str) -> Option<(String, String)> {
        if self.short.is_empty() { return None; }
        let typed = token.trim_start_matches(['"', '\'', '(', '[', '{', '\u{201c}', '\u{2018}']);
        let text = self.short.get(&typed.to_lowercase())?;
        if text == typed { return None; }
        // a capital at a sentence start goes on to a sentence, not to an address
        let first = text.split(' ').next().unwrap_or("");
        let up = typed.chars().next().map(char::is_uppercase).unwrap_or(false) && first.chars().all(|c| is_word_char(c) || ",.!?".contains(c)) && !first.trim_end_matches(['.', ',', '!', '?']).contains('.');
        let mut c = text.chars();
        let text = match c.next() { Some(f) if up => f.to_uppercase().chain(c).collect(), _ => text.clone() };
        if text == typed { None } else { Some((typed.to_string(), text)) }
    }

    #[cfg(test)]
    pub fn of(hidden: &[&str], short: &[(&str, &str)]) -> Own {
        Own { hidden: hidden.iter().map(|w| w.to_string()).collect(), short: short.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(), ..Own::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_forms() {
        let o = Own::of(&[], &[("omw", "on my way"), ("mail", "me@example.org"), ("u", "you"), ("gr8", "great")]);
        let e = |t| o.expand(t).map(|x| x.1);
        assert_eq!(e("omw").as_deref(), Some("on my way"));
        assert_eq!(e("Omw").as_deref(), Some("On my way"));
        assert_eq!(e("Mail").as_deref(), Some("me@example.org"), "an address has no capital");
        assert_eq!(o.expand("(gr8"), Some(("gr8".into(), "great".into())));
        assert_eq!(e("x/omw"), None);
        assert_eq!(e("omw."), None);
        assert_eq!(e("omwx"), None);
    }

    #[test]
    fn files() {
        let d = std::env::temp_dir().join(format!("squeek-own-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let (h, s) = (d.join("h"), d.join("s"));
        fs::write(&s, "omw\ton my way\nbad one\tx\nz\ta\u{7}b\nq\t \nno tab\n").unwrap();
        let mut o = Own::load(Some(h.clone()), Some(s.clone()));
        assert_eq!(o.short.len(), 1);
        assert!(!o.refresh());
        o.hide("Weird"); o.hide("weird");
        assert!(!o.refresh(), "our own change is no news");
        assert_eq!(fs::read_to_string(&h).unwrap(), "Weird\n");
        assert_eq!(fs::metadata(&h).unwrap().mode() & 0o777, 0o600);
        assert!(o.hides("WEIRD") && o.hides("so weird") && !o.hides("weirdo"));
        fs::remove_file(&h).unwrap();
        assert!(o.refresh() && !o.hides("weird"));
        fs::remove_dir_all(&d).unwrap();
    }
}
