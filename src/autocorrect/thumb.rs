/*! Where the owner's thumbs land.
 *
 * Nobody hits a key in its middle: thumbs come down a little low, or to one
 * side, and always the same way. Words that were typed and left standing say
 * which keys were meant, so the average distance from their centres is known,
 * and a tap is judged from there. Kept are 26 averages, no text.
 */

use std::io::Write;
use std::path::PathBuf;

use super::engine::{key_pos, Tap};

/// Per letter: how far from its centre to look for the tap
pub type Lean = [Tap; 26];

/// Older taps fade once a letter has this many
const MEMORY: f32 = 300.0;
/// A letter with fewer taps than this goes mostly by all the others
const TRUST: f32 = 40.0;
/// Never more than this, in key widths and row heights
const MOST: f32 = 0.3;
const SAVE_EVERY: u32 = 400;

#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct Mean { n: f32, x: f32, y: f32 }

#[derive(Default)]
pub struct Thumb {
    letters: [Mean; 26],
    path: Option<PathBuf>,
    unsaved: u32,
}

fn index(c: char) -> Option<usize> { let c = c.to_ascii_lowercase(); if c.is_ascii_lowercase() { Some(c as usize - 'a' as usize) } else { None } }

impl Thumb {
    pub fn load(path: Option<PathBuf>) -> Thumb {
        let mut t = Thumb { path, ..Thumb::default() };
        let text = t.path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        for l in text.lines() {
            let mut it = l.split(' ');
            let i = it.next().and_then(|c| c.chars().next()).and_then(index);
            let v: Vec<f32> = it.filter_map(|v| v.parse().ok()).filter(|v: &f32| v.is_finite()).collect();
            if let (Some(i), [n, x, y]) = (i, v.as_slice()) {
                t.letters[i] = Mean { n: n.clamp(0.0, MEMORY), x: x.clamp(-1.0, 1.0), y: y.clamp(-1.0, 1.0) };
            }
        }
        t
    }

    /// `typed` came out as `meant` and was left standing. `taps`: where each
    /// typed letter was hit, from the centre of its key.
    pub fn note(&mut self, typed: &str, meant: &str, taps: &[Option<Tap>]) {
        let (t, m): (Vec<char>, Vec<char>) = (typed.to_lowercase().chars().collect(), meant.to_lowercase().chars().collect());
        // a letter too many or missing: which tap was for which is a guess
        if t.len() != m.len() || t.len() != taps.len() || t.iter().zip(&m).filter(|(a, b)| a != b).count() > 1 { return; }
        for ((t, m), tap) in t.iter().zip(&m).zip(taps) {
            let (tap, at, to, i) = match (tap, key_pos(*t), key_pos(*m), index(*m)) { (Some(p), Some(a), Some(b), Some(i)) => (p, a, b, i), _ => continue };
            let (x, y) = (tap.0 + at.0 - to.0, tap.1 + at.1 - to.1);
            if x.abs() > 1.0 || y.abs() > 1.0 { continue; }
            let l = &mut self.letters[i];
            l.n = (l.n + 1.0).min(MEMORY);
            l.x += (x - l.x) / l.n;
            l.y += (y - l.y) / l.n;
            self.unsaved += 1;
        }
        if self.unsaved >= SAVE_EVERY { self.save(); }
    }

    pub fn lean(&self) -> Lean {
        let all = self.letters.iter().fold(Mean::default(), |s, l| Mean { n: s.n + l.n, x: s.x + l.n * l.x, y: s.y + l.n * l.y });
        let mean = |sum: f32| sum / (all.n + TRUST);
        std::array::from_fn(|i| {
            let l = &self.letters[i];
            let own = |v: f32, all: f32| ((l.n * v + TRUST * all) / (l.n + TRUST)).clamp(-MOST, MOST);
            (own(l.x, mean(all.x)), own(l.y, mean(all.y)))
        })
    }

    pub fn save(&mut self) {
        if self.unsaved == 0 { return; }
        self.unsaved = 0;
        let path = match &self.path { Some(p) => p, None => return };
        // (how often a letter came is rounded: it is nobody's business)
        let text: String = self.letters.iter().enumerate().filter(|(_, l)| l.n > 0.0)
            .map(|(i, l)| format!("{} {} {:.3} {:.3}\n", (b'a' + i as u8) as char, (l.n / 10.0).ceil() * 10.0, l.x, l.y)).collect();
        if let Some(d) = path.parent() { let _ = std::fs::create_dir_all(d); }
        let new = path.with_extension("new");
        use std::os::unix::fs::OpenOptionsExt;
        // (no sync: losing it costs a few minutes of typing)
        let done = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&new).and_then(|mut f| f.write_all(text.as_bytes()));
        if done.is_ok() { let _ = std::fs::rename(&new, path); } else { let _ = std::fs::remove_file(&new); }
    }

    pub fn forget(&mut self) {
        if let Some(p) = &self.path { let _ = std::fs::remove_file(p); }
        self.letters = Default::default();
        self.unsaved = 0;
    }
}

impl Drop for Thumb { fn drop(&mut self) { self.save(); } }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_which_way_the_thumb_leans() {
        let p = std::env::temp_dir().join(format!("thumb-{}.txt", std::process::id()));
        let mut t = Thumb::load(Some(p.clone()));
        assert_eq!(t.lean(), [(0.0, 0.0); 26]);
        for _ in 0..30 { t.note("the", "the", &[Some((0.1, 0.2)); 3]); }
        let l = t.lean();
        assert!((l[4].0 - 0.1).abs() < 0.04 && (l[4].1 - 0.2).abs() < 0.07, "e: {:?}", l[4]);
        assert!(l[25].0 > 0.03 && l[25].0 < 0.1, "z goes by the others: {:?}", l[25]);
        // hit on R's left edge, meant for E: right of E's centre
        let before = t.letters[4].x;
        t.note("thr", "the", &[Some((0.1, 0.2)), Some((0.1, 0.2)), Some((-0.45, 0.2))]);
        assert!(t.letters[4].x > before && t.letters[17].n == 0.0);
        let n = t.letters[4].n;
        t.note("thhe", "the", &[Some((0.4, 0.4)); 4]);
        assert_eq!(t.letters[4].n, n, "which tap was which is not known");
        t.save();
        let again = Thumb::load(Some(p.clone()));
        assert!((again.lean()[4].0 - t.lean()[4].0).abs() < 0.01);
        t.forget();
        assert!(!p.exists() && t.lean() == [(0.0, 0.0); 26]);
        std::mem::drop(again);
        assert!(!p.exists(), "nothing new, nothing written");
    }

    #[test]
    fn a_broken_file_does_no_harm() {
        let p = std::env::temp_dir().join(format!("thumb-bad-{}.txt", std::process::id()));
        std::fs::write(&p, "e 1e30 NaN inf\n\nq\nr 50 9 -9\n").unwrap();
        let l = Thumb::load(Some(p.clone())).lean();
        assert!(l.iter().all(|v| v.0.abs() <= MOST && v.1.abs() <= MOST), "{:?}", l);
        let _ = std::fs::remove_file(p);
    }
}
