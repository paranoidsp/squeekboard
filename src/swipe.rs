/*! Swipe typing: from the finger's path over the letter keys to words.
 *
 * Pure code: no GTK, no Wayland, testable on the host. Design and numbers:
 * mobile-os docs/decisions/2026-12-22-swipe-typing.md.
 *
 * Written from the published method (SHARK2, Kristensson & Zhai 2004): the
 * path is compared with each word's ideal path, the straight lines through
 * its key centres, by place and by shape, plus how near the path passes each
 * letter in order, plus how common the word is. No code or data of another
 * keyboard is used; the word list is the one autocorrect already has.
 */

use crate::autocorrect::pairs::After;

/// Points per resampled path
const N: usize = 32;
/// Words longer than this are not swiped
const MAX_LETTERS: usize = 24;

pub type Point = (f32, f32);

fn dist(a: Point, b: Point) -> f32 { ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt() }

pub fn length(path: &[Point]) -> f32 { path.windows(2).map(|w| dist(w[0], w[1])).sum() }

/// `N` points at equal distances along the path
fn resample(path: &[Point]) -> [Point; N] {
    let mut out = [path[0]; N];
    let step = length(path) / (N - 1) as f32;
    if step <= f32::EPSILON { return out; }
    let (mut i, mut walked) = (1, 0.0f32);
    for seg in path.windows(2) {
        let l = dist(seg[0], seg[1]);
        while i < N - 1 && walked + l >= step * i as f32 {
            let t = (step * i as f32 - walked) / l;
            out[i] = (seg[0].0 + (seg[1].0 - seg[0].0) * t, seg[0].1 + (seg[1].1 - seg[0].1) * t);
            i += 1;
        }
        walked += l;
    }
    for p in out.iter_mut().skip(i) { *p = path[path.len() - 1]; }
    out
}

/// The path without its place and size: centred, longer side 1
fn shape(p: &[Point; N]) -> [Point; N] {
    let (mut x0, mut x1, mut y0, mut y1) = (f32::MAX, f32::MIN, f32::MAX, f32::MIN);
    let (mut sx, mut sy) = (0.0, 0.0);
    for q in p { x0 = x0.min(q.0); x1 = x1.max(q.0); y0 = y0.min(q.1); y1 = y1.max(q.1); sx += q.0; sy += q.1; }
    let (cx, cy, s) = (sx / N as f32, sy / N as f32, (x1 - x0).max(y1 - y0).max(1.0));
    let mut out = *p;
    for q in out.iter_mut() { *q = ((q.0 - cx) / s, (q.1 - cy) / s); }
    out
}

fn mean_dist(a: &[Point; N], b: &[Point; N]) -> f32 { a.iter().zip(b).map(|(p, q)| dist(*p, *q)).sum::<f32>() / N as f32 }

/// The letter keys of the layout on screen, in units of one key's width
#[derive(Clone, Debug)]
pub struct Keys {
    centres: [Option<Point>; 26],
    unit: f32,
}

impl Keys {
    /// From (letter, centre) in any unit. None if the view is not a full
    /// a-z letters view (numbers, another script).
    pub fn new(letters: impl IntoIterator<Item = (char, f32, f32)>) -> Option<Keys> {
        let mut c = [None; 26];
        for (ch, x, y) in letters {
            if ch.is_ascii_lowercase() { c[ch as usize - 'a' as usize] = Some((x, y)); }
        }
        if c.iter().any(Option::is_none) { return None; }
        let at = |i: usize| c[i].unwrap();
        // the closest pair of keys is one key apart
        let mut unit = f32::MAX;
        for i in 0..26 { for j in 0..i { unit = unit.min(dist(at(i), at(j))); } }
        if unit <= 0.0 { return None; }
        for p in c.iter_mut().flatten() { *p = (p.0 / unit, p.1 / unit); }
        Some(Keys { centres: c, unit })
    }

    pub fn unit(&self) -> f32 { self.unit }
    #[inline]
    fn at(&self, l: u8) -> Point { self.centres[l as usize].unwrap() }
}

/// a-z without apostrophes and doubled letters ("hello" -> h e l o)
fn letters(word: &str) -> Option<Vec<u8>> {
    let mut v: Vec<u8> = Vec::new();
    for c in word.chars() {
        let c = c.to_ascii_lowercase();
        if c == '\'' { continue; }
        if !c.is_ascii_lowercase() { return None; }
        let l = c as u8 - b'a';
        if v.last() != Some(&l) { v.push(l); }
    }
    if v.is_empty() || v.len() > MAX_LETTERS { None } else { Some(v) }
}

struct Word { display: String, path: Vec<u8>, ln_freq: f32 }

/// How much each measure counts, in natural-log units per squared key width
#[derive(Clone, Debug)]
pub struct Weights { pub place: f32, pub shape: f32, pub pass: f32, pub len: f32, pub freq: f32, pub ends: f32,
    /// The word before (After::gain)
    pub context: f32 }

impl Default for Weights {
    fn default() -> Weights { Weights { place: 1.73, shape: 27.6, pass: 4.2, len: 10.5, freq: 0.6, ends: 1.0, context: 0.45 } }
}

impl Weights {
    pub const COUNT: usize = 7;
    /// For setting them by measurement
    pub fn nth(&mut self, i: usize) -> &mut f32 {
        [&mut self.place, &mut self.shape, &mut self.pass, &mut self.len, &mut self.freq, &mut self.ends, &mut self.context].into_iter().nth(i).unwrap()
    }
}

/// How far from the first and last letter's centre the finger may start and end
const END_REACH: f32 = 1.7;

pub struct Swiper {
    words: Vec<Word>,
    /// All counts together
    sum: f32,
    /// word indices by first and last letter
    by_ends: Vec<Vec<u32>>,
    pub weights: Weights,
}

impl Swiper {
    /// Words with their counts, as in data/words/en.txt
    pub fn new<'a>(list: impl IntoIterator<Item = (&'a str, u32)>) -> Swiper {
        let mut words = Vec::new();
        let mut by_ends = vec![Vec::new(); 26 * 26];
        for (w, f) in list {
            let path = match letters(w) { Some(p) if p.len() > 1 => p, _ => continue };
            by_ends[path[0] as usize * 26 + path[path.len() - 1] as usize].push(words.len() as u32);
            words.push(Word { display: w.to_string(), path, ln_freq: (f.max(1) as f32).ln() });
        }
        let sum = words.iter().map(|w| w.ln_freq.exp()).sum::<f32>().max(1.0);
        Swiper { words, sum, by_ends, weights: Weights::default() }
    }

    pub fn parse(text: &str) -> Swiper {
        Swiper::new(text.lines().filter(|l| !l.starts_with('#')).filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?, it.next().and_then(|f| f.parse().ok()).unwrap_or(1)))
        }))
    }

    pub fn len(&self) -> usize { self.words.len() }

    /// place, shape and pass of a word, squared (in key widths): for tuning
    pub fn measures(&self, keys: &Keys, path: &[Point], c: &[Point]) -> [f32; 3] {
        let p: Vec<Point> = path.iter().map(|q| (q.0 / keys.unit, q.1 / keys.unit)).collect();
        let place = resample(&p); let ideal = resample(c);
        [mean_dist(&place, &ideal).powi(2), mean_dist(&shape(&place), &shape(&ideal)).powi(2), passes(&place, c)]
    }

    /// The best words for a path (layout units), best first, with scores.
    /// `after`: what tends to follow the word before
    pub fn decode(&self, keys: &Keys, path: &[Point], after: Option<&After>, limit: usize) -> Vec<(&str, f32)> {
        if path.len() < 2 { return Vec::new(); }
        let p: Vec<Point> = path.iter().map(|q| (q.0 / keys.unit, q.1 / keys.unit)).collect();
        let (first, last, plen) = (p[0], p[p.len() - 1], length(&p));
        let place = resample(&p);
        let form = shape(&place);
        let near = |q: Point| -> Vec<(usize, f32)> {
            (0..26).map(|l| (l, dist(q, keys.at(l as u8)))).filter(|(_, d)| *d <= END_REACH).collect()
        };
        let w = &self.weights;
        let mut out: Vec<(u32, f32)> = Vec::new();
        for (a, da) in near(first) {
            for (b, db) in near(last) {
                for &i in &self.by_ends[a * 26 + b] {
                    let word = &self.words[i as usize];
                    let mut c = [(0.0, 0.0); MAX_LETTERS];
                    for (k, l) in word.path.iter().enumerate() { c[k] = keys.at(*l); }
                    let c = &c[..word.path.len()];
                    let wlen = length(c);
                    // an ideal path twice as long, or half as long, is another word
                    if wlen > plen * 1.8 + 1.0 || plen > wlen * 1.8 + 1.5 { continue; }
                    let ideal = resample(c);
                    let d_place = mean_dist(&place, &ideal);
                    if d_place > 1.3 { continue; }
                    let d_shape = mean_dist(&form, &shape(&ideal));
                    let d_pass = passes(&place, c);
                    let d_len = (plen - wlen) / (wlen + 1.0);
                    let s = w.freq * word.ln_freq - w.place * d_place * d_place - w.shape * d_shape * d_shape
                        - w.pass * d_pass - w.len * d_len * d_len - w.ends * (da * da + db * db);
                    out.push((i, s));
                }
            }
        }
        if let Some(a) = after {
            for o in &mut out {
                let word = &self.words[o.0 as usize];
                o.1 += w.context * a.gain(&word.display.to_lowercase(), word.ln_freq.exp() / self.sum).clamp(-3.0, 8.0);
            }
        }
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out.truncate(limit);
        out.into_iter().map(|(i, s)| (self.words[i as usize].display.as_str(), s)).collect()
    }
}

/// Mean squared distance from each letter to the path point given to it,
/// the letters taking points in order
fn passes(p: &[Point; N], c: &[Point]) -> f32 {
    // best[j]: cheapest way to have placed the letters so far with the last at or before point j
    let mut best = [0.0f32; N];
    for (k, l) in c.iter().enumerate() {
        let mut low = f32::MAX;
        let mut next = [0.0f32; N];
        for j in 0..N {
            let before = if k == 0 { 0.0 } else { best[j] };
            let d = dist(p[j], *l);
            low = low.min(before + d * d);
            next[j] = low;
        }
        best = next;
    }
    best[N - 1] / c.len() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Letter key centres of the phones' English layout, in panel pixels
    /// (kbd-bench keymap, OP7/7T, 1080 wide)
    const OMAMOBILE: &[(char, f32, f32)] = &[
        ('q', 63., 2056.), ('w', 168., 2056.), ('e', 273., 2056.), ('r', 378., 2056.), ('t', 483., 2056.),
        ('y', 603., 2056.), ('u', 708., 2056.), ('i', 813., 2056.), ('o', 918., 2056.), ('p', 1023., 2056.),
        ('a', 108., 2146.), ('s', 219., 2146.), ('d', 333., 2146.), ('f', 438., 2146.), ('g', 543., 2146.),
        ('h', 648., 2146.), ('j', 753., 2146.), ('k', 858., 2146.), ('l', 972., 2146.),
        ('z', 228., 2251.), ('x', 333., 2251.), ('c', 438., 2251.), ('v', 543., 2251.), ('b', 648., 2251.),
        ('n', 753., 2251.), ('m', 873., 2251.),
    ];

    fn keys() -> Keys { Keys::new(OMAMOBILE.iter().copied()).unwrap() }

    /// xorshift, so runs repeat
    struct Rng(u64);
    impl Rng {
        fn f(&mut self) -> f32 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; (self.0 >> 40) as f32 / (1u64 << 24) as f32 }
        fn gauss(&mut self) -> f32 { (-2.0 * self.f().max(1e-7).ln()).sqrt() * (std::f32::consts::TAU * self.f()).cos() }
    }

    /// A finger model that is not the decoder's own template: it aims near
    /// each letter (`aim`, in key widths), and its strokes from letter to
    /// letter are minimum-jerk movements that overlap in time (`blend`), so
    /// corners are cut; then a per-swipe offset, sampling at 60 Hz, jitter.
    #[derive(Clone, Copy)]
    struct Finger { aim: f32, offset: f32, blend: f32, jitter: f32 }
    const CAREFUL: Finger = Finger { aim: 0.15, offset: 0.08, blend: 0.15, jitter: 0.01 };
    const NORMAL: Finger = Finger { aim: 0.28, offset: 0.15, blend: 0.35, jitter: 0.02 };
    const SLOPPY: Finger = Finger { aim: 0.42, offset: 0.25, blend: 0.5, jitter: 0.03 };

    fn swipe(word: &str, f: Finger, r: &mut Rng) -> Option<Vec<Point>> {
        let u = keys().unit;
        let l = letters(word)?;
        if l.len() < 2 { return None; }
        let at = |c: u8| { let k = OMAMOBILE.iter().find(|k| k.0 as u8 == c + b'a').unwrap(); (k.1, k.2) };
        let off = (r.gauss() * f.offset * u, r.gauss() * f.offset * u);
        let via: Vec<Point> = l.iter().map(|c| { let p = at(*c); (p.0 + off.0 + r.gauss() * f.aim * u, p.1 + off.1 + r.gauss() * f.aim * u) }).collect();
        // (start, duration) of each stroke, s: Fitts-like
        let mut t0 = 0.0; let mut strokes = Vec::new();
        for w in via.windows(2) {
            let d = 0.07 + 0.055 * (dist(w[0], w[1]) / u + 1.0).log2();
            strokes.push((t0, d, w[1].0 - w[0].0, w[1].1 - w[0].1));
            t0 += d * (1.0 - f.blend);
        }
        let end = strokes.last().map(|s| s.0 + s.1).unwrap();
        let mut path = Vec::new(); let mut t = 0.0;
        while t < end + 1.0 / 60.0 {
            let mut p = via[0];
            for (s, d, dx, dy) in &strokes {
                let q = ((t - s) / d).clamp(0.0, 1.0);
                let m = q * q * q * (10.0 - 15.0 * q + 6.0 * q * q);
                p = (p.0 + dx * m, p.1 + dy * m);
            }
            path.push((p.0 + r.gauss() * f.jitter * u, p.1 + r.gauss() * f.jitter * u));
            t += 1.0 / 60.0;
        }
        Some(path)
    }

    fn list() -> String { std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/data/words/en.txt")).unwrap() }

    /// (first, in the first three, words) for the words given
    fn accuracy(s: &Swiper, words: &[String], f: Finger, seed: u64) -> (usize, usize, usize) {
        let k = keys(); let mut r = Rng(seed); let (mut one, mut three, mut n) = (0, 0, 0);
        for w in words {
            let path = match swipe(w, f, &mut r) { Some(p) => p, None => continue };
            n += 1;
            let got = s.decode(&k, &path, None, 3);
            if got.first().map(|g| g.0.eq_ignore_ascii_case(w)).unwrap_or(false) { one += 1; }
            if got.iter().any(|g| g.0.eq_ignore_ascii_case(w)) { three += 1; }
        }
        (one, three, n)
    }

    /// `n` words drawn as often as the list says they are used, or evenly
    fn draw(text: &str, n: usize, by_use: bool, seed: u64) -> Vec<String> {
        let all: Vec<(&str, f64)> = text.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once(' '))
            .map(|(w, f)| (w, if by_use { f.parse().unwrap() } else { 1.0 })).filter(|(w, _)| letters(w).map(|l| l.len() > 1).unwrap_or(false)).collect();
        let mut sum = 0.0; let cum: Vec<f64> = all.iter().map(|a| { sum += a.1; sum }).collect(); let mut r = Rng(seed);
        (0..n).map(|_| { let x = r.f() as f64 * sum; all[cum.partition_point(|c| *c < x).min(all.len() - 1)].0.to_string() }).collect()
    }

    #[test]
    fn paths() {
        let p = resample(&[(0., 0.), (31., 0.)]);
        assert!((p[5].0 - 5.0).abs() < 0.01 && p[31] == (31., 0.), "{:?}", p);
        assert_eq!(letters("Hello"), Some(vec![7, 4, 11, 14]));
        assert_eq!(letters("don't"), letters("dont"));
        assert_eq!(letters("caf\u{e9}"), None);
        assert!(Keys::new([('a', 0., 0.), ('b', 1., 0.)]).is_none());
    }

    #[test]
    fn clean_swipes_give_their_word() {
        let s = Swiper::parse(&list());
        let k = keys();
        for w in ["hello", "keyboard", "phone", "the", "that", "weather", "don't", "people", "because", "tomorrow"] {
            let c: Vec<Point> = letters(w).unwrap().iter().map(|l| { let p = k.at(*l); (p.0 * k.unit, p.1 * k.unit) }).collect();
            assert_eq!(s.decode(&k, &c, None, 3).first().map(|g| g.0), Some(w));
        }
        assert!(s.decode(&k, &[(0., 0.)], None, 3).is_empty());
    }

    /// The bar, on words and fingers not used for setting the weights
    #[test]
    // (the weights are tuned on real swipes; this finger of ours only guards against breakage)
    fn simulated_swipes() {
        let text = list(); let s = Swiper::parse(&text);
        let words = draw(&text, 2000, true, 77);
        for (f, bar) in [(CAREFUL, 0.93), (NORMAL, 0.82)] {
            let (one, three, n) = accuracy(&s, &words, f, 4242);
            assert!(one as f32 >= bar * n as f32, "first {} / three {} of {}", one, three, n);
        }
    }

    /// cargo test --release --lib swipe::tests::report -- --ignored --nocapture
    #[test]
    #[ignore]
    fn report() {
        let text = list(); let t = std::time::Instant::now(); let s = Swiper::parse(&text);
        eprintln!("{} words loaded in {:?}", s.len(), t.elapsed());
        for (name, by_use) in [("as used", true), ("every word equally", false)] {
            let words = draw(&text, 5000, by_use, 991);
            for (fname, f) in [("careful", CAREFUL), ("normal", NORMAL), ("sloppy", SLOPPY)] {
                let t = std::time::Instant::now();
                let (one, three, n) = accuracy(&s, &words, f, 5150);
                eprintln!("{:20} {:8} first {:.1} %  in three {:.1} %  ({} swipes, {:.2} ms each)", name, fname,
                    100.0 * one as f32 / n as f32, 100.0 * three as f32 / n as f32, n, t.elapsed().as_secs_f32() * 1000.0 / n as f32);
            }
        }
    }

    /// Coordinate search over the weights, on its own seeds
    #[test]
    #[ignore]
    fn tune() {
        let text = list(); let mut s = Swiper::parse(&text);
        let sets: Vec<(Vec<String>, Finger, u64)> = vec![(draw(&text, 1200, true, 11), NORMAL, 21), (draw(&text, 1200, true, 12), SLOPPY, 22), (draw(&text, 1200, false, 13), NORMAL, 23)];
        let run = |s: &Swiper| -> usize { std::thread::scope(|sc| sets.iter().map(|(w, f, d)| sc.spawn(move || accuracy(s, w, *f, *d))).collect::<Vec<_>>().into_iter().map(|h| { let a = h.join().unwrap(); 2 * a.0 + a.1 }).sum()) };
        let mut best = run(&s);
        for round in 0..3 {
            for i in 0..Weights::COUNT { for m in [0.5, 0.7, 1.4, 2.0] {
                let old = s.weights.clone();
                *s.weights.nth(i) *= m;
                let got = run(&s);
                if got > best { best = got; } else { s.weights = old; }
            } }
            eprintln!("round {} score {} {:?}", round, best, s.weights);
        }
    }
}
