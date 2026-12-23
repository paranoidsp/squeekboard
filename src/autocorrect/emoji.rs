/*! The emoji for a word, offered on the right of the strip. Few and plain:
 * a word is here only if most people would mean that picture by it. */

/// Lower case; several words for one picture on one line
const LIST: &[(&str, &str)] = &[
    ("love heart", "❤️"), ("lol haha hahaha lmao", "😂"), ("rofl", "🤣"), ("happy smile yay", "😊"), ("grin", "😁"),
    ("sad", "😢"), ("cry crying", "😭"), ("angry mad", "😠"), ("furious", "😡"), ("wow omg", "😮"), ("shocked", "😱"), ("cool", "😎"),
    ("wink", "😉"), ("kiss", "😘"), ("hug hugs", "🤗"), ("thinking hmm", "🤔"), ("shrug", "🤷"), ("facepalm", "🤦"), ("sleepy sleep", "😴"), ("tired", "😩"),
    ("sick", "🤒"), ("crazy", "🤪"), ("nerd", "🤓"), ("blush", "☺️"), ("sorry", "🙏"), ("please", "🥺"), ("thanks thank", "🙏"), ("ok okay", "👌"),
    ("yes", "👍"), ("hello hi hey bye", "👋"), ("clap bravo", "👏"), ("strong muscle gym", "💪"), ("pray", "🙏"), ("luck lucky", "🍀"), ("deal handshake", "🤝"), ("perfect", "💯"),
    ("fire lit", "🔥"), ("star", "⭐"), ("sparkle sparkles shiny", "✨"), ("boom explosion", "💥"), ("idea", "💡"), ("money", "💰"), ("party congrats congratulations celebrate", "🎉"), ("birthday", "🎂"), ("gift present", "🎁"), ("balloon", "🎈"),
    ("christmas", "🎄"), ("santa", "🎅"), ("halloween pumpkin", "🎃"), ("ghost", "👻"), ("skull dead", "💀"), ("poop", "💩"), ("robot", "🤖"), ("alien", "👽"), ("king queen crown", "👑"), ("baby", "👶"), ("eyes", "👀"), ("brain", "🧠"),
    ("dog puppy", "🐶"), ("cat kitten", "🐱"), ("mouse", "🐭"), ("rabbit bunny", "🐰"), ("fox", "🦊"), ("bear", "🐻"), ("panda", "🐼"), ("tiger", "🐯"), ("lion", "🦁"), ("cow", "🐮"), ("pig", "🐷"), ("frog", "🐸"), ("monkey", "🐵"), ("chicken", "🐔"), ("penguin", "🐧"),
    ("bird", "🐦"), ("duck", "🦆"), ("owl", "🦉"), ("horse", "🐴"), ("unicorn", "🦄"), ("bee", "🐝"), ("butterfly", "🦋"), ("snail", "🐌"), ("turtle", "🐢"), ("snake", "🐍"), ("fish", "🐟"), ("shark", "🦈"), ("whale", "🐳"), ("dolphin", "🐬"), ("octopus", "🐙"), ("elephant", "🐘"), ("dragon", "🐉"),
    ("flower flowers", "🌸"), ("rose", "🌹"), ("tree", "🌳"), ("plant", "🌱"), ("cactus", "🌵"), ("sun sunny", "☀️"), ("moon", "🌙"), ("rain raining", "🌧️"), ("umbrella", "☔"), ("rainbow", "🌈"), ("snow snowing", "❄️"), ("snowman", "⛄"), ("lightning", "⚡"), ("cloud cloudy", "☁️"), ("ocean wave", "🌊"), ("beach", "🏖️"), ("mountain mountains", "⛰️"), ("earth world", "🌍"),
    ("apple", "🍎"), ("banana", "🍌"), ("orange", "🍊"), ("lemon", "🍋"), ("strawberry", "🍓"), ("grapes", "🍇"), ("watermelon", "🍉"), ("mango", "🥭"), ("pineapple", "🍍"), ("coconut", "🥥"), ("avocado", "🥑"), ("tomato", "🍅"), ("carrot", "🥕"), ("corn", "🌽"), ("bread", "🍞"), ("cheese", "🧀"), ("egg eggs", "🥚"),
    ("pizza", "🍕"), ("burger", "🍔"), ("fries", "🍟"), ("taco tacos", "🌮"), ("sandwich", "🥪"), ("salad", "🥗"), ("pasta spaghetti", "🍝"), ("noodles ramen", "🍜"), ("sushi", "🍣"), ("rice", "🍚"), ("curry", "🍛"), ("popcorn", "🍿"), ("cake", "🍰"), ("cookie cookies", "🍪"), ("chocolate", "🍫"), ("icecream", "🍦"), ("donut doughnut", "🍩"),
    ("coffee", "☕"), ("tea", "🍵"), ("beer", "🍺"), ("cheers", "🍻"), ("wine", "🍷"), ("milk", "🥛"), ("cocktail", "🍸"),
    ("car", "🚗"), ("taxi", "🚕"), ("bus", "🚌"), ("train", "🚆"), ("bike bicycle", "🚲"), ("plane flight airport", "✈️"), ("rocket", "🚀"), ("ship", "🚢"), ("home house", "🏠"), ("office", "🏢"), ("hospital", "🏥"), ("school", "🏫"), ("hotel", "🏨"), ("map", "🗺️"),
    ("football soccer", "⚽"), ("basketball", "🏀"), ("cricket", "🏏"), ("tennis", "🎾"), ("trophy winner", "🏆"), ("medal", "🏅"), ("run running", "🏃"), ("swimming", "🏊"), ("dance dancing", "💃"), ("game gaming", "🎮"), ("music song", "🎵"), ("guitar", "🎸"), ("piano", "🎹"), ("movie film", "🎬"), ("camera photo", "📷"), ("art paint", "🎨"),
    ("phone", "📱"), ("laptop", "💻"), ("email", "📧"), ("book", "📖"), ("books", "📚"), ("calendar", "📅"), ("clock", "🕐"), ("alarm", "⏰"), ("lock", "🔒"), ("key", "🔑"), ("bug", "🐛"), ("warning", "⚠️"), ("done", "✅"), ("wrong", "❌"), ("question", "❓"),
];

pub fn for_word(word: &str) -> Option<&'static str> {
    // (short of the longest word here, and nothing to allocate for the rest)
    if word.len() < 2 || word.len() > 15 { return None; }
    LIST.iter().find(|(words, _)| words.split(' ').any(|w| w.eq_ignore_ascii_case(word))).map(|(_, e)| *e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_have_their_picture() {
        assert_eq!(for_word("pizza"), Some("🍕"));
        assert_eq!(for_word("Pizza"), Some("🍕"));
        assert_eq!(for_word("LOL"), Some("😂"));
        assert_eq!(for_word("piz"), None);
        assert_eq!(for_word("the"), None);
        assert_eq!(for_word(""), None);
    }

    #[test]
    fn no_word_twice() {
        let mut all: Vec<&str> = LIST.iter().flat_map(|(w, _)| w.split(' ')).collect();
        let n = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), n);
        assert!(all.iter().all(|w| w.len() <= 15 && w.chars().all(|c| c.is_ascii_lowercase())));
    }
}
