//! The English word list and common misspellings the spell check uses
//! (spell.rs): words not in the list are underlined, and a listed
//! misspelling suggests its word first. (It once also fixed typos as you
//! typed; that was taken out.)
//!
//! The word list is made from the SCOWL en_US Hunspell dictionary (see
//! `assets/words-LICENSE.txt`).

use std::collections::HashSet;
use std::sync::OnceLock;

static WORD_LIST: &str = include_str!("../assets/words.txt");

pub(crate) fn words() -> &'static HashSet<&'static str> {
    static WORDS: OnceLock<HashSet<&'static str>> = OnceLock::new();
    WORDS.get_or_init(|| WORD_LIST.lines().collect())
}

/// Loads the word list ahead of the first finished word.
pub fn warm() {
    std::thread::spawn(|| {
        words();
    });
}

/// Keys next to `c` on a QWERTY keyboard.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub(crate) fn neighbours(c: u8) -> &'static [u8] {
    match c {
        b'q' => b"wa",
        b'w' => b"qeas",
        b'e' => b"wrsd",
        b'r' => b"etdf",
        b't' => b"ryfg",
        b'y' => b"tugh",
        b'u' => b"yihj",
        b'i' => b"uojk",
        b'o' => b"ipkl",
        b'p' => b"ol",
        b'a' => b"qwsz",
        b's' => b"weadzx",
        b'd' => b"ersfxc",
        b'f' => b"rtdgcv",
        b'g' => b"tyfhvb",
        b'h' => b"yugjbn",
        b'j' => b"uihknm",
        b'k' => b"iojlm",
        b'l' => b"opk",
        b'z' => b"asx",
        b'x' => b"zsdc",
        b'c' => b"xdfv",
        b'v' => b"cfgb",
        b'b' => b"vghn",
        b'n' => b"bhjm",
        b'm' => b"njk",
        _ => b"",
    }
}

/// The fix listed for a common misspelling (lowercase).
#[cfg_attr(target_os = "android", allow(dead_code))]
pub(crate) fn listed_fix(word: &str) -> Option<&'static str> {
    FIXES
        .binary_search_by(|(w, _)| w.cmp(&word))
        .ok()
        .map(|i| FIXES[i].1)
}

/// Whether a word is the right spelling of a listed misspelling (the list
/// has contractions the word list lacks, like "doesn't").
pub(crate) fn is_fix_target(word: &str) -> bool {
    FIXES
        .iter()
        .any(|(_, right)| right.eq_ignore_ascii_case(word))
}

/// Misspelling → word, sorted by misspelling (checked by a test).
const FIXES: &[(&str, &str)] = &[
    ("abotu", "about"),
    ("abscence", "absence"),
    ("accidently", "accidentally"),
    ("accomodate", "accommodate"),
    ("acheive", "achieve"),
    ("acknowlege", "acknowledge"),
    ("acording", "according"),
    ("acros", "across"),
    ("actualy", "actually"),
    ("adn", "and"),
    ("adress", "address"),
    ("agian", "again"),
    ("agred", "agreed"),
    ("alot", "a lot"),
    ("alraedy", "already"),
    ("alredy", "already"),
    ("alwasy", "always"),
    ("alwyas", "always"),
    ("amke", "make"),
    ("anohter", "another"),
    ("anwser", "answer"),
    ("apparantly", "apparently"),
    ("appearence", "appearance"),
    ("arent", "aren't"),
    ("arguement", "argument"),
    ("atleast", "at least"),
    ("awsome", "awesome"),
    ("basicly", "basically"),
    ("beacuse", "because"),
    ("becasue", "because"),
    ("becaus", "because"),
    ("becuase", "because"),
    ("becuse", "because"),
    ("befor", "before"),
    ("begining", "beginning"),
    ("beleive", "believe"),
    ("belive", "believe"),
    ("benifit", "benefit"),
    ("betwen", "between"),
    ("bizzare", "bizarre"),
    ("calender", "calendar"),
    ("cant", "can't"),
    ("carefull", "careful"),
    ("catagory", "category"),
    ("cemetary", "cemetery"),
    ("certianly", "certainly"),
    ("chnage", "change"),
    ("collegue", "colleague"),
    ("comming", "coming"),
    ("commited", "committed"),
    ("completly", "completely"),
    ("concious", "conscious"),
    ("couldnt", "couldn't"),
    ("cuase", "cause"),
    ("definately", "definitely"),
    ("definatly", "definitely"),
    ("definetly", "definitely"),
    ("definitly", "definitely"),
    ("didnt", "didn't"),
    ("diffrent", "different"),
    ("dissapoint", "disappoint"),
    ("doesnt", "doesn't"),
    ("doign", "doing"),
    ("dont", "don't"),
    ("embarass", "embarrass"),
    ("enviroment", "environment"),
    ("esle", "else"),
    ("everthing", "everything"),
    ("everytime", "every time"),
    ("excercise", "exercise"),
    ("existance", "existence"),
    ("experiance", "experience"),
    ("familar", "familiar"),
    ("finaly", "finally"),
    ("foriegn", "foreign"),
    ("freind", "friend"),
    ("freinds", "friends"),
    ("fwe", "few"),
    ("garantee", "guarantee"),
    ("gaurd", "guard"),
    ("goign", "going"),
    ("goverment", "government"),
    ("grammer", "grammar"),
    ("hadnt", "hadn't"),
    ("happend", "happened"),
    ("hasnt", "hasn't"),
    ("havent", "haven't"),
    ("hte", "the"),
    ("immediatly", "immediately"),
    ("independant", "independent"),
    ("interupt", "interrupt"),
    ("irrelevent", "irrelevant"),
    ("isnt", "isn't"),
    ("ive", "I've"),
    ("jsut", "just"),
    ("knowlege", "knowledge"),
    ("konw", "know"),
    ("libary", "library"),
    ("liek", "like"),
    ("lisence", "licence"),
    ("maintainance", "maintenance"),
    ("mispell", "misspell"),
    ("mroe", "more"),
    ("neccessary", "necessary"),
    ("necesary", "necessary"),
    ("noticable", "noticeable"),
    ("nto", "not"),
    ("occassion", "occasion"),
    ("occured", "occurred"),
    ("occurence", "occurrence"),
    ("ofthe", "of the"),
    ("ohter", "other"),
    ("peice", "piece"),
    ("persue", "pursue"),
    ("posession", "possession"),
    ("prefered", "preferred"),
    ("probaly", "probably"),
    ("probobly", "probably"),
    ("publically", "publicly"),
    ("realy", "really"),
    ("reccomend", "recommend"),
    ("recieve", "receive"),
    ("recieved", "received"),
    ("recomend", "recommend"),
    ("rember", "remember"),
    ("remeber", "remember"),
    ("resturant", "restaurant"),
    ("rythm", "rhythm"),
    ("saftey", "safety"),
    ("seperate", "separate"),
    ("shouldnt", "shouldn't"),
    ("similiar", "similar"),
    ("somethign", "something"),
    ("sucess", "success"),
    ("suprise", "surprise"),
    ("taht", "that"),
    ("teh", "the"),
    ("thatll", "that'll"),
    ("theres", "there's"),
    ("theyll", "they'll"),
    ("theyre", "they're"),
    ("theyve", "they've"),
    ("thier", "their"),
    ("thign", "thing"),
    ("thigns", "things"),
    ("thikn", "think"),
    ("thnak", "thank"),
    ("thnaks", "thanks"),
    ("tihs", "this"),
    ("tommorow", "tomorrow"),
    ("tommorrow", "tomorrow"),
    ("tomorow", "tomorrow"),
    ("tonite", "tonight"),
    ("truely", "truly"),
    ("tyhe", "the"),
    ("ubt", "but"),
    ("unfortunatly", "unfortunately"),
    ("unforunately", "unfortunately"),
    ("untill", "until"),
    ("usualy", "usually"),
    ("waht", "what"),
    ("wasnt", "wasn't"),
    ("werent", "weren't"),
    ("weve", "we've"),
    ("whats", "what's"),
    ("whcih", "which"),
    ("wich", "which"),
    ("wierd", "weird"),
    ("wihch", "which"),
    ("wiht", "with"),
    ("wouldnt", "wouldn't"),
    ("writting", "writing"),
    ("wrok", "work"),
    ("yeild", "yield"),
    ("youll", "you'll"),
    ("youre", "you're"),
    ("youve", "you've"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_is_sorted() {
        for w in FIXES.windows(2) {
            assert!(w[0].0 < w[1].0, "{} should come after {}", w[0].0, w[1].0);
        }
    }
}
