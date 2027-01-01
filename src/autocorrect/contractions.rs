/*! Contractions typed without the apostrophe, and the standalone "i".
 *
 * Three groups:
 *  - PLAIN: spellings that are not words anybody means ("dont", "im").
 *    Space or punctuation corrects them like any typo.
 *  - AMBIGUOUS: both spellings are words ("its", "lets", "well"). The strip
 *    offers the other one. Space changes them only with the *next* word in
 *    hand, and only for the pairs in RULES ("its a", "so well see").
 *  - "wont": won't, unless the word before makes it the noun or adjective
 *    ("as was his wont").
 *
 * RULES came from counting contracted against plain spellings in about
 * 290,000 sentences (mobile-os docs/problems/2026-12-22-osk-contractions.md).
 * Words that also follow the possessive ("its possible values", "its only
 * user", "its very own") are left out on purpose, however common "it's" is
 * before them.
 */

use super::engine::{apply_case, is_word_char};
use super::split_tail;

/// Always the contraction
const PLAIN: &[(&str, &str)] = &[
    ("im", "I'm"), ("ive", "I've"),
    ("cant", "can't"), ("dont", "don't"), ("didnt", "didn't"), ("doesnt", "doesn't"),
    ("isnt", "isn't"), ("arent", "aren't"), ("wasnt", "wasn't"), ("werent", "weren't"),
    ("havent", "haven't"), ("hasnt", "hasn't"), ("hadnt", "hadn't"), ("couldnt", "couldn't"),
    ("wouldnt", "wouldn't"), ("shouldnt", "shouldn't"), ("mustnt", "mustn't"),
    ("neednt", "needn't"), ("mightnt", "mightn't"), ("shant", "shan't"), ("aint", "ain't"),
    ("youre", "you're"), ("youve", "you've"), ("youll", "you'll"), ("youd", "you'd"),
    ("theyre", "they're"), ("theyve", "they've"), ("theyll", "they'll"), ("theyd", "they'd"),
    ("weve", "we've"), ("hes", "he's"), ("hed", "he'd"), ("shes", "she's"),
    ("itll", "it'll"), ("itd", "it'd"), ("thats", "that's"), ("thatll", "that'll"),
    ("thatd", "that'd"), ("whats", "what's"), ("whos", "who's"), ("wholl", "who'll"),
    ("whod", "who'd"), ("theres", "there's"), ("therell", "there'll"), ("heres", "here's"),
    ("wheres", "where's"), ("whens", "when's"), ("hows", "how's"), ("howd", "how'd"),
    ("couldve", "could've"), ("wouldve", "would've"), ("shouldve", "should've"),
    ("mightve", "might've"), ("mustve", "must've"),
    ("yall", "y'all"), ("cmon", "c'mon"), ("oclock", "o'clock"), ("maam", "ma'am"),
];

/// Both spellings are words. ("whore"/"who're" is left out: never offer it.)
const AMBIGUOUS: &[(&str, &str)] = &[
    ("its", "it's"), ("lets", "let's"), ("well", "we'll"), ("were", "we're"),
    ("ill", "I'll"), ("id", "I'd"), ("wont", "won't"), ("hell", "he'll"),
    ("shell", "she'll"), ("wed", "we'd"), ("shed", "she'd"),
];

/// Words before "wont" that make it the real word
const WONT_BEFORE: &[&str] = &[
    "my", "your", "his", "her", "its", "our", "their", "is", "are", "was", "were", "been", "be", "am",
];

/// What stands before the ambiguous word
const START: &str = "^";
const COMMA: &str = ",";

struct Rule {
    word: &'static str,
    /// allowed before it (START, COMMA or a word); empty: anything
    before: &'static [&'static str],
    next: &'static [&'static str],
}

const RULES: &[Rule] = &[
    Rule { word: "its", before: &[], next: &[
        "a", "an", "the", "not", "just", "been", "also", "still", "all", "too", "so", "really",
        "actually", "always", "never", "probably", "going", "gonna", "getting", "quite", "ok",
        "okay", "because", "like", "that", "what", "me", "you", "my", "your", "his", "our",
        "this", "here", "there", "about", "for", "from",
    ] },
    Rule { word: "lets",
        before: &[START, COMMA, "so", "then", "now", "ok", "okay", "please", "hey", "well",
                  "yeah", "yes", "no", "alright", "maybe", "instead", "first"],
        next: &["go", "see", "do", "get", "try", "just", "not", "be", "make", "take", "start",
                "talk", "have", "say", "keep", "hope", "look", "meet", "eat", "call", "move",
                "use", "find", "play", "watch", "wait", "leave", "run", "work", "stop", "check",
                "add", "put", "give", "ask", "think", "plan", "figure", "head", "grab", "order",
                "book", "finish", "begin", "change", "switch", "fix", "discuss", "chat", "catch",
                "focus", "continue", "pretend", "assume", "remember", "hang", "skip", "celebrate",
                "drink", "walk", "drive", "buy", "cook", "drop", "remove", "also"] },
    // never at a sentence start: "Well see for yourself", "Well be careful"
    Rule { word: "well",
        before: &["so", "if", "when", "then", "because", "but", "and", "think", "hope", "guess",
                  "maybe", "tomorrow", "tonight", "later"],
        next: &["be", "have", "need", "see", "get", "go", "take", "make", "call", "let", "try",
                "leave", "meet", "send", "talk", "find", "figure"] },
    // not after a comma, "and" or "but": "tried, but were not used"
    Rule { word: "were",
        before: &[START, "so", "if", "because", "since", "when", "think", "hope", "guess"],
        next: &["going", "gonna", "not", "doing", "trying", "getting", "looking", "having",
                "almost", "still", "just", "really", "leaving", "coming", "meeting", "running",
                "waiting"] },
    Rule { word: "ill",
        before: &[START, COMMA, "so", "but", "then", "think", "ok", "okay", "because", "when",
                  "maybe", "yeah", "yes", "no", "sure", "tomorrow", "later", "guess", "if"],
        next: &["be", "have", "see", "do", "get", "go", "take", "let", "make", "call", "send",
                "come", "try", "give", "tell", "ask", "check", "just", "probably", "never",
                "always", "also", "leave", "need", "meet", "text", "wait", "bring", "pay",
                "find", "think", "look", "start", "stop", "keep", "put", "add", "use", "show",
                "buy", "pick", "grab", "finish", "join", "read", "write", "talk", "explain",
                "fix", "update", "reply"] },
    // "the old and ill have to wait"
    Rule { word: "ill", before: &["and"], next: &[
        "be", "see", "call", "send", "let", "tell", "text", "try", "give", "check", "ask",
        "bring", "make", "take", "meet"] },
    Rule { word: "id",
        before: &[START, COMMA, "so", "and", "but", "then", "think", "if", "because", "maybe",
                  "ok", "okay", "yeah", "yes", "no", "honestly"],
        next: &["like", "love", "rather", "say", "prefer", "appreciate", "suggest", "recommend",
                "hate", "guess"] },
    Rule { word: "id", before: &["think", "maybe", "guess"], next: &["be", "have", "never", "probably"] },
    Rule { word: "hell",
        before: &[START, "so", "and", "but", "think", "if", "because", "maybe", "hope", "says",
                  "said", "guess"],
        next: &["be"] },
    Rule { word: "shell",
        before: &["so", "think", "because", "maybe", "hope", "says", "said", "guess"],
        next: &["be"] },
];

fn lookup(table: &'static [(&'static str, &'static str)], lower: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == lower).map(|(_, c)| *c)
}

/// The last word of `before`, lower case ("" when it does not end in a word
/// and spaces)
fn last_word(before: &str) -> String {
    split_tail(before.trim_end_matches(' ')).0.to_lowercase()
}

/// What Space or punctuation turns `lower` into, whatever the next word is
pub fn plain(lower: &str, before: Option<&str>) -> Option<&'static str> {
    if lower == "wont" {
        let real = before.map(|b| WONT_BEFORE.contains(&last_word(b).as_str())).unwrap_or(false);
        return if real { None } else { lookup(AMBIGUOUS, lower) };
    }
    lookup(PLAIN, lower)
}

/// "i" and what it contracts to: always a capital, however often it is typed
pub fn is_first_person(lower: &str) -> bool {
    matches!(lower, "i" | "i'm" | "i'll" | "i've" | "i'd")
}

/// Corrections made here are about spelling, not about words the owner may
/// have made up: they apply to a word typed twice, and undoing one does not
/// teach the word for good.
pub fn is_ours(lower: &str) -> bool {
    is_first_person(lower) || lower == "wont" || lookup(PLAIN, lower).is_some()
}

/// The other spelling, for the strip: its <-> it's, dont -> don't
pub fn other_form(word: &str) -> Option<String> {
    let lower = word.to_lowercase();
    if let Some(c) = lookup(AMBIGUOUS, &lower).or_else(|| lookup(PLAIN, &lower)) {
        return Some(apply_case(word, c));
    }
    AMBIGUOUS.iter().find(|(_, c)| c.to_lowercase() == lower).map(|(k, c)| {
        // the capital of "I'll" says nothing about "ill"
        if c.starts_with('I') { k.to_string() } else { apply_case(word, k) }
    })
}

/// Words an "I" can end a sentence after ("so do I."), and never an "i.e."
const BEFORE_LAST_I: &[&str] = &["do", "did", "am", "was", "will", "would", "can", "could", "should", "shall", "may", "might", "must", "have", "had", "than", "as"];

/// Does `text` end with such a word and an "i"?
pub fn ends_with_i(text: &str) -> bool {
    text.strip_suffix(" i").map(|t| BEFORE_LAST_I.contains(&last_word(t).to_lowercase().as_str())).unwrap_or(false)
}

/// Space after the word that follows an ambiguous one. `text` is the text
/// before the cursor (without the Space). Returns (what to replace at its
/// end, the replacement): ("its a", "it's a").
/// Also "i." once a space shows that it was not the start of "i.e.".
pub fn with_next_word(text: &str) -> Option<(String, String)> {
    let (word, token) = split_tail(text);
    let head = text.strip_suffix(token)?.strip_suffix(' ')?;
    if token == "i." {
        // "i. first item" is a list
        return if head.ends_with(is_word_char) { Some(("i.".into(), "I.".into())) } else { None };
    }
    if word.is_empty() || word != token { return None; }
    let (first, first_token) = split_tail(head);
    if first.is_empty() || first != first_token { return None; }
    let lower = first.to_lowercase();
    if first.chars().skip(1).any(char::is_uppercase) { return None; }
    let contraction = lookup(AMBIGUOUS, &lower)?;
    let next = word.to_lowercase();
    let left = head.strip_suffix(first)?;
    let left = left.trim_end_matches(' ');
    let before = match left.chars().last() {
        None | Some('\n') | Some('.') | Some('!') | Some('?') => START.to_string(),
        Some(',') => COMMA.to_string(),
        _ => last_word(left),
    };
    let clear = RULES.iter().any(|r| r.word == lower
        && r.next.contains(&next.as_str())
        && (r.before.is_empty() || r.before.contains(&before.as_str())));
    if !clear { return None; }
    Some((format!("{} {}", first, word), format!("{} {}", apply_case(first, contraction), word)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(text: &str) -> Option<String> { with_next_word(text).map(|(_, r)| r) }

    #[test]
    fn next_word_makes_it_clear() {
        assert_eq!(with_next_word("I think its a"), Some(("its a".into(), "it's a".into())));
        assert_eq!(next("Its not").as_deref(), Some("It's not"));
        assert_eq!(next("lets go").as_deref(), Some("let's go"));
        assert_eq!(next("Sure. Lets see").as_deref(), Some("Let's see"));
        assert_eq!(next("ok, lets try").as_deref(), Some("let's try"));
        assert_eq!(next("so well see").as_deref(), Some("we'll see"));
        assert_eq!(next("i think were going").as_deref(), Some("we're going"));
        assert_eq!(next("Ill be").as_deref(), Some("I'll be"));
        assert_eq!(next("ok ill call").as_deref(), Some("I'll call"));
        assert_eq!(next("but id like").as_deref(), Some("I'd like"));
        assert_eq!(next("i think shell be").as_deref(), Some("she'll be"));
    }

    #[test]
    fn an_i_that_ends_a_sentence() {
        for t in ["so do i", "Taller than i", "ok\nSo am i"] { assert!(ends_with_i(t), "{}", t); }
        for t in ["some tools i", "tools, i", "i", "do hi", "undo i"] { assert!(!ends_with_i(t), "{}", t); }
    }

    #[test]
    fn valid_words_stay() {
        for t in ["its own", "its possible", "its only", "its very", "The dog wagged its tail",
                  "it lets go", "this lets you", "Lets you", "opens and lets go",
                  "Well be", "Well see", "as well be", "may well have", "well done",
                  "they were going", "that were not", "but were not", ", were not", "Were you",
                  "he was ill but", "the old and ill have", "seriously ill just",
                  "the id like", "user id have", "all hell be", "the shell be",
                  "it's a", "let's go", "ITS a", "x.its a", "its  a", "its\na"] {
            assert_eq!(next(t), None, "{:?}", t);
        }
    }

    #[test]
    fn i_before_a_full_stop() {
        assert_eq!(with_next_word("so do i."), Some(("i.".into(), "I.".into())));
        assert_eq!(next("i."), None, "a list item");
        assert_eq!(next("one. i."), None);
        assert_eq!(next("that is, i.e."), None);
    }

    #[test]
    fn wont() {
        assert_eq!(plain("wont", Some("it ")), Some("won't"));
        assert_eq!(plain("wont", None), Some("won't"));
        assert_eq!(plain("wont", Some("as was his ")), None);
        assert_eq!(plain("wont", Some("he is ")), None);
    }

    #[test]
    fn other_forms() {
        assert_eq!(other_form("its").as_deref(), Some("it's"));
        assert_eq!(other_form("Its").as_deref(), Some("It's"));
        assert_eq!(other_form("It's").as_deref(), Some("Its"));
        assert_eq!(other_form("ill").as_deref(), Some("I'll"));
        assert_eq!(other_form("I'll").as_deref(), Some("ill"));
        assert_eq!(other_form("dont").as_deref(), Some("don't"));
        assert_eq!(other_form("hello"), None);
    }
}
