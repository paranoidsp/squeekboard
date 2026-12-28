/*! The correction engine: no GTK, no Wayland, testable on the host.
 *
 * Lexicon: "word count" lines (data/words/en.txt), most frequent first.
 * A word is "known" if the lexicon, the personal dictionary or hunspell
 * accepts it. Unknown words are corrected to the best lexicon candidate
 * by a QWERTY-weighted Damerau-Levenshtein distance minus a frequency bonus,
 * if the distance is below a length-scaled threshold (after the 2026-12-15
 * Stevia patch in mobile-os). Hunspell only says whether a word is right.
 */

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;

use super::aim;
use super::contractions;
use super::habits::Habits;
use super::pairs::{After, Pairs, PRIOR, START};

/// Spell checker interface, so tests can run without hunspell.
pub trait Speller {
    fn spell(&self, word: &str) -> bool;
    
}

impl Speller for super::hunspell::Hunspell {
    fn spell(&self, word: &str) -> bool { super::hunspell::Hunspell::spell(self, word) }
}

struct Entry {
    /// As it should be written ("I", "Monday"), if that is not `lower`
    written: Option<Box<str>>,
    lower: Box<str>,
    freq: u32,
}

impl Entry {
    fn new(word: &str, freq: u32) -> Entry {
        let lower = word.to_lowercase().into_boxed_str();
        Entry { written: Some(word).filter(|w| **w != *lower).map(Box::from), lower, freq: freq.max(1) }
    }
    fn display(&self) -> &str { self.written.as_deref().unwrap_or(&self.lower) }
}

pub struct Lexicon {
    /// The most frequent first; the British spellings and the rarer words after them
    entries: Vec<Entry>,
    /// Indices into entries, sorted by `lower`
    sorted: Vec<u32>,
    /// With how many letters each begins as the one before does (in `sorted`)
    same: Vec<u8>,
    /// All counts together
    sum: f32,
}

impl Lexicon {
    /// "word count" lines
    pub fn parse(text: &str) -> Lexicon {
        let mut l = Lexicon { entries: Vec::new(), sorted: Vec::new(), same: Vec::new(), sum: 1.0 };
        let mut seen = HashSet::new();
        for line in text.lines() {
            if line.starts_with('#') { continue; }
            let mut it = line.split_whitespace();
            let (w, f) = match (it.next(), it.next()) {
                (Some(w), f) => (w, f.and_then(|f| f.parse::<u32>().ok()).unwrap_or(1)),
                _ => continue,
            };
            let e = Entry::new(w, f);
            if seen.insert(e.lower.clone()) { l.entries.push(e); }
        }
        l.sort();
        l
    }

    /// Rarer words, one line for each count: "count word word ..." (data/words/more.txt)
    pub fn add_rarer(&mut self, text: &str) {
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let mut it = line.split(' ');
            let freq = match it.next().map(str::parse::<u32>) { Some(Ok(f)) => f, _ => continue };
            let new: Vec<Entry> = it.filter(|w| self.get(w).is_none()).map(|w| Entry::new(w, freq)).collect();
            self.entries.extend(new);
        }
        self.sort();
    }

    fn sort(&mut self) {
        self.entries.shrink_to_fit();
        let e = &self.entries;
        self.sorted = (0..e.len() as u32).collect();
        self.sorted.sort_by(|a, b| e[*a as usize].lower.cmp(&e[*b as usize].lower));
        let word = |i: usize| e[self.sorted[i] as usize].lower.chars();
        self.same = (0..e.len()).map(|i| if i == 0 { 0 } else { word(i - 1).zip(word(i)).take_while(|(a, b)| a == b).count().min(255) as u8 }).collect();
        self.sum = e.iter().map(|e| e.freq as f32).sum::<f32>().max(1.0);
    }

    pub fn len(&self) -> usize { self.entries.len() }

    /// "behaviour" next to "behavior", as common: a slip in it is mended to
    /// the spelling the owner uses
    fn add_british(&mut self) {
        let mut new: Vec<Entry> = seen_words().map(|w| w.0).filter(|w| w.len() > 4 && self.get(w).is_none()).filter_map(|w|
            american(w).iter().filter_map(|a| self.get(a)).filter(|e| e.written.is_none()).map(|e| e.freq).max().map(|f| Entry::new(w, f))).collect();
        let mut have: HashSet<String> = new.iter().map(|e| e.lower.to_string()).collect();
        for &(uk, us) in BRITISH_PAIRS {
            if self.get(uk).is_none() && !have.contains(uk) {
                if let Some(f) = self.get(us).filter(|e| e.written.is_none()).map(|e| e.freq) {
                    new.push(Entry::new(uk, f));
                    have.insert(uk.to_string());
                }
            }
        }
        self.entries.extend(new);
        self.sort();
    }

    fn from(&self, prefix: &str) -> usize { self.sorted.partition_point(|i| *self.entries[*i as usize].lower < *prefix) }

    fn get_ranked(&self, lower: &str) -> Option<(usize, &Entry)> {
        let i = *self.sorted.get(self.from(lower))? as usize;
        Some((i, &self.entries[i])).filter(|e| *e.1.lower == *lower)
    }

    fn get(&self, lower: &str) -> Option<&Entry> { self.get_ranked(lower).map(|e| e.1) }

    /// All words that begin with `prefix` (lowercase)
    fn beginning(&self, prefix: &'_ str) -> impl Iterator<Item = &Entry> {
        let start = self.from(prefix);
        let n = self.sorted[start..].partition_point(|i| self.entries[*i as usize].lower.starts_with(prefix));
        self.sorted[start..start + n].iter().map(|i| &self.entries[*i as usize])
    }

    /// Every word up to `max` away from what was typed (lowercase), as `distance`
    /// has it. The words are in alphabetical order and those that begin the same
    /// share that part of the sum: few of them are looked at to the end.
    fn near<'a>(&'a self, t: &[char], costs: &Costs, max: f32, mut found: impl FnMut(&'a Entry, f32)) {
        let n = t.len();
        if n == 0 || n >= MAXW { return; }
        // d[j][i]: from the first i typed letters to the first j of the word
        let mut d = [[0f32; MAXW]; MAXW];
        for i in 1..=n { d[0][i] = d[0][i - 1] + costs.del[i - 1]; }
        let mut c = ['\0'; MAXW];
        // d is right up to this row; no word that begins with the first `dead` letters of c is near
        let (mut right, mut dead) = (0, usize::MAX);
        for (k, i) in self.sorted.iter().enumerate() {
            let same = self.same[k] as usize;
            if same >= dead { continue; }
            dead = usize::MAX;
            right = right.min(same);
            let e = &self.entries[*i as usize];
            let mut m = right;
            for ch in e.lower.chars().skip(right) {
                m += 1;
                // (nor one that is three letters longer)
                if m > n + 2 || m >= MAXW { dead = m; break; }
                c[m - 1] = ch;
                // the first letter is right, a neighbour, swapped, missed or extra
                if m <= 2 && c[0] != t[0] && !neighbours(t[0], c[0]) && t.get(1) != Some(&c[0]) && (m == 2 && c[1] != t[0]) { dead = 2; right = 1; break; }
                let ins = if ch == '\'' { INDEL_APOS } else if m >= 2 && c[m - 2] == ch { INDEL_DOUBLE } else if m == 1 { INDEL } else { MISSED };
                d[m][0] = d[m - 1][0] + ins;
                let mut least = if m > SIDE { f32::MAX } else { d[m][0] };
                // only where the two are about as far: three letters more or less cost too much
                let (from, to) = (m.saturating_sub(SIDE).max(1), (m + SIDE).min(n));
                if from > 1 { d[m][from - 1] = f32::MAX; }
                if to < n { d[m][to + 1] = f32::MAX; }
                for i in from..=to {
                    let mut v = (d[m - 1][i - 1] + costs.sub(t[i - 1], i - 1, ch)).min(d[m][i - 1] + costs.del[i - 1]).min(d[m - 1][i] + ins);
                    if i > 1 && m > 1 && t[i - 1] == c[m - 2] && t[i - 2] == ch && t[i - 1] != t[i - 2] { v = v.min(d[m - 2][i - 2] + TRANSPOSE); }
                    d[m][i] = v;
                    least = least.min(v);
                }
                right = m;
                // (one row further: swapped letters reach back over one)
                if least > max && d[m - 1][(m - 1).saturating_sub(SIDE)..=(m - 1 + SIDE).min(n)].iter().all(|v| *v > max) { dead = m; break; }
            }
            if dead == usize::MAX && m + SIDE >= n && d[m][n] <= max { found(e, d[m][n]); }
        }
    }

    /// How often each letter follows `prefix` (lowercase), as counts
    fn letters_after(&self, prefix: &str) -> aim::Next {
        let mut n = [0.0; 26];
        for e in self.beginning(prefix) {
            if let Some(i) = letter_index(&e.lower, prefix) { n[i] += e.freq as f32; }
        }
        n
    }

    /// Entries starting with `prefix` (lowercase), the likeliest first:
    /// how common the word is, and how well it follows the one before.
    fn completions(&self, prefix: &str, after: Option<&After>, limit: usize) -> Vec<&Entry> {
        let mut found: Vec<(f32, &Entry)> = self.beginning(prefix)
            .map(|e| ((e.freq as f32).ln() + after.map(|a| a.gain(&e.lower, e.freq as f32 / self.sum)).unwrap_or(0.0), e))
            .collect();
        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        found.truncate(limit);
        found.into_iter().map(|f| f.1).collect()
    }
}

/// The letter of `word` after `prefix`, 0 for a. "don't" goes on with a "t"
/// after "don": the apostrophe is on no letter key.
fn letter_index(word: &str, prefix: &str) -> Option<usize> {
    word.strip_prefix(prefix)?.bytes().find(|b| *b != b'\'').filter(u8::is_ascii_lowercase).map(|b| (b - b'a') as usize)
}

// ---- keyboard geometry ----

const ROWS: [(&str, f32); 3] = [("qwertyuiop", 0.0), ("asdfghjkl", 0.5), ("zxcvbnm", 1.5)];

pub fn key_pos(c: char) -> Option<(f32, f32)> {
    for (y, (row, off)) in ROWS.iter().enumerate() {
        if let Some(x) = row.find(c) {
            return Some((x as f32 + off, y as f32));
        }
    }
    None
}

fn neighbours(a: char, b: char) -> bool {
    static TABLE: std::sync::OnceLock<[[bool; 26]; 26]> = std::sync::OnceLock::new();
    let idx = |c: char| if c.is_ascii_lowercase() { Some(c as usize - 'a' as usize) } else { None };
    match (idx(a), idx(b)) {
        (Some(x), Some(y)) => TABLE.get_or_init(|| {
            let mut t = [[false; 26]; 26];
            for i in 0..26u8 {
                for j in 0..26u8 {
                    t[i as usize][j as usize] = neighbours_geom((b'a' + i) as char, (b'a' + j) as char);
                }
            }
            t
        })[x][y],
        _ => neighbours_geom(a, b),
    }
}

fn neighbours_geom(a: char, b: char) -> bool {
    match (key_pos(a), key_pos(b)) {
        (Some((ax, ay)), Some((bx, by))) => {
            let d = ((ax - bx).powi(2) + (ay - by).powi(2)).sqrt();
            d > 0.0 && d <= 1.2
        }
        _ => false,
    }
}

const SUB_NEAR: f32 = 0.5;
const SUB_FAR: f32 = 1.0;
/// How far apart two words may run in between
const SIDE: usize = 2;
const INDEL: f32 = 1.0;
/// A letter left out, not the first
const MISSED: f32 = 0.55;
const INDEL_DOUBLE: f32 = 0.4;
const INDEL_APOS: f32 = 0.2;
const TRANSPOSE: f32 = 0.4;

/// Weighted optimal-string-alignment distance from what was typed
/// to a candidate. Both lowercase. Returns > max if it exceeds max.
#[cfg(test)]
pub fn distance(typed: &str, cand: &str, max: f32) -> f32 {
    let t: Vec<char> = typed.chars().collect();
    let c: Vec<char> = cand.chars().collect();
    distance_chars(&t, &c, max)
}

const MAXW: usize = 40;

/// `distance` on char slices, without allocating (words up to 39 chars)
#[cfg(test)]
pub fn distance_chars(t: &[char], c: &[char], max: f32) -> f32 { distance_taps(t, &Costs::new(t, &[]), c, max, &mut [[0f32; MAXW]; MAXW]) }

/// What each typed letter costs to take for a-z, and to leave out: the same
/// for every word of a search
struct Costs { sub: Vec<[f32; 26]>, other: Vec<f32>, del: Vec<f32> }

impl Costs {
    /// With where each letter was hit, if known (`taps` as long as `t`)
    fn new(t: &[char], taps: &[Option<Tap>]) -> Costs {
        let sub = |i: usize, c: char| if t[i] == c { 0.0 }
            else if let Some(Some(tap)) = taps.get(i) { tap_cost(t[i], *tap, c) }
            else if neighbours(t[i], c) { SUB_NEAR }
            else { SUB_FAR };
        Costs {
            sub: (0..t.len()).map(|i| std::array::from_fn(|k| sub(i, (b'a' + k as u8) as char))).collect(),
            // (an apostrophe or an accented letter is on no key of the letters view)
            other: (0..t.len()).map(|i| sub(i, '\u{0}')).collect(),
            del: (0..t.len()).map(|i| if t[i] == '\'' { INDEL_APOS } else if i >= 1 && t[i - 1] == t[i] { INDEL_DOUBLE } else { INDEL }).collect(),
        }
    }

    #[inline]
    fn sub(&self, t: char, i: usize, c: char) -> f32 {
        if c.is_ascii_lowercase() { self.sub[i][c as usize - 'a' as usize] } else if t == c { 0.0 } else { self.other[i] }
    }
}

/// (what Lexicon::near has to agree with)
#[cfg(test)]
fn distance_taps(t: &[char], costs: &Costs, c: &[char], max: f32, d: &mut [[f32; MAXW]; MAXW]) -> f32 {
    let (n, m) = (t.len(), c.len());
    if n >= MAXW || m >= MAXW { return max + 1.0; }
    let big = max + 1.0;
    // cost of deleting typed[i-1] (an extra key)
    let del = |i: usize| -> f32 { costs.del[i - 1] };
    // cost of inserting cand[j-1] (a missed key)
    let ins = |j: usize| -> f32 {
        let ch = c[j - 1];
        if ch == '\'' { INDEL_APOS }
        else if j >= 2 && c[j - 2] == ch { INDEL_DOUBLE }
        else if j == 1 { INDEL }
        else { MISSED }
    };
    d[0][0] = 0.0;
    for i in 1..=n { d[i][0] = d[i - 1][0] + del(i); }
    for j in 1..=m { d[0][j] = d[0][j - 1] + ins(j); }
    for i in 1..=n {
        let mut row_min = f32::MAX;
        for j in 1..=m {
            let sub = costs.sub(t[i - 1], i - 1, c[j - 1]);
            let mut v = (d[i - 1][j - 1] + sub)
                .min(d[i - 1][j] + del(i))
                .min(d[i][j - 1] + ins(j));
            if i > 1 && j > 1 && t[i - 1] == c[j - 2] && t[i - 2] == c[j - 1] && t[i - 1] != t[i - 2] {
                v = v.min(d[i - 2][j - 2] + TRANSPOSE);
            }
            d[i][j] = v;
            row_min = row_min.min(v).min(d[i][0]);
        }
        if row_min > max { return big; }
    }
    d[n][m]
}

/// Common chat words that neither the subtitle word list nor hunspell
/// en_US know in lower case (hunspell has "OK" only), so they were "typos":
/// "ok" -> "oi" on the 7T (2026-12-22, regression osk-autocorrect-ok-to-oi).
/// Each was checked against data/words/en.txt and en_US.dic.
pub const CHAT_WORDS: &[&str] = &[
    "ok", "lol", "omg", "btw", "pls", "plz", "thx", "ty", "np", "idk", "imo", "brb", "tbh", "fyi", "stan",
    "hmm", "hmmm", "hmmmm", "ohh", "ahh", "aww", "umm", "ugh", "yay", "yep", "yup", "nope", "haha", "hahaha", "hehe",
];

/// Words that are right although the word list does not have them: names,
/// slang, British spelling (tools/gen-seen.py), and computing words and
/// Indian names collected by hand. Never corrected, never offered.
/// All the words that seen.txt was counted in
const SEEN_OF: f32 = 7.2e8;
const SEEN: &str = include_str!("../../data/words/seen.txt");
const EXTRA: &str = include_str!("../../data/words/extra.txt");
const PEOPLE: &str = include_str!("../../data/words/people.txt");
/// Programs, commands, apps and sites
const PROGRAMS: &str = include_str!("../../data/words/programs.txt");

/// Nothing is ever changed into one of these; typed, they stay
fn rude(word: &str) -> bool {
    const BEGIN: &[&str] = &["fuck", "motherf", "shit", "bullsh", "bitch", "cunt", "whore", "slut", "nigg", "fagg", "wank", "twat", "asshole", "arsehole", "jackass", "dumbass", "cocksuck", "dickhead", "penis", "vagina", "porn", "blowjob", "handjob", "jizz", "dildo", "pussy", "pussies", "titties", "rapist", "bastard"];
    const WHOLE: &[&str] = &["ass", "asses", "arse", "arses", "cock", "cocks", "dick", "dicks", "cum", "cums", "tit", "tits", "boob", "boobs", "fag", "fags", "piss", "pissed", "pissing", "prick", "pricks", "rape", "raped", "rapes", "raping", "horny", "anal", "anus", "boner", "retard", "retards", "retarded", "spic", "kike", "dyke", "dykes", "goddamn", "crap", "crappy"];
    WHOLE.contains(&word) || BEGIN.iter().any(|b| word.starts_with(b))
}
const MISSPELT: &str = include_str!("../../data/words/misspelt.txt");

/// data/words/seen.txt: how often, then the words
fn seen_words() -> impl Iterator<Item = (&'static str, u32)> {
    SEEN.lines().filter(|l| !l.starts_with('#')).flat_map(|l| {
        let (n, words) = l.split_once(' ').unwrap_or(("1", l));
        let n = n.parse().unwrap_or(1);
        words.split(' ').map(move |w| (w, n))
    })
}

fn words_in(list: &'static str) -> impl Iterator<Item = &'static str> {
    list.lines().filter(|l| !l.starts_with('#')).flat_map(str::split_whitespace)
}

/// Common British spellings whose US form is in the word list (or hunspell),
/// including pairs that suffix swaps do not cover and -ise words absent from seen.txt.
const BRITISH_PAIRS: &[(&str, &str)] = &[
    ("aeroplane", "airplane"), ("aeroplanes", "airplanes"), ("ageing", "aging"),
    ("acknowledgement", "acknowledgment"), ("acknowledgements", "acknowledgments"),
    ("aluminium", "aluminum"), ("anaemia", "anemia"), ("anaemic", "anemic"),
    ("anaesthetic", "anesthetic"), ("archaeology", "archeology"), ("artefact", "artifact"),
    ("artefacts", "artifacts"), ("authorise", "authorize"), ("authorised", "authorized"),
    ("authorising", "authorizing"), ("benefitted", "benefited"), ("benefitting", "benefiting"),
    ("cancellation", "cancelation"), ("cancellations", "cancelations"),
    ("categorise", "categorize"), ("categorised", "categorized"), ("categorising", "categorizing"),
    ("centralise", "centralize"), ("centralised", "centralized"),
    ("channelled", "channeled"), ("channelling", "channeling"),
    ("characterise", "characterize"), ("characterised", "characterized"),
    ("cheque", "check"), ("cheques", "checks"), ("cosy", "cozy"),
    ("councillor", "councilor"), ("counsellor", "counselor"),
    ("customise", "customize"), ("customised", "customized"), ("customising", "customizing"),
    ("defence", "defense"), ("deserialise", "deserialize"), ("deserialised", "deserialized"),
    ("diarrhoea", "diarrhea"), ("distil", "distill"), ("distils", "distills"),
    ("doughnut", "donut"), ("doughnuts", "donuts"), ("draught", "draft"), ("draughts", "drafts"),
    ("encyclopaedia", "encyclopedia"), ("enrol", "enroll"), ("enrolment", "enrollment"), ("enrols", "enrolls"),
    ("fibre", "fiber"), ("fibres", "fibers"), ("finalise", "finalize"), ("finalised", "finalized"),
    ("focussed", "focused"), ("focussing", "focusing"), ("foetus", "fetus"),
    ("fulfil", "fulfill"), ("fulfilment", "fulfillment"), ("fulfils", "fulfills"),
    ("grey", "gray"), ("haemorrhage", "hemorrhage"),
    ("initialise", "initialize"), ("initialised", "initialized"), ("initialising", "initializing"),
    ("instalment", "installment"), ("instil", "instill"), ("instils", "instills"),
    ("jewellery", "jewelry"), ("judgement", "judgment"), ("judgements", "judgments"),
    ("kerb", "curb"), ("kerbs", "curbs"), ("labelling", "labeling"), ("leukaemia", "leukemia"),
    ("licence", "license"), ("licences", "licenses"), ("localise", "localize"), ("localised", "localized"),
    ("manoeuvre", "maneuver"), ("manoeuvred", "maneuvered"), ("manoeuvring", "maneuvering"),
    ("marvellous", "marvelous"), ("maximise", "maximize"), ("maximised", "maximized"),
    ("mediaeval", "medieval"), ("memorise", "memorize"), ("memorised", "memorized"),
    ("mould", "mold"), ("moulds", "molds"), ("mouldy", "moldy"), ("moult", "molt"),
    ("moustache", "mustache"), ("normalise", "normalize"), ("normalised", "normalized"),
    ("normalising", "normalizing"), ("oesophagus", "esophagus"), ("oestrogen", "estrogen"),
    ("offence", "offense"), ("offences", "offenses"), ("omelette", "omelet"),
    ("optimisation", "optimization"), ("optimise", "optimize"), ("optimised", "optimized"), ("optimising", "optimizing"),
    ("orthopaedic", "orthopedic"), ("paediatric", "pediatric"), ("paediatrician", "pediatrician"),
    ("plough", "plow"), ("ploughed", "plowed"), ("ploughing", "plowing"),
    ("practise", "practice"), ("practised", "practiced"), ("practising", "practicing"),
    ("pretence", "pretense"), ("prioritise", "prioritize"), ("prioritised", "prioritized"),
    ("programme", "program"), ("programmes", "programs"),
    ("pyjamas", "pajamas"), ("sanitise", "sanitize"), ("sanitised", "sanitized"),
    ("sceptic", "skeptic"), ("sceptical", "skeptical"), ("sceptics", "skeptics"),
    ("serialise", "serialize"), ("serialised", "serialized"), ("serialising", "serializing"),
    ("signalled", "signaled"), ("signalling", "signaling"), ("skilful", "skillful"),
    ("smoulder", "smolder"), ("standardise", "standardize"), ("standardised", "standardized"),
    ("storey", "story"), ("storeys", "stories"), ("sulphur", "sulfur"),
    ("summarise", "summarize"), ("summarised", "summarized"), ("summarising", "summarizing"),
    ("synchronise", "synchronize"), ("synchronised", "synchronized"), ("synchronising", "synchronizing"),
    ("tyre", "tire"), ("tyres", "tires"), ("whisky", "whiskey"),
    ("wilful", "willful"), ("woollen", "woolen"), ("yoghurt", "yogurt"),
];

/// British `-mme` words whose US form drops `-me` (never "comme" -> "com").
const BRITISH_MME: &[(&str, &str)] = &[
    ("programme", "program"), ("programmes", "programs"),
    ("gramme", "gram"), ("grammes", "grams"),
    ("kilogramme", "kilogram"), ("kilogrammes", "kilograms"),
    ("milligramme", "milligram"), ("milligrammes", "milligrams"),
    ("centigramme", "centigram"), ("centigrammes", "centigrams"),
    ("decagramme", "decagram"), ("decagrammes", "decagrams"),
    ("hectogramme", "hectogram"), ("hectogrammes", "hectograms"),
];

/// The American spelling of a British one, for the word list's sake
fn american(lower: &str) -> Vec<String> {
    const SWAPS: &[(&str, &str)] = &[
        ("our", "or"), ("ise", "ize"), ("isa", "iza"), ("isi", "izi"), ("yse", "yze"), ("ysi", "yzi"), ("lled", "led"), ("lling", "ling"),
        ("ller", "ler"), ("tre", "ter"), ("ogue", "og"), ("ence", "ense"), ("lment", "llment"), ("aes", "es"), ("grey", "gray"), ("cheque", "check"),
    ];
    let mut out: Vec<String> = Vec::new();
    for &(b, a) in SWAPS {
        for (i, _) in lower.match_indices(b) {
            // Never turn a triple-l typo ("tellling", "callled") into a valid word
            if matches!(b, "lled" | "lling" | "ller") && lower[..i].ends_with('l') { continue; }
            out.push(format!("{}{}{}", &lower[..i], a, &lower[i + b.len()..]));
        }
    }
    for &(uk, us) in BRITISH_MME {
        if lower == uk { out.push(us.to_string()); }
    }
    for &(uk, us) in BRITISH_PAIRS {
        if lower == uk { out.push(us.to_string()); }
    }
    out
}

/// Where the finger landed for one letter: from the key's centre, in key
/// widths and row heights
pub type Tap = (f32, f32);

/// The cost of taking key `t`, hit at `tap`, for key `c`: next to nothing at
/// the edge between the two. A neighbour may be hit in its middle too, by a
/// finger that went to the wrong key: that says little more than no tap at all.
fn tap_cost(t: char, tap: Tap, c: char) -> f32 {
    match (key_pos(t), key_pos(c)) {
        (Some((tx, ty)), Some((cx, cy))) => {
            let (px, py) = (tx + tap.0, ty + tap.1);
            let far = |x: f32, y: f32| (px - x).powi(2) + (py - y).powi(2);
            (0.12 + 1.1 * (far(cx, cy) - far(tx, ty)).max(0.0)).min(if neighbours(t, c) { MIDDLE } else { 1.6 })
        }
        _ => SUB_FAR,
    }
}

/// A neighbouring key hit in its middle
const MIDDLE: f32 = 0.55;

/// Largest distance considered for the suggestions, by typed length
fn threshold(len: usize) -> f32 {
    match len {
        0..=1 => 0.0,
        2..=5 => 1.0,
        6..=7 => 1.3,
        _ => 1.6,
    }
}

/// How sure we are of a correction: each word it could be is as likely as the
/// slip that leads to it times how common the word is after the one before; they
/// stand against each other and against a word we don't know that was meant.
/// Natural logarithms. Tuned with tools/kbd-bench/accuracy in mobile-os.
#[derive(Clone, Copy, Debug)]
pub struct Weights {
    /// One whole edit
    pub edit: f32,
    /// How common the word is
    pub common: f32,
    /// What the word before says (After::gain)
    pub before: f32,
    /// A word we don't know, as it was typed ...
    pub unknown: f32,
    /// ... for each of its letters
    pub letter: f32,
    /// ... if others have used it (data/words/seen.txt)
    pub seen: f32,
    /// ... for each time it stands in the text already
    pub again: f32,
    /// Space changes the word if the best one has this share
    pub sure: f32,
    /// A Space that did not come ...
    pub space: f32,
    /// ... how likely the two words are together
    pub pair: f32,
}

impl Default for Weights {
    fn default() -> Weights { Weights { edit: 9.1, common: 0.81, before: 1.07, unknown: -11.7, letter: -0.97, seen: 0.5, again: 1.5, sure: 0.7, space: 7.7, pair: 0.48 } }
}

/// One of the owner's own words, next to all others that begin the same
const OWN_SHARE: f32 = 0.3;

/// The strip offers another word next to one we know if it is at most this much less likely
const OFFER: f32 = 1.0;
const SURE_OF_TWO: f32 = 0.9;
/// Common enough (one word in a million) to mend a clear slip whatever else speaks for the word as typed
const CLEAR: f32 = -14.0;

// (a word that never came after this one says little: the list of pairs is short)
const GAIN_MIN: f32 = -1.0;
const GAIN_MAX: f32 = 6.0;

/// Both words of a lost space are among the first this many
const COMMON: usize = 15000;
/// ... and how much less likely two are that never stood side by side (natural log)
const STRANGERS: f32 = 1.0;
/// This far below the centre of its key a tap may have been for the space bar
const LOW: f32 = 0.2;
const LOW_SLIP: f32 = 0.3;

/// Only common names get their capital fixed ("monday" -> "Monday", "i" -> "I")
const CASE_FIX_RANK: usize = 3000;

// ---- case ----

fn is_all_upper(w: &str) -> bool {
    w.chars().any(|c| c.is_alphabetic()) && w.chars().all(|c| !c.is_lowercase())
}

/// Lowercase, or capitalised (first letter only)
fn simple_case(w: &str) -> bool {
    w.chars().skip(1).all(|c| !c.is_uppercase())
}

fn capitalize(w: &str) -> String {
    let mut cs = w.chars();
    match cs.next() {
        Some(f) => f.to_uppercase().chain(cs).collect(),
        None => String::new(),
    }
}

/// Gives the candidate the case the user typed with.
pub fn apply_case(typed: &str, cand: &str) -> String {
    if typed.chars().count() > 1 && is_all_upper(typed) {
        cand.to_uppercase()
    } else if typed.chars().next().map(|c| c.is_uppercase()).unwrap_or(false) {
        capitalize(cand)
    } else {
        cand.to_string()
    }
}

/// Chars that make a word (apostrophe only inside)
pub fn is_word_char(c: char) -> bool {
    c.is_alphabetic() || c == '\''
}

/// What the strip offers, and what a tap does
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    /// Keep the word as typed and learn it
    Verbatim(String),
    /// Replace the current word with this
    Word(String),
    /// Revert the last autocorrection to this original
    Undo(String),
    /// Type text whose field went away before it could be sent
    Rescue(String),
    /// The next word, nothing of it typed yet
    Next(String),
    /// A sign-in code from an SMS; typed by submission.rs, never seen by the tracker
    Code(crate::sms_code::Code),
    /// The text copied last; as with a code
    Copied(crate::copied::Copied),
    /// Put back what Backspace took, all of it
    Restore(String),
    /// Not to be tapped: what goes when the finger on Backspace lifts
    Deleting(String),
    /// Replace all of a word in the text that was tapped, nothing added
    Whole(String),
    /// Replace the current word with its picture
    Emoji(&'static str),
    /// Put this in the place of the owner's short form for it
    Short(String),
    /// Leave a short form as typed
    AsTyped(String),
    /// A held suggestion: never offer this again
    Hide(String),
    /// ... or, for a word the owner taught us: forget it
    Unlearn(String),
    /// ... or leave it all as it is
    Keep,
}

impl Pick {
    pub fn label(&self) -> String {
        match self {
            Pick::Verbatim(w) | Pick::Undo(w) => format!("\u{201c}{}\u{201d}", w),
            Pick::Word(w) | Pick::Next(w) | Pick::Whole(w) => w.clone(),
            Pick::Rescue(w) => w.trim_end().to_string(),
            Pick::Code(c) => c.label(),
            Pick::Copied(c) => c.label(),
            Pick::Restore(_) => "\u{21a9}\u{fe0e} Undo".to_string(),
            Pick::Deleting(t) => {
                let t = t.trim_start().replace(char::is_control, " ");
                format!("\u{232b} {}{}", t.chars().take(18).collect::<String>(), if t.chars().count() > 18 { "\u{2026}" } else { "" })
            },
            Pick::Emoji(e) => e.to_string(),
            Pick::Short(t) => if t.chars().count() > 40 { format!("{}\u{2026}", t.chars().take(39).collect::<String>()) } else { t.clone() },
            Pick::AsTyped(t) => format!("\u{201c}{}\u{201d}", t),
            Pick::Hide(w) => format!("Never show \u{201c}{}\u{201d}", w),
            Pick::Unlearn(w) => format!("Forget \u{201c}{}\u{201d}", w),
            Pick::Keep => "Cancel".to_string(),
        }
    }
}

/// Left, middle (what Space commits), right
pub type Strip = [Option<Pick>; 3];

pub struct Personal {
    words: HashSet<String>,
    path: Option<PathBuf>,
    /// The word added last, while it can still be taken back
    newest: Option<String>,
}

impl Personal {
    pub fn load(path: Option<PathBuf>) -> Personal {
        let words = path.as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|t| t.lines().map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()).collect())
            .unwrap_or_default();
        Personal { words, path, newest: None }
    }
    pub fn contains(&self, w: &str) -> bool { self.words.contains(&w.to_lowercase()) }
    pub fn add(&mut self, w: &str) {
        let l = w.to_lowercase();
        self.newest = None;
        if l.is_empty() || self.words.contains(&l) { return; }
        self.newest = Some(w.to_string());
        self.words.insert(l);
        if let Some(p) = &self.path {
            if let Some(dir) = p.parent() { let _ = fs::create_dir_all(dir); }
            if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{}", w);
            }
        }
    }

    /// Take one word out again. The others are safe if the disk is full.
    pub fn remove(&mut self, w: &str) {
        let l = w.to_lowercase();
        if !self.words.remove(&l) { return; }
        self.newest = None;
        if let Some(p) = &self.path {
            let rest = |t: String| t.lines().filter(|x| x.trim().to_lowercase() != l).map(|x| format!("{}\n", x)).collect::<String>();
            let new = p.with_extension("new");
            let done = fs::read_to_string(p).and_then(|t| fs::write(&new, rest(t))).and_then(|_| fs::rename(&new, p));
            if done.is_err() { let _ = fs::remove_file(&new); eprintln!("squeekboard: cannot forget a learned word"); }
        }
    }

    pub fn forget(&mut self) {
        if let Some(p) = &self.path { let _ = fs::remove_file(p); }
        self.words.clear();
        self.newest = None;
    }

    /// From here on `forget_newest` is about what comes next
    pub fn newest_is_old(&mut self) { self.newest = None; }

    /// The BackSpace that taught us the newest word turned out to be about
    /// something else (the cursor was elsewhere): forget it again
    pub fn forget_newest(&mut self) {
        let w = match self.newest.take() { Some(w) => w, None => return };
        self.words.remove(&w.to_lowercase());
        if let Some(p) = &self.path {
            if let Ok(t) = fs::read_to_string(p) {
                if let Some(rest) = t.strip_suffix(&format!("{}\n", w)) {
                    // (cut, not rewritten: a full disk must not cost the other words)
                    let _ = fs::OpenOptions::new().write(true).open(p).and_then(|f| f.set_len(rest.len() as u64));
                }
            }
        }
    }
}

/// A word close to what was typed, as it is written
struct Near { word: String, slip: f32, rank: f32, name: bool }

/// One word (or two) that may have been meant
#[derive(Clone, Debug)]
pub struct Evidence {
    pub word: String,
    /// How far it is from what was typed
    pub slip: f32,
    /// How common it is; for two words how likely both together are (natural log)
    pub share: f32,
    /// What the word before says
    pub gain: f32,
    /// Two words, the Space between them did not come
    pub two: bool,
}

pub struct Engine {
    lex: Lexicon,
    speller: Option<Box<dyn Speller>>,
    pub personal: Personal,
    /// Words never to offer, short forms
    pub own: super::own::Own,
    /// Settings: correct contractions; capitalise a standalone "i"
    pub fix_contractions: bool,
    pub fix_i: bool,
    never: HashSet<&'static str>,
    /// ... of these only what others wrote, right or wrong (data/words/seen.txt)
    seen: HashMap<&'static str, u32>,
    /// Common misspellings, always corrected
    misspelt: HashMap<&'static str, &'static str>,
    cand_cache: RefCell<HashMap<String, Rc<Vec<Near>>>>,
    /// Which words follow which
    pub pairs: Pairs,
    /// The same after two words (data/words/triples.txt), for the next word
    pub triples: Pairs,
    /// ... in what the owner writes
    pub habits: Habits,
    /// Where the owner's thumbs land
    pub thumb: super::thumb::Thumb,
    after_cache: RefCell<Option<(String, Option<Rc<After>>)>>,
    /// How often words begin with each letter
    first_letters: std::cell::OnceCell<aim::Next>,
    pub weights: Weights,
    /// The last word looked up with its taps
    last_search: RefCell<Option<(String, Vec<Option<Tap>>, Rc<Vec<Near>>)>>,
}

/// Where a word sits: the whole token around it and the text before the token
pub struct Context<'a> {
    /// Everything since the last whitespace up to the cursor (includes the word)
    pub token: &'a str,
    /// Text before the token, if the app sent surrounding text
    pub before: Option<&'a str>,
    /// Where each letter of the word was hit, if known
    pub taps: &'a [Option<Tap>],
    /// The word starts with a capital that shift made, not us
    pub own_capital: bool,
    /// The word before this one in lower case, or pairs::START, if known
    pub prev: Option<String>,
}

impl<'a> Context<'a> {
    pub fn bare(word: &'a str) -> Context<'a> { Context { token: word, before: None, taps: &[], own_capital: false, prev: None } }
}

impl Engine {
    pub fn new(mut lex: Lexicon, speller: Option<Box<dyn Speller>>, personal: Personal) -> Engine {
        lex.add_british();
        Engine { lex, speller, personal, own: Default::default(), fix_contractions: true, fix_i: true, never: words_in(EXTRA).chain(words_in(PEOPLE)).chain(words_in(PROGRAMS)).collect(), seen: seen_words().collect(),
                 misspelt: MISSPELT.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once(' ')).collect(), cand_cache: RefCell::new(HashMap::new()), last_search: RefCell::new(None),
                 pairs: Pairs::default(), triples: Pairs::default(), habits: Habits::default(), thumb: Default::default(), after_cache: RefCell::new(None), first_letters: Default::default(), weights: Weights::default() }
    }

    /// The word is fine as typed
    pub fn is_known(&self, word: &str) -> bool {
        let lower = word.to_lowercase();
        if self.personal.contains(&lower) { return true; }
        if self.misspelt.contains_key(lower.as_str()) { return false; }
        if CHAT_WORDS.contains(&lower.as_str()) || self.never.contains(lower.as_str()) || self.seen.contains_key(lower.as_str()) { return true; }
        if let Some(e) = self.lex.get(&lower) {
            // "monday"/"i" are not right; "Monday", "MONDAY", "I" are
            let typed_cap = word.chars().next().map(|c| c.is_uppercase()).unwrap_or(false);
            if e.written.is_none() || typed_cap { return true; }
        }
        self.spelled(word) || american(&lower).iter().any(|a| self.lex.get(a).is_some() || self.spelled(a))
    }

    /// Seen in texts, but in no dictionary
    pub fn only_seen(&self, lower: &str) -> bool {
        self.seen.contains_key(lower) && !self.never.contains(lower) && !self.personal.contains(lower) && !CHAT_WORDS.contains(&lower) && self.lex.get(lower).is_none() && !self.spelled(lower) && !self.spelled(&capitalize(lower))
    }

    fn spelled(&self, word: &str) -> bool { self.speller.as_ref().map(|s| s.spell(word)).unwrap_or(false) }

    /// Never-correct rules. `word` is the trailing word of `ctx.token`.
    /// How common a word is that we only know from others' texts, right or wrong (natural log of its share)
    pub fn seen_share(&self, lower: &str) -> Option<f32> {
        if !self.only_seen(lower) { return None; }
        self.seen.get(lower).map(|n| (*n as f32 / SEEN_OF).ln())
    }

    pub fn may_correct(&self, word: &str, ctx: &Context) -> bool {
        let n = word.chars().count();
        if n == 0 { return false; }
        // single letters: only "i" -> "I"
        if n == 1 && word != "i" { return false; }
        if !word.chars().all(is_word_char) { return false; }
        if word.starts_with('\'') { return false; }
        if n > 1 && is_all_upper(word) { return false; }
        if !simple_case(word) { return false; } // camelCase, iPhone
        // the token must be just the word, optionally after opening punctuation
        let prefix = &ctx.token[..ctx.token.len() - word.len()];
        if !prefix.chars().all(|c| "\"'([{¡¿".contains(c)) { return false; }
        // it stands in the text twice already: it is meant
        // (says nothing about "i" or "dont")
        let lw = word.to_lowercase();
        contractions::is_ours(&lw) || self.stands(&lw, ctx) < 2
    }

    /// How often the word stands in the text already, up to 2
    fn stands(&self, lower: &str, ctx: &Context) -> usize {
        ctx.before.map(|b| b.split(|c: char| !is_word_char(c)).filter(|w| w.to_lowercase() == lower).take(2).count()).unwrap_or(0)
    }

    /// Candidates (display form, distance, score), best first
    #[cfg(test)]
    fn candidates(&self, word: &str) -> Vec<(String, f32, f32)> { self.candidates_at(word, &[]) }

    fn candidates_at(&self, word: &str, taps: &[Option<Tap>]) -> Vec<(String, f32, f32)> {
        self.near(word, taps).iter().filter(|n| !n.name).map(|n| (n.word.clone(), n.slip, n.rank)).collect()
    }

    /// The words close to `word`, the likeliest first, names among them
    fn near(&self, word: &str, taps: &[Option<Tap>]) -> Rc<Vec<Near>> {
        let lower = word.to_lowercase();
        // from where this owner's thumbs land, not from the keys' centres
        let lean = self.thumb.lean();
        let from_lean = |(c, t): (char, &Option<Tap>)| t.map(|t| if c.is_ascii_lowercase() { let l = lean[c as usize - 'a' as usize]; (t.0 - l.0, t.1 - l.1) } else { t });
        let taps: Vec<Option<Tap>> = if taps.len() == lower.chars().count() && taps.iter().any(Option::is_some) { lower.chars().zip(taps).map(from_lean).collect() } else { Vec::new() };
        let taps = taps.as_slice();
        if taps.is_empty() {
            if let Some(c) = self.cand_cache.borrow().get(&lower) { return c.clone(); }
        } else if let Some((w, t, c)) = &*self.last_search.borrow() {
            // the strip asks twice for each key, Space once more
            if *w == lower && t == taps { return c.clone(); }
        }
        let tchars: Vec<char> = lower.chars().collect();
        let n = tchars.len();
        let max = threshold(n);
        let costs = Costs::new(&tchars, taps);
        let mut near: Vec<(&Entry, f32, f32)> = Vec::new();
        let w = &self.weights;
        self.lex.near(&tchars, &costs, max, |e, d| {
            let m = e.lower.chars().count();
            if m + 2 < n || m > n + 2 || *e.lower == *lower || rude(&e.lower) { return; }
            near.push((e, d, w.edit * d - w.common * (e.freq as f32 / self.lex.sum).ln()));
        });
        // (No hunspell suggestions: they took 100-170 ms a key on a laptop for
        // every unknown prefix, 2026-12-22, and Space never applies them.)
        near.sort_by(|a, b| a.2.total_cmp(&b.2));
        let (mut words, mut names) = (0, 0);
        near.retain(|(e, ..)| if e.written.is_some() { names += 1; names <= 4 } else { words += 1; words <= 24 });
        let out = Rc::new(near.into_iter().map(|(e, slip, rank)| Near { word: e.display().to_string(), slip, rank, name: e.written.is_some() }).collect::<Vec<_>>());
        if !taps.is_empty() {
            *self.last_search.borrow_mut() = Some((lower, taps.to_vec(), out.clone()));
            return out;
        }
        let mut cache = self.cand_cache.borrow_mut();
        if cache.len() > 512 { cache.clear(); }
        cache.insert(lower, out.clone());
        out
    }

    /// What tends to follow the word before
    fn after(&self, ctx: &Context) -> Option<Rc<After>> {
        let prev = ctx.prev.as_deref()?;
        if let Some((p, a)) = &*self.after_cache.borrow() { if p == prev { return a.clone(); } }
        let a = self.habits.merge(prev, self.pairs.after(prev)).map(Rc::new);
        *self.after_cache.borrow_mut() = Some((prev.to_string(), a.clone()));
        a
    }

    /// More likely a slip than a word of the owner's
    fn like_a_slip(&self, word: &str, ctx: &Context) -> bool {
        if self.correction(word, ctx).is_some() { return true; }
        let found = self.fitting(word, ctx);
        let meant = self.meant(word, &word.to_lowercase(), &Context::bare(word));
        found.iter().map(|f| (f.2 - meant).exp()).sum::<f32>() > 1.0
    }

    /// The owner wrote `word` after `prev`, and has gone on since
    pub fn learn(&mut self, prev: Option<&str>, word: &str) {
        let known = self.is_known(word);
        // a typo we would have mended, had the app answered in time, or nearly:
        // three times the same slip would make it a word for good
        if !known && self.like_a_slip(word, &Context { prev: prev.map(String::from), ..Context::bare(word) }) { return; }
        let prev_known = prev.map(|p| p == START || self.is_known(p) || self.is_known(&capitalize(p))).unwrap_or(false);
        if self.habits.note(prev, word, known, prev_known) { self.personal.add(word); }
        *self.after_cache.borrow_mut() = None;
    }

    /// A word was left standing: its taps say where the thumbs land
    pub fn note_touch(&mut self, t: &super::tracker::Touch) {
        if self.is_known(&t.meant) { self.thumb.note(&t.typed, &t.meant, &t.taps); }
    }

    /// Never offer this word again
    pub fn hide(&mut self, word: &str) {
        let lower = word.to_lowercase();
        // ("The" at a sentence start is "the")
        let word = self.lex.get(&lower).map(|e| e.display().to_string()).unwrap_or(lower);
        self.own.hide(&word);
    }

    /// The owner taught us this word; no list has it
    pub fn is_taught(&self, word: &str) -> bool {
        let lower = word.to_lowercase();
        self.personal.contains(&lower) && self.lex.get(&lower).is_none() && !self.spelled(word)
    }

    /// Forget all that was learned
    pub fn forget(&mut self) {
        self.habits.forget();
        self.thumb.forget();
        self.personal.forget();
        *self.after_cache.borrow_mut() = None;
        self.cand_cache.borrow_mut().clear();
        *self.last_search.borrow_mut() = None;
    }

    /// What tends to follow the word before, for the swipe decoder
    pub fn after_word(&self, prev: &str) -> Option<Rc<After>> { self.after(&Context { prev: Some(prev.to_string()), ..Context::bare("") }) }

    /// How much better `word` fits after the word before than elsewhere
    fn gain(&self, after: Option<&After>, word: &str) -> f32 {
        let lower = word.to_lowercase();
        match (after, self.lex.get(&lower)) {
            (Some(a), Some(e)) => a.gain(&lower, e.freq as f32 / self.lex.sum).clamp(GAIN_MIN, GAIN_MAX),
            _ => 0.0,
        }
    }

    /// What the word may have been meant to be, two words without their space too
    pub fn evidence(&self, word: &str, ctx: &Context) -> Vec<Evidence> {
        let after = self.after(ctx);
        let share = |c: &str| self.lex.get(&c.to_lowercase()).map(|e| e.freq as f32).unwrap_or(1.0) / self.lex.sum;
        let mut all: Vec<Evidence> = self.candidates_at(word, ctx.taps).into_iter()
            .map(|(word, slip, _)| Evidence { share: share(&word).ln(), gain: self.gain(after.as_deref(), &word), word, slip, two: false }).collect();
        all.extend(self.splits(word, ctx));
        all
    }

    fn weigh(&self, e: &Evidence) -> f32 {
        let w = &self.weights;
        let gain = w.before * e.gain;
        if e.two { w.pair * e.share + gain - w.space - w.edit * e.slip } else { w.common * e.share + gain - w.edit * e.slip }
    }

    /// ... in order, the likeliest first: the word, its distance, how likely (natural log)
    fn fitting(&self, word: &str, ctx: &Context) -> Vec<(String, f32, f32)> {
        let mut c: Vec<_> = self.evidence(word, ctx).into_iter().map(|e| { let l = self.weigh(&e); (e.word, e.slip, l) }).collect();
        c.sort_by(|a, b| b.2.total_cmp(&a.2));
        c
    }

    /// What the strip can offer instead of `word`, with how likely each is (natural
    /// log): also names, which Space never makes of a word
    fn offers(&self, word: &str, ctx: &Context) -> Vec<(String, f32)> {
        let mut c: Vec<_> = self.fitting(word, ctx).into_iter().map(|(w, _, l)| (w, l)).collect();
        let after = self.after(ctx);
        for n in self.near(word, ctx.taps).iter().filter(|n| n.name) {
            let share = (self.lex.get(&n.word.to_lowercase()).map(|e| e.freq).unwrap_or(1) as f32 / self.lex.sum).ln();
            let l = self.weigh(&Evidence { word: String::new(), slip: n.slip, share, gain: self.gain(after.as_deref(), &n.word.to_lowercase()), two: false });
            c.push((n.word.clone(), l));
        }
        c.sort_by(|a, b| b.1.total_cmp(&a.1));
        c.into_iter().map(|(w, l)| (if w.contains(' ') { w } else { apply_case(word, &w) }, l)).filter(|(w, _)| !self.own.hides(w)).collect()
    }

    /// How likely it is that `word`, which we don't know, was meant (natural log)
    fn meant(&self, word: &str, lower: &str, ctx: &Context) -> f32 {
        let w = &self.weights;
        let alone = match self.seen_share(lower) {
            Some(share) => w.seen + w.common * share,
            None => w.unknown + w.letter * word.chars().count() as f32,
        };
        alone + w.again * self.stands(lower, ctx) as f32
    }

    /// "i" -> "I", "i'm" -> "I'm". Also used with autocorrect off.
    pub fn first_person(&self, word: &str, ctx: &Context) -> Option<String> {
        if !self.fix_i || !contractions::is_first_person(word) || !self.may_correct(word, ctx)
            || self.personal.contains(word) { return None; }
        Some(capitalize(word))
    }

    /// What Space should turn `word` into, if anything. (Hidden: then nothing,
    /// the next best is not sure enough.)
    pub fn correction(&self, word: &str, ctx: &Context) -> Option<String> {
        self.mended(word, ctx).filter(|c| !self.own.hides(c))
    }

    fn mended(&self, word: &str, ctx: &Context) -> Option<String> {
        if !self.may_correct(word, ctx) { return None; }
        let lower = word.to_lowercase();
        if contractions::is_first_person(&lower) { return self.first_person(word, ctx); }
        // known only in another case: "i" -> "I", "monday" -> "Monday"
        if let Some((rank, e)) = self.lex.get_ranked(&lower) {
            if e.written.is_some() && word == lower && rank < CASE_FIX_RANK && !CHAT_WORDS.contains(&word)
                && !self.personal.contains(&lower) {
                return Some(e.display().to_string());
            }
        }
        if !self.personal.contains(&lower) {
            if let Some(c) = contractions::plain(&lower, ctx.before) {
                // switched off: not through the distance search either
                return if self.fix_contractions { Some(apply_case(word, c)) } else { None };
            }
        }
        if !self.personal.contains(&lower) {
            if let Some(c) = self.misspelt.get(lower.as_str()) { return Some(apply_case(word, c)); }
        }
        if self.is_known(word) && !self.only_seen(&lower) { return None; }
        // a name or place in the word list ("december"), however it is typed
        if self.lex.get(&lower).is_some() { return None; }
        // a capital the owner typed inside a sentence is a name
        if ctx.own_capital { return None; }
        // "yesss": meant so. ("willl": a key hit twice)
        let mut end = lower.chars().rev();
        if let (Some(a), Some(b), Some(c)) = (end.next(), end.next(), end.next()) {
            if a == b && b == c && self.lex.get(&lower[..lower.len() - a.len_utf8()]).is_none() { return None; }
        }
        let found = self.fitting(word, ctx);
        let (c, slip, best) = found.first()?;
        let words: f32 = found.iter().map(|f| (f.2 - best).exp()).sum();
        let all = words + (self.meant(word, &lower, ctx) - best).exp();
        let n = word.chars().count();
        // one slip in a word of some length, and only one common word it can be
        let clear = n >= 5 && *slip <= MIDDLE && 1.0 / words >= 0.9 && self.stands(&lower, ctx) == 0 && !self.only_seen(&lower)
            && self.lex.get(c).map(|e| (e.freq as f32 / self.lex.sum).ln() > CLEAR).unwrap_or(false);
        // (two letters can be too many words)
        let sure = if n == 2 { self.weights.sure.max(SURE_OF_TWO) } else { self.weights.sure };
        if !clear && 1.0 / all < sure { return None; }
        // (two words bring their own case: "I will")
        Some(if c.contains(' ') { c.clone() } else { apply_case(word, c) })
    }

    /// "inthe" -> "in the", "thevcat" -> "the cat" where the V was hit at its
    /// bottom edge: the Space that did not come. The likeliest three.
    fn splits(&self, word: &str, ctx: &Context) -> Vec<Evidence> {
        let lower = word.to_lowercase();
        if !lower.is_ascii() || !lower.bytes().all(|b| b.is_ascii_lowercase()) || lower.len() < 4 || ctx.token != word { return Vec::new(); }
        let (after, seen) = (self.after(ctx), self.only_seen(&lower));
        let mut all: Vec<(f32, usize, usize, f32)> = Vec::new();
        for i in 1..lower.len() {
            let low = ctx.taps.len() == lower.len() && "cvbnm".contains(&lower[i..=i])
                && ctx.taps[i].map(|t| t.1 - self.thumb.lean()[(lower.as_bytes()[i] - b'a') as usize].1 > LOW).unwrap_or(false);
            for j in if low { i..=i + 1 } else { i..=i } {
                if j >= lower.len() { continue; }
                let (a, b) = (&lower[..i], &lower[j..]);
                if (a.len() == 1 && !matches!(a, "a" | "i")) || (b.len() == 1 && !matches!(b, "a" | "i")) { continue; }
                if rude(a) || rude(b) { continue; }
                let ((ra, ea), (rb, eb)) = match (self.lex.get_ranked(a), self.lex.get_ranked(b)) { (Some(a), Some(b)) => (a, b), _ => continue };
                if ra.max(rb) >= if seen { 500 } else { COMMON } { continue; }
                let share = eb.freq as f32 / self.lex.sum;
                let (c, total) = self.after_word(a).map(|x| (x.words.get(b).copied().unwrap_or(0) as f32, x.total as f32)).unwrap_or((0.0, 0.0));
                // a letter alone only where it was seen: "navya" is not "navy a"
                if c == 0.0 && (a.len() == 1 || b.len() == 1) { continue; }
                let follows = (c + PRIOR * share) / (total + PRIOR);
                // ("tuxmanager": never side by side in our texts)
                let p = (ea.freq as f32 / self.lex.sum).ln() + follows.ln() - if c == 0.0 { STRANGERS } else { 0.0 };
                all.push((p, i, j, self.gain(after.as_deref(), a)));
            }
        }
        all.sort_by(|a, b| b.0.total_cmp(&a.0));
        all.truncate(3);
        all.into_iter().filter_map(|(share, i, j, gain)| {
            let second = self.lex.get(&lower[j..])?.display().to_string();
            let first = self.lex.get(&lower[..i])?.display();
            Some(Evidence { word: format!("{} {}", apply_case(&word[..i], first), second), slip: if j > i { LOW_SLIP } else { 0.0 }, share, gain, two: true })
        }).collect()
    }

    /// Up to three words that often come next, best first
    /// `two`: the last two words, as pairs::previous_two has them
    pub fn next_words(&self, prev: &str, two: Option<&str>) -> Vec<String> {
        let ctx = Context { prev: Some(prev.to_string()), ..Context::bare("") };
        let after = match (two.and_then(|t| self.triples.after(t)), self.pairs.after(prev)) {
            (Some(t), Some(p)) => self.habits.merge(prev, Some(p.with_two(&t))).map(Rc::new),
            _ => self.after(&ctx),
        };
        match after {
            Some(a) => a.order.iter().filter_map(|w| self.lex.get(w)).filter(|e| !self.own.hides(e.display())).map(|e| e.display().to_string()).take(3).collect(),
            None => Vec::new(),
        }
    }

    /// How likely each letter is to go on with `word` ("" at its start),
    /// after the word `prev`. None if no word goes on like this.
    pub fn next_letters(&self, word: &str, prev: Option<&str>) -> Option<aim::Next> {
        let prefix = word.to_lowercase();
        let mut n = if prefix.is_empty() { *self.first_letters.get_or_init(|| self.lex.letters_after("")) } else { self.lex.letters_after(&prefix) };
        for c in n.iter_mut() { *c *= PRIOR / self.lex.sum; }
        if let Some(a) = prev.and_then(|p| self.after_word(p)) {
            for (w, c) in &a.words {
                if let Some(i) = letter_index(w, &prefix) { n[i] += *c as f32; }
            }
        }
        // the owner's own words count as much as a common way to go on
        if !prefix.is_empty() {
            let own = n.iter().sum::<f32>().max(1e-3) * OWN_SHARE;
            for w in &self.personal.words {
                if let Some(i) = letter_index(w, &prefix) { n[i] += own; }
            }
        }
        aim::shares(n)
    }

    fn completions(&self, word: &str, ctx: &Context, limit: usize) -> Vec<String> {
        let lower = word.to_lowercase();
        self.lex.completions(&lower, self.after(ctx).as_deref(), limit + 1 + self.own.hidden_like(&lower)).into_iter()
            .filter(|e| *e.lower != *lower && !self.own.hides(e.display()))
            .map(|e| apply_case(word, e.display()))
            .take(limit)
            .collect()
    }

    /// What a finished word may have been meant to be, the likeliest first
    pub fn instead_of(&self, word: &str, ctx: &Context) -> Vec<String> {
        let mut all: Vec<String> = self.correction(word, ctx).into_iter().collect();
        all.extend(contractions::other_form(word));
        all.extend(self.fitting(word, ctx).into_iter().map(|(w, ..)| apply_case(word, &w)));
        let mut out: Vec<String> = Vec::new();
        for w in all { if w != word && !self.own.hides(&w) && !out.contains(&w) { out.push(w); } }
        out.truncate(3);
        out
    }

    /// The strip for the word being typed
    pub fn strip(&self, word: &str, ctx: &Context, autocorrect: bool) -> Strip {
        if word.is_empty() { return [None, None, None]; }
        let corr = if autocorrect { self.correction(word, ctx) } else { self.first_person(word, ctx) };
        match corr {
            Some(c) => {
                // the word may be unfinished: offer its best completion first
                let mut right = self.completions(word, ctx, 2).into_iter().find(|w| *w != c);
                if right.is_none() {
                    right = self.offers(word, ctx).into_iter().map(|(w, _)| w).find(|w| *w != c);
                }
                [Some(Pick::Verbatim(word.to_string())), Some(Pick::Word(c)), right.map(Pick::Word)]
            }
            None => {
                let mut comps = self.completions(word, ctx, 2).into_iter();
                let middle = if self.is_known(word) || !autocorrect {
                    Pick::Word(word.to_string())
                } else {
                    Pick::Verbatim(word.to_string())
                };
                // not sure enough to change it: offer the word we would have picked. Next to a word we
                // know only if the slip is likely enough: longer words are what the strip is for
                let mut offers = if autocorrect { self.offers(word, ctx) } else { Vec::new() }.into_iter();
                let lower = word.to_lowercase();
                let own = match self.lex.get(&lower) {
                    Some(e) => self.weights.common * (e.freq as f32 / self.lex.sum).ln() + self.weights.before * self.gain(self.after(ctx).as_deref(), &lower) - OFFER,
                    None if self.personal.contains(&lower) => 0.0,
                    None => f32::MIN,
                };
                let guess = offers.next();
                let (guess, spare) = match guess { Some((w, l)) if l > own => (Some(w), None), g => (None, g.map(|g| g.0)) };
                // "its": offer "it's", and the other way round
                let other = contractions::other_form(word).filter(|w| !self.own.hides(w));
                let mut rest = guess.into_iter().chain(other).chain(comps.by_ref()).chain(spare).chain(offers.map(|o| o.0));
                let left = rest.next();
                let right = rest.find(|w| Some(w) != left.as_ref());
                [left.map(Pick::Word), Some(middle), right.map(Pick::Word)]
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn neighbour_keys() {
        assert!(neighbours('e', 'r'));
        assert!(neighbours('e', 'd'));
        assert!(neighbours('z', 's'));       // the phones' layout: z is under s
        assert!(!neighbours('q', 'p'));
        assert!(!neighbours('a', 'a'));
    }

    #[test]
    fn distances() {
        assert_eq!(distance("teh", "the", 3.0), TRANSPOSE);
        // swapped keys beat a neighbouring-key substitution, so the frequency
        // of "what" cannot outvote the swap ("wnat" -> "want", 2026-12-20)
        assert!(distance("wnat", "want", 3.0) < distance("wnat", "what", 3.0));
        assert!(TRANSPOSE < SUB_NEAR);
        assert_eq!(distance("thr", "the", 3.0), SUB_NEAR);
        assert_eq!(distance("dont", "don't", 3.0), INDEL_APOS);
        assert_eq!(distance("hapy", "happy", 3.0), INDEL_DOUBLE);
        assert_eq!(distance("helllo", "hello", 3.0), INDEL_DOUBLE);
        assert!(distance("abcdef", "zzzzzz", 1.0) > 1.0);
    }

    #[test]
    fn near_is_the_same_as_word_by_word() {
        let l = Lexicon::parse(include_str!("../../data/words/en.txt"));
        for t in ["teh", "rigt", "oncel", "amazig", "recieve", "xqwz", "ab", "accomodation", "don't", "iwll"] {
            let chars: Vec<char> = t.chars().collect();
            let (a, max) = (chars[0], threshold(chars.len()));
            let mut got = HashMap::new();
            l.near(&chars, &Costs::new(&chars, &[]), max, |e, d| { got.insert(e.lower.to_string(), d); });
            let mut n = 0;
            for e in &l.entries {
                let c: Vec<char> = e.lower.chars().collect();
                if a != c[0] && !neighbours(a, c[0]) && c.get(1) != Some(&a) && chars.get(1) != Some(&c[0]) { continue; }
                if c.len() > chars.len() + 2 { continue; }
                let d = distance_chars(&chars, &c, max);
                if d <= max { n += 1; assert!(got.get(&*e.lower).map(|g| (g - d).abs() < 1e-4).unwrap_or(false), "{} {} {} {:?}", t, e.lower, d, got.get(&*e.lower)); }
            }
            assert!(got.len() >= n);
        }
    }

    #[test]
    fn chat_words_are_known() {
        // a lexicon with "oi" but no "ok", like data/words/en.txt
        let lex = Lexicon::parse("oi 10736\nokay 1428884\nlot 500\n");
        let e = Engine::new(lex, None, Personal::load(None));
        for w in ["ok", "Ok", "lol", "btw", "idk"] {
            assert!(e.is_known(w), "{} is known", w);
            assert_eq!(e.correction(w, &Context::bare(w)), None, "{} is left alone", w);
        }
        // a real typo next to them is still corrected
        assert_eq!(e.correction("okau", &Context::bare("okau")), Some("okay".to_string()));
    }

    #[test]
    fn how_sure_we_have_to_be() {
        let mut e = Engine::new(Lexicon::parse("the 90000\nright 9000\nand 50000\nany 9000\nfog 9000\ndog 9000\ntile 20\n"), None, Personal::load(None));
        let fix = |e: &Engine, w: &str| e.correction(w, &Context::bare(w));
        assert_eq!(fix(&e, "rigt").as_deref(), Some("right"), "a letter missing");
        assert_eq!(fix(&e, "rog"), None, "fog or dog?");
        assert_eq!(fix(&e, "tikf"), None, "nothing common is near");
        // three times the same slip is still a slip, a name is learned
        for _ in 0..5 { e.learn(None, "rihgt"); e.learn(None, "zubin"); }
        assert!(!e.personal.contains("rihgt") && e.personal.contains("zubin"));
        // it stands there once: maybe we missed it. Twice: it is meant
        let after = |before: &str| e.correction("rigt", &Context { before: Some(before), ..Context::bare("rigt") });
        assert_eq!(after("a rigt ").as_deref(), Some("right"));
        assert_eq!(after("a rigt is no rigt but a "), None);
    }

    #[test]
    fn names_stay_and_nothing_turns_rude() {
        let mut lex = Lexicon::parse(include_str!("../../data/words/en.txt"));
        lex.add_rarer(include_str!("../../data/words/more.txt"));
        let e = Engine::new(lex, None, Personal::load(None));
        let ctx = |w| Context { prev: Some("the".into()), ..Context::bare(w) };
        for w in "bday yass thanx yeet stan welp tdy broo sumit parth aamir bua behen akka gaon sach padta sakte chakkar shillong dadar quickshell syncthing wireplumber reddy garg mishra chatterjee kdeconnect gunicorn alacritty shellcheck kmail".split(' ') {
            assert_eq!(e.correction(w, &ctx(w)), None, "{}", w);
        }
        for w in "shti shjt fuxk fcuk bitvh asd dixk cuny shut duck ship".split(' ') {
            let c = e.correction(w, &ctx(w));
            assert!(!c.iter().flat_map(|c| c.split(' ')).any(|c| rude(&c.to_lowercase())), "{} -> {:?}", w, c);
        }
        for w in ["shit", "fucking", "ass"] { assert_eq!(e.correction(w, &ctx(w)), None); }
        for w in ["assist", "class", "cocktail", "title", "analysis", "scrape", "grape", "cumin"] { assert!(!rude(w), "{}", w); }
    }

    #[test]
    fn the_strip_offers_what_may_have_been_meant() {
        let e = Engine::new(Lexicon::parse("the 90000\nfor 40000\nfit 900\nfitting 90\nfitted 80\ndog 9000\nfog 60\nfoggy 9\nfogs 8\nEmma 900\n"), None, Personal::load(None));
        let on = |w: &str| e.strip(w, &Context::bare(w), true).iter().flatten().filter_map(|p| match p { Pick::Word(w) | Pick::Verbatim(w) => Some(w.clone()), _ => None }).collect::<Vec<_>>();
        // a word, but a far more common one is a key away: both
        assert!(on("fog").contains(&"dog".to_string()) && on("fog").contains(&"fog".to_string()), "{:?}", on("fog"));
        // common itself: longer words
        assert_eq!(on("fit"), ["fitting", "fit", "fitted"]);
        // a name is offered, but Space does not make it
        assert!(on("rmma").contains(&"Emma".to_string()), "{:?}", on("rmma"));
        assert_eq!(e.correction("rmma", &Context::bare("rmma")), None);
    }

    #[test]
    fn a_letter_left_out() {
        let mut lex = Lexicon::parse(include_str!("../../data/words/en.txt"));
        lex.add_rarer(include_str!("../../data/words/more.txt"));
        let mut e = Engine::new(lex, None, Personal::load(None));
        for (typed, want) in [("gardn", "garden"), ("mornng", "morning"), ("windw", "window"), ("tomorow", "tomorrow"), ("brothr", "brother"), ("hosptal", "hospital"), ("hav", "have"), ("kitchn", "kitchen"), ("willl", "will")] {
            let taps = vec![Some((0.0, 0.0)); typed.len()];
            assert_eq!(e.correction(typed, &Context { taps: &taps, ..Context::bare(typed) }).as_deref(), Some(want));
        }
        // names, short forms, long drawn words: as typed
        for w in "asap approx yesss brooo bjorn tetris grissom nvm jk imho".split(' ') { assert_eq!(e.correction(w, &Context::bare(w)), None, "{}", w); }
        // what the owner writes
        for w in ["gardn", "kitchn"] { e.personal.add(w); assert_eq!(e.correction(w, &Context::bare(w)), None, "{}", w); }
    }

    #[test]
    fn a_wrong_key_hit_in_its_middle() {
        let mut e = Engine::new(Lexicon::parse("the 90000\nwinter 900\nletter 900\ngarden 900\n"), None, Personal::load(None));
        for (typed, want) in [("qinter", "winter"), ("lettwr", "letter"), ("gardeb", "garden"), ("harden", "garden")] {
            let taps = vec![Some((0.0, 0.0)); typed.len()];
            assert_eq!(e.correction(typed, &Context { taps: &taps, ..Context::bare(typed) }).as_deref(), Some(want));
            assert_eq!(e.correction(typed, &Context { taps: &taps, prev: Some(START.into()), ..Context::bare(typed) }).as_deref(), Some(want));
        }
        e.personal.add("harden");
        assert_eq!(e.correction("harden", &Context::bare("harden")), None);
    }

    #[test]
    fn hindi_in_english_letters_stays() {
        let mut lex = Lexicon::parse(include_str!("../../data/words/en.txt"));
        lex.add_rarer(include_str!("../../data/words/more.txt"));
        let e = Engine::new(lex, None, Personal::load(None));
        for w in "theek thik amma appa suno beti haan arre hain nahin nahi accha acha kya kaise yaar bhai didi chalo bas matlab hmmm ohh alag bahut thoda jaldi kal aaj".split(' ') {
            assert_eq!(e.correction(w, &Context { prev: Some("the".into()), ..Context::bare(w) }), None, "{}", w);
        }
    }

    #[test]
    fn a_lost_space() {
        let mut e = Engine::new(Lexicon::parse("the 90000\nin 40000\ncat 900\nhouse 800\nfile 300\nsystem 300\n"), None, Personal::load(None));
        e.pairs = Pairs::parse("in 40000 the 12000\nthe 90000 cat 90 house 80\n".into());
        let fix = |e: &Engine, w: &str, taps: &[Option<Tap>]| e.correction(w, &Context { taps, ..Context::bare(w) });
        assert_eq!(fix(&e, "inthe", &[]).as_deref(), Some("in the"));
        assert_eq!(fix(&e, "Thehouse", &[]).as_deref(), Some("The house"));
        let mut taps = [Some((0.0, 0.0)); 7];
        assert_eq!(fix(&e, "thevcat", &taps), None, "the V was meant");
        taps[3] = Some((0.1, 0.42));
        assert_eq!(fix(&e, "thevcat", &taps).as_deref(), Some("the cat"), "hit at its bottom edge");
        assert_eq!(fix(&e, "alot", &[]), None, "nothing known about it here");
        e.personal.words.insert("inthe".into());
        assert_eq!(fix(&e, "inthe", &[]), None, "the owner's word");
    }

    #[test]
    fn letters_that_come_next() {
        let mut e = Engine::new(Lexicon::parse("the 900\nthey 80\nthree 15\ndon't 50\nword 5\n"), None, Personal::load(None));
        let at = |n: &aim::Next, c: char| n[c as usize - 'a' as usize];
        let n = e.next_letters("Th", None).unwrap();
        assert!(at(&n, 'e') > 0.85 && at(&n, 'r') < 0.05 && at(&n, 'q') > 0.0, "{:?}", n);
        assert!((n.iter().sum::<f32>() - 1.0).abs() < 1e-3);
        assert!(at(&e.next_letters("don", None).unwrap(), 't') > 0.85, "past the apostrophe");
        assert!(at(&e.next_letters("", None).unwrap(), 't') > 0.5);
        assert!(e.next_letters("xq", None).is_none());
        e.pairs = Pairs::parse("my 400 word 390\n".into());
        assert!(at(&e.next_letters("", Some("my")).unwrap(), 'w') > 0.5, "what follows the word before");
        e.personal.words.insert("thranduil".into());
        assert!(at(&e.next_letters("th", None).unwrap(), 'r') > 0.15, "the owner's own word");
    }

    #[test]
    fn a_taught_word_can_be_forgotten() {
        let p = std::env::temp_dir().join(format!("squeek-personal-{}", std::process::id()));
        fs::write(&p, "Kubectl\nqwop\nzsh\n").unwrap();
        let mut e = Engine::new(Lexicon::parse("the 900\n"), None, Personal::load(Some(p.clone())));
        assert!(e.is_taught("qwop") && !e.is_taught("the"));
        e.personal.remove("Qwop");
        assert!(!e.is_taught("qwop") && e.is_taught("kubectl"));
        assert_eq!(fs::read_to_string(&p).unwrap(), "Kubectl\nzsh\n");
        fs::remove_file(&p).unwrap();
    }

    #[test]
    fn british_spellings_and_triple_l_typos() {
        let mut lex = Lexicon::parse(include_str!("../../data/words/en.txt"));
        lex.add_rarer(include_str!("../../data/words/more.txt"));
        let e = Engine::new(lex, None, Personal::load(None));
        // British words stay intact
        for w in ["optimise", "optimisation", "summarise", "initialise", "normalise",
                  "synchronise", "customise", "labelling", "signalled", "fibre", "pretence",
                  "enrol", "enrolment", "fulfil", "instil", "woollen", "sceptic", "storey",
                  "mould", "focussed", "focussing", "benefitted", "programme", "practise", "licence"] {
            assert!(e.is_known(w), "{} should be known", w);
            assert_eq!(e.correction(w, &Context::bare(w)), None, "{} should stay", w);
        }
        // Typos of British words mend to British, not American
        for (typed, want) in [("opitmise", "optimise"), ("coluor", "colour"), ("favuorite", "favourite"),
                              ("behaviuor", "behaviour"), ("orgnaise", "organise"), ("recgonise", "recognise"),
                              ("initalise", "initialise"), ("normlaise", "normalise"), ("synchronse", "synchronise")] {
            assert_eq!(e.correction(typed, &Context::bare(typed)).as_deref(), Some(want), "{} -> {}", typed, want);
        }
        // Triple-l and double-m typos must not be treated as valid British spellings
        for (typed, want) in [("tellling", "telling"), ("callled", "called"), ("comme", "come")] {
            assert!(!e.is_known(typed), "{} must not be known", typed);
            assert_eq!(e.correction(typed, &Context::bare(typed)).as_deref(), Some(want), "{} -> {}", typed, want);
        }
    }

    #[test]
    fn casing() {
        assert_eq!(apply_case("Teh", "the"), "The");
        assert_eq!(apply_case("teh", "the"), "the");
        assert_eq!(apply_case("i", "I"), "I");
        assert_eq!(apply_case("Dont", "don't"), "Don't");
    }
}
