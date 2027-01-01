/*! Autocorrect and word suggestions (squeekboard-omamobile).
 *
 * `engine` decides; `tracker` follows the word being typed and turns
 * decisions into input-method requests; the strip is drawn in panel.c.
 */

pub mod aim;
pub mod contractions;
pub mod emoji;
pub mod engine;
pub mod habits;
pub mod hunspell;
pub mod own;
pub mod pairs;
pub mod thumb;
pub mod tapped;
pub mod tracker;

use std::path::PathBuf;

use self::engine::{Engine, Lexicon, Personal, Speller};

/// Data directory for the word lists
const WORDS_DIRS: &[&str] = &["/usr/share/squeekboard/words"];

pub fn personal_path() -> Option<PathBuf> { data_file("personal-words.txt") }

fn data_file(name: &str) -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .map(|d| d.join("squeekboard").join(name))
}

fn read_lexicon(lang: &str) -> Option<String> {
    let dirs: Vec<PathBuf> = match std::env::var_os("SQUEEKBOARD_WORDS_DIR") {
        Some(d) => vec![PathBuf::from(d)],
        None => WORDS_DIRS.iter().map(PathBuf::from).collect(),
    };
    dirs.iter().filter_map(|d| std::fs::read_to_string(d.join(format!("{}.txt", lang))).ok()).next()
}

/// Logical height of the suggestion strip (panel.c draws it, state.rs adds it
/// to the panel so the keys keep their size)
pub const STRIP_HEIGHT: u32 = 44;

fn setting_on(key: &str) -> bool {
    use gio::prelude::SettingsExt;
    match gio::SettingsSchemaSource::default()
        .and_then(|src| src.lookup("sm.puri.Squeekboard", true))
    {
        Some(schema) if schema.has_key(key) => gio::Settings::new("sm.puri.Squeekboard").boolean(key),
        _ => true,
    }
}

/// The strip is shown: suggestions on, word list installed
pub fn strip_enabled() -> bool {
    std::env::var_os("SQUEEKBOARD_NO_AUTOCORRECT").is_none()
        && read_lexicon_path("en").is_some()
        && setting_on("suggestions")
}

#[no_mangle]
pub extern "C" fn squeek_suggestions_strip_height() -> u32 {
    if strip_enabled() { STRIP_HEIGHT } else { 0 }
}

fn read_lexicon_path(lang: &str) -> Option<PathBuf> {
    let dirs: Vec<PathBuf> = match std::env::var_os("SQUEEKBOARD_WORDS_DIR") {
        Some(d) => vec![PathBuf::from(d)],
        None => WORDS_DIRS.iter().map(PathBuf::from).collect(),
    };
    dirs.iter().map(|d| d.join(format!("{}.txt", lang))).find(|p| p.exists())
}

/// Loads the English engine. None if the word list is missing.
pub fn load_engine() -> Option<Engine> {
    let mut lex = Lexicon::parse(&read_lexicon("en")?);
    lex.add_rarer(&read_lexicon("more").unwrap_or_default());
    let speller = hunspell::Hunspell::find("en_US").map(|h| Box::new(h) as Box<dyn Speller>);
    if speller.is_none() {
        eprintln!("squeekboard: autocorrect: no hunspell en_US dictionary, using the word list only");
    }
    let mut e = Engine::new(lex, speller, Personal::load(personal_path()));
    e.pairs = load_pairs();
    e.triples = pairs::Pairs::parse(read_lexicon("triples").unwrap_or_default());
    e.habits = habits::Habits::load(data_file("habits.txt"));
    e.thumb = thumb::Thumb::load(data_file("thumb.txt"));
    e.own = own::Own::load(data_file("hidden-words.txt"), data_file("short-forms.txt"));
    Some(e)
}

/// Which words follow which; empty if the file is missing
fn load_pairs() -> pairs::Pairs {
    pairs::Pairs::parse(read_lexicon("pairs").unwrap_or_default())
}

/// Swipe typing's words: the same list
pub fn load_swiper() -> crate::swipe::Swiper {
    crate::swipe::Swiper::parse(&read_lexicon("en").unwrap_or_default())
}

/// The word right before the cursor, and the token (since whitespace) holding it.
/// Leading apostrophes/quotes belong to the token, not the word.
pub fn split_tail(before_cursor: &str) -> (&str, &str) {
    let token_start = before_cursor
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let token = &before_cursor[token_start..];
    let mut word_start = token.len();
    for (i, c) in token.char_indices().rev() {
        if engine::is_word_char(c) { word_start = i; } else { break; }
    }
    let mut word = &token[word_start..];
    while word.starts_with('\'') { word = &word[1..]; }
    (word, token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::engine::{Context, Pick};
    use super::tracker::{Careful, LineKey};

    #[test]
    fn tails() {
        assert_eq!(split_tail("hello wor"), ("wor", "wor"));
        assert_eq!(split_tail("see example.co"), ("co", "example.co"));
        assert_eq!(split_tail("he said 'teh"), ("teh", "'teh"));
        assert_eq!(split_tail("don't"), ("don't", "don't"));
        assert_eq!(split_tail("a "), ("", ""));
        assert_eq!(split_tail(""), ("", ""));
    }

    /// Corpus test with the real word list and hunspell.
    /// Needs SQUEEKBOARD_WORDS_DIR (default data/words) and a hunspell
    /// en_US dictionary (SQUEEKBOARD_HUNSPELL_DIR); skipped without them.
    fn real_engine() -> Option<Engine> {
        if std::env::var_os("SQUEEKBOARD_WORDS_DIR").is_none() {
            std::env::set_var("SQUEEKBOARD_WORDS_DIR", concat!(env!("CARGO_MANIFEST_DIR"), "/data/words"));
        }
        let mut lex = Lexicon::parse(&read_lexicon("en")?);
        lex.add_rarer(&read_lexicon("more").unwrap_or_default());
        let sp = hunspell::Hunspell::find("en_US")?;
        let mut e = Engine::new(lex, Some(Box::new(sp)), Personal::load(None));
        e.pairs = load_pairs();
        Some(e)
    }

    fn fix(e: &Engine, text: &str) -> Option<String> {
        let (before, tail) = match text.rfind(' ') {
            Some(i) => (&text[..i + 1], &text[i + 1..]),
            None => ("", text),
        };
        let (word, token) = split_tail(tail);
        e.correction(word, &Context { token, before: Some(before), taps: &[], own_capital: false, prev: pairs::previous(before) })
    }

    #[test]
    fn corpus() {
        let e = match real_engine() {
            Some(e) => e,
            None => { eprintln!("SKIP corpus: no dictionary"); return; }
        };
        let corpus = include_str!("../../tests/autocorrect/corpus.txt");
        let mut fails = Vec::new();
        let mut n = 0;
        for line in corpus.lines() {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') { continue; }
            let (input, expect) = line.split_once(" -> ").expect("corpus line: input -> expected|=");
            n += 1;
            let got = fix(&e, input);
            let ok = match expect {
                "=" => got.is_none(),
                exp => got.as_deref() == Some(exp),
            };
            if !ok { fails.push(format!("{:?} -> expected {} got {:?}", input, expect, got)); }
        }
        eprintln!("corpus: {}/{} ok", n - fails.len(), n);
        assert!(fails.is_empty(), "corpus failures:\n{}", fails.join("\n"));
    }

    #[test]
    fn strip_shape() {
        let e = match real_engine() { Some(e) => e, None => return };
        let s = e.strip("teh", &Context::bare("teh"), true);
        assert_eq!(s[0], Some(Pick::Verbatim("teh".into())));
        assert_eq!(s[1], Some(Pick::Word("the".into())));
        let s = e.strip("hel", &Context::bare("hel"), true);
        assert!(s.iter().flatten().any(|p| *p == Pick::Word("help".into())), "{:?}", s);
        let s = e.strip("hello", &Context::bare("hello"), true);
        assert_eq!(s[1], Some(Pick::Word("hello".into())));
    }

    #[test]
    fn personal_words_stop_corrections() {
        let mut e = match real_engine() { Some(e) => e, None => return };
        assert_eq!(e.correction("phonr", &Context::bare("phonr")).as_deref(), Some("phone"));
        e.personal.add("phonr");
        assert_eq!(e.correction("phonr", &Context::bare("phonr")), None);
    }

    /// A name no list knows, close to a common word: mended the first time.
    /// Taken back once, it stays from then on, also after a restart.
    #[test]
    fn a_name_taken_back_once_stays() {
        let mut e = match real_engine() { Some(e) => e, None => return };
        let file = std::env::temp_dir().join(format!("squeekboard-test-names-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        e.personal = Personal::load(Some(file.clone()));
        let (name, mended) = ("hasel", "hazel");
        let (line, shown) = (format!("ask {} now ", name), format!("ask {} now ", mended));
        assert_eq!(typed(&e, &line), shown, "the test needs a name that is mended");
        let mut t = super::tracker::Tracker::new();
        t.adopt("");
        let mut box_ = String::new();
        for c in format!("ask {} ", name).chars() {
            match t.on_text(&c.to_string(), &e, true, Some(box_.as_str())) {
                Some(ed) => { box_.truncate(box_.len() - ed.deleted.len()); box_.push_str(&ed.insert); },
                None => box_.push(c),
            }
        }
        assert_eq!(box_, format!("ask {} ", mended));
        let ed = t.on_erase(&mut e).expect("BackSpace takes it back");
        assert_eq!((ed.deleted.trim_end(), ed.insert.trim_end()), (mended, name));
        for w in t.take_learned() { e.personal.add(&w); }
        assert_eq!(typed(&e, &line), line);
        e.personal = Personal::load(Some(file.clone()));
        assert_eq!(typed(&e, &line), line, "after a restart");
        let capital = line.replace(name, &format!("{}{}", name[..1].to_uppercase(), &name[1..]));
        assert_eq!(typed(&e, &capital), capital);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn speed() {
        let e = match real_engine() { Some(e) => e, None => return };
        let t = std::time::Instant::now();
        for w in ["teh", "recieve", "definately", "accomodate", "thsi", "qwzx", "tommorow"] {
            let t1 = std::time::Instant::now();
            let _ = e.strip(w, &Context::bare(w), true);
            eprintln!("strip {} {:?}", w, t1.elapsed());
        }
        eprintln!("7 strips in {:?}", t.elapsed());
    }

    /// CPU time of each key as on a phone, where the place of every tap is
    /// known (without it a cache hid the cost: 1.43.1-11 candidate, 2026-12-22)
    /// cargo test --release --lib key_cost -- --ignored --nocapture
    #[test]
    #[ignore]
    fn key_cost() {
        let e = real_engine().expect("SQUEEKBOARD_HUNSPELL_DIR");
        // (the thread's CPU time; the libc crate is not a dependency)
        let cpu = || -> f64 { std::fs::read_to_string("/proc/thread-self/schedstat").unwrap().split(' ').next().unwrap().parse::<f64>().unwrap() / 1e6 };
        for line in ["ok the other people think that ", "ok squeekboardish accomodatingly "] {
            let mut t = super::tracker::Tracker::new();
            t.adopt("");
            let mut shown = String::new();
            let mut ms = vec![];
            for (i, c) in line.chars().enumerate() {
                let a = cpu();
                t.note_tap(Some((0.03 * (i % 5) as f32, -0.02)));
                match t.on_text(&c.to_string(), &e, true, Some(shown.as_str())) {
                    Some(ed) => { shown.truncate(shown.len() - ed.deleted.len()); shown.push_str(&ed.insert); },
                    None => shown.push(c),
                }
                let _ = t.strip(&e, true, Some(shown.as_str()));
                ms.push(cpu() - a);
            }
            let sum: f64 = ms.iter().sum();
            ms.sort_by(|a, b| a.total_cmp(b));
            eprintln!("{:?}: median {:.2} ms, worst {:.2} ms, all {:.0} ms", line, ms[ms.len() / 2], ms[ms.len() - 1], sum);
        }
    }

    /// Types `line` key by key into an app that reports its text at once
    fn typed(e: &Engine, line: &str) -> String {
        let mut t = super::tracker::Tracker::new();
        t.adopt("");
        let mut shown = String::new();
        for c in line.chars() {
            match t.on_text(&c.to_string(), e, true, Some(shown.as_str())) {
                Some(ed) => {
                    assert!(shown.ends_with(&ed.deleted));
                    shown.truncate(shown.len() - ed.deleted.len());
                    shown.push_str(&ed.insert);
                }
                None => shown.push(c),
            }
        }
        shown
    }

    #[test]
    fn sentences() {
        let e = match real_engine() { Some(e) => e, None => { eprintln!("SKIP sentences: no dictionary"); return; } };
        let mut fails = Vec::new();
        for line in include_str!("../../tests/autocorrect/sentences.txt").lines() {
            if line.is_empty() || line.starts_with('#') { continue; }
            let (input, expect) = line.split_once(" -> ").expect("typed -> shown|=");
            let expect = if expect == "=" { input } else { expect };
            let got = typed(&e, &format!("{} ", input));
            if got != format!("{} ", expect) { fails.push(format!("{:?} -> {:?}, expected {:?}", input, got, expect)); }
        }
        assert!(fails.is_empty(), "sentence failures:\n{}", fails.join("\n"));
    }

    /// The line in an agent's prompt: it takes DEL and letters, and tells nothing
    struct Prompt { t: super::tracker::Tracker, line: String, ms: u32 }

    impl Prompt {
        fn new() -> Prompt {
            let mut p = Prompt { t: super::tracker::Tracker::new(), line: String::new(), ms: 1000 };
            p.t.careful = Some(Careful::Agent);
            p.t.set_caps(true, true);
            p.t.two_spaces_stop = true;
            p.t.at_agent(Some(crate::front::Who::test(1)));
            p
        }
        fn put(&mut self, e: Option<super::tracker::Edit>, typed: &str) {
            match e {
                Some(e) => {
                    assert!(self.line.ends_with(&e.deleted), "{:?} takes {:?}", self.line, e.deleted);
                    self.line.truncate(self.line.len() - e.deleted.len());
                    self.line.push_str(&e.insert);
                },
                None => self.line.push_str(typed),
            }
        }
        /// "<" is BackSpace, "~" a pause of three seconds, "\n" Enter
        fn keys(&mut self, e: &mut Engine, keys: &str) -> &str {
            for c in keys.chars() {
                self.ms += if c == '\u{1}' { 3000 } else { 1200 };
                self.t.on_key_time(self.ms, false);
                let on = !self.t.hands_off();
                let before = self.t.sent_text().to_string();
                match c {
                    '\u{1}' => {},
                    '<' if on => match self.t.on_erase(e) { Some(ed) => self.put(Some(ed), ""), None => { self.line.pop(); } },
                    '<' => { self.t.on_erase_plain(); self.line.pop(); },
                    '\n' => { self.t.line_key(LineKey::Enter); self.line.clear(); },
                    c => { let ed = self.t.on_text(&c.to_string(), e, on, Some(&before)); self.put(ed, &c.to_string()); },
                }
                for w in self.t.take_learned() { e.personal.add(&w); }
                let _ = self.t.strip(e, on, Some(&before));
            }
            &self.line
        }
    }

    #[test]
    fn an_agents_prompt() {
        let mut e = match real_engine() { Some(e) => e, None => { eprintln!("SKIP: no dictionary"); return; } };
        let (mut fails, mut sentences) = (Vec::new(), true);
        for line in include_str!("../../tests/autocorrect/prompt.txt").lines() {
            if line.starts_with("# what is no word") { sentences = false; }
            if line.is_empty() || line.starts_with("# ") { continue; }
            let (input, expect) = line.split_once(" -> ").expect("typed -> shown|=");
            let expect = format!("{} ", if expect == "=" { input } else { expect });
            let got = Prompt::new().keys(&mut e, &format!("{} ", input)).to_string();
            if got != expect { fails.push(format!("{:?} -> {:?}, expected {:?}", input, got, expect)); }
            // (the same as in a message box, but for the capitals this one has not)
            if sentences && got.to_lowercase() != typed(&e, &format!("{} ", input)).to_lowercase() { fails.push(format!("{:?}: not as in a message box", input)); }
        }
        assert!(fails.is_empty(), "prompt failures:\n{}", fails.join("\n"));
    }

    /// A command for the shell stays as it is behind a "!"
    #[test]
    fn commands_in_an_agents_prompt() {
        let mut e = match real_engine() { Some(e) => e, None => return };
        for line in include_str!("../../tests/autocorrect/commands.txt").lines() {
            let line = format!("!{} ", line);
            assert_eq!(Prompt::new().keys(&mut e, &line), line);
        }
    }

    #[test]
    fn keys_of_an_agents_prompt() {
        let mut e = match real_engine() { Some(e) => e, None => return };
        let mut says = |keys: &str| Prompt::new().keys(&mut e, keys).to_string();
        // taken back, and kept from then on
        assert_eq!(says("ok wierd <"), "Ok wierd ");
        assert_eq!(says("ok seperate < and seperate "), "Ok seperate  and seperate ");
        assert_eq!(says("ok i <"), "Ok i ");
        // a new message, also after a pause; none right after a command
        assert_eq!(says("ok\nso recieve "), "So receive ");
        assert_eq!(says("ok\n\u{1}so recieve "), "So receive ");
        assert_eq!(says("/model\nso recieve "), "so receive ");
        assert_eq!(says("/model\nso\nthen "), "Then ");
        // the message goes on in the next line, a command too
        assert_eq!(says("ok \\\nso recieve "), "So receive ");
        assert_eq!(says("/ok \\\nso recieve "), "so recieve ");
        // after a pause only what came since is ours: the rest of a word is no word
        assert_eq!(says("ok reci\u{1}eve teh "), "Ok recieve the ");
        assert_eq!(says("ok \u{1}recieve teh "), "Ok receive the ");
        assert_eq!(says("ok recieve\u{1} teh "), "Ok recieve the ");
        assert_eq!(says("ok recieve \u{1}<x"), "Ok receivex", "no undo any more");
        // a command taken back
        assert_eq!(says("/<so recieve "), "so receive ");
        assert_eq!(says("a</so recieve "), "/so recieve ");
        assert_eq!(says("ok recieve <<<<<<<<<<<<<so recieve "), "so recieve ");
        // back over a space
        assert_eq!(says("ok so <<x teh "), "Ok sx the ");
        assert_eq!(says("ok \u{1}so good <<<<<x teh "), "Ok so x the ");
        assert_eq!(says("ok so\u{1} <<<x teh "), "Ok x the ");
        // two spaces, a list, a code word
        assert_eq!(says("i. first"), "I. First", "as in a message");
        assert_eq!(says("ok i.e. this "), "Ok i.e. this ");
    }

    #[test]
    fn other_keys_and_other_agents() {
        let mut e = match real_engine() { Some(e) => e, None => return };
        let mut p = Prompt::new();
        p.keys(&mut e, "ok ");
        p.t.line_key(LineKey::Moves);
        assert_eq!(p.keys(&mut e, "wierd wierd "), "Ok wierd weird ", "the cursor may stand in a word");
        p.t.line_key(LineKey::History);
        assert_eq!(p.keys(&mut e, "wierd wierd "), "Ok wierd weird wierd wierd ", "that may be a command");
        p.keys(&mut e, "\n");
        p.keys(&mut e, "/x ");
        p.t.line_key(LineKey::Moves);
        assert_eq!(p.keys(&mut e, "teh teh "), "/x teh teh ", "still one");
        p.line.clear();
        p.t.line_key(LineKey::MayClear);
        assert_eq!(p.keys(&mut e, "/teh teh "), "/teh teh ");
        p.line.clear();
        p.t.line_key(LineKey::Clears);
        assert_eq!(p.keys(&mut e, "so teh "), "so the ");
        // another agent, and back
        p.line.clear();
        p.t.at_agent(Some(crate::front::Who::test(2)));
        assert_eq!(p.keys(&mut e, "/so teh "), "/so teh ");
        p.line.clear();
        p.t.at_agent(Some(crate::front::Who::test(1)));
        assert_eq!(p.keys(&mut e, " so teh "), " so the ");
        p.line.clear();
        p.t.at_agent(Some(crate::front::Who::test(2)));
        assert_eq!(p.keys(&mut e, " so teh "), " so teh ");
        // voice typing began the line
        let mut p = Prompt::new();
        p.t.outside_text(None);
        assert_eq!(p.keys(&mut e, " so teh "), " so the ");
        let mut p = Prompt::new();
        p.t.outside_text(Some("/x"));
        p.t.outside_text(None);
        assert_eq!(p.keys(&mut e, " so teh "), " so teh ");
        // swiped: a capital, then a space of its own; taken back whole
        let mut p = Prompt::new();
        let w = |s: &str| vec![s.to_string()];
        let ed = p.t.swipe(&w("hello"), false, None, Some("")); p.put(ed, "");
        let ed = p.t.swipe(&w("there"), false, None, Some("Hello")); p.put(ed, "");
        assert_eq!(p.line, "Hello there");
        assert_eq!(p.keys(&mut e, "<"), "Hello");
        // picked from the strip
        let mut p = Prompt::new();
        p.keys(&mut e, "so wier");
        let ed = p.t.pick(&Pick::Word("weird".into()), &mut e); p.put(ed, "");
        assert_eq!(p.keys(&mut e, " and "), "So weird and ");
    }

    /// Types into an address bar that reports its text at once
    fn address(e: &Engine, line: &str) -> String {
        let mut t = super::tracker::Tracker::new();
        t.careful = Some(Careful::Address);
        t.set_caps(true, false);
        t.adopt("");
        let mut shown = String::new();
        for c in line.chars() {
            match t.on_text(&c.to_string(), e, true, Some(shown.as_str())) {
                Some(ed) => { assert!(shown.ends_with(&ed.deleted)); shown.truncate(shown.len() - ed.deleted.len()); shown.push_str(&ed.insert); },
                None => shown.push(c),
            }
        }
        shown
    }

    #[test]
    fn an_address_bar() {
        let mut e = match real_engine() { Some(e) => e, None => return };
        for line in include_str!("../../tests/autocorrect/addresses.txt").lines() {
            assert_eq!(address(&e, line), line);
            assert_eq!(address(&e, &format!("{} ", line)), format!("{} ", line));
        }
        assert_eq!(address(&e, "wether"), "wether", "one word may be a host");
        assert_eq!(address(&e, "recieve mail "), "Receive mail ");
        assert_eq!(address(&e, "weather in teh city "), "Weather in the city ");
        assert_eq!(address(&e, "i cant see teh moon "), "I can't see the moon ");
        assert_eq!(address(&e, "github.com teh docs "), "github.com the docs ");
        assert_eq!(address(&e, "what is teh, realy? "), "What is the, really? ");
        e.personal.add("gh");
        assert_eq!(address(&e, "gh teh "), "gh the ", "a short word of the owner's");
    }

    /// Types every line of a text file through the tracker, into an app that
    /// reports fresh text, and writes what comes out next to it. For
    /// measuring a change on real text:
    /// SQUEEKBOARD_REPLAY=in.txt cargo test --release --lib replay_text -- --ignored
    /// (writes in.txt.out)
    #[test]
    #[ignore]
    fn replay_text() {
        let path = std::env::var("SQUEEKBOARD_REPLAY").expect("SQUEEKBOARD_REPLAY=<file>");
        let e = real_engine().expect("dictionary");
        let mut out = String::new();
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            out.push_str(&typed(&e, line));
            out.push('\n');
        }
        std::fs::write(path + ".out", out).unwrap();
    }
}
