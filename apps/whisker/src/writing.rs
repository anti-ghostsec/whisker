//! What's done to a message's text as it's sent (Settings → Writing):
//!
//! - **Light fixes** (on unless turned off): only typos with one possible
//!   meaning. "teh" becomes "the", "dont" becomes "don't", a doubled or
//!   mistyped apostrophe ("that''s", "that"s") becomes one. Nothing is
//!   guessed: a word that's anything else is left as it is.
//! - **Unify how I write** (off unless turned on): words and spellings that
//!   say where someone's from or how they write ("y'all", "colour",
//!   "gonna", "!!!") become one plain form for everyone, so a message's
//!   wording says less about who wrote it. Only listed words change: made-up
//!   and playful ones ("OwO", "awroo", "nya") stay as they are.
//!
//! Code (between backticks), links, addresses (@user, #room), :shortcodes:
//! and commands ("/…") are never touched. The message box keeps what you
//! typed: it's the message that goes out that's changed.

/// Typos with one meaning: (typo, fix).
const FIXES: &[(&str, &str)] = &[
    ("teh", "the"),
    ("hte", "the"),
    ("tem", "them"),
    ("adn", "and"),
    ("taht", "that"),
    ("thta", "that"),
    ("waht", "what"),
    ("wnat", "want"),
    ("becuase", "because"),
    ("beacuse", "because"),
    ("becasue", "because"),
    ("recieve", "receive"),
    ("recieved", "received"),
    ("definately", "definitely"),
    ("definatly", "definitely"),
    ("seperate", "separate"),
    ("untill", "until"),
    ("alot", "a lot"),
    ("dont", "don't"),
    ("doesnt", "doesn't"),
    ("didnt", "didn't"),
    ("isnt", "isn't"),
    ("wasnt", "wasn't"),
    ("couldnt", "couldn't"),
    ("wouldnt", "wouldn't"),
    ("shouldnt", "shouldn't"),
    ("havent", "haven't"),
    ("hasnt", "hasn't"),
    ("arent", "aren't"),
    ("werent", "weren't"),
    ("thats", "that's"),
    ("whats", "what's"),
    ("theyre", "they're"),
    ("youre", "you're"),
    ("theres", "there's"),
    ("im", "I'm"),
    ("ive", "I've"),
    ("i", "I"),
];

/// One plain form for words that say where someone's from or how they
/// type: (word, plain form). Spellings go to US English.
const UNIFY: &[(&str, &str)] = &[
    ("y'all", "you all"),
    ("yall", "you all"),
    ("ya'll", "you all"),
    ("youse", "you"),
    ("yous", "you"),
    ("gonna", "going to"),
    ("wanna", "want to"),
    ("gotta", "got to"),
    ("gimme", "give me"),
    ("lemme", "let me"),
    ("dunno", "don't know"),
    ("kinda", "kind of"),
    ("sorta", "sort of"),
    ("outta", "out of"),
    ("finna", "about to"),
    ("hella", "very"),
    ("innit", "isn't it"),
    ("bruv", "bro"),
    ("mum", "mom"),
    ("mam", "mom"),
    ("whilst", "while"),
    ("amongst", "among"),
    ("learnt", "learned"),
    ("spelt", "spelled"),
    ("u", "you"),
    ("pls", "please"),
    ("plz", "please"),
    ("thx", "thanks"),
    ("thnx", "thanks"),
    ("cuz", "because"),
    ("coz", "because"),
    ("tho", "though"),
    ("okay", "ok"),
    ("kk", "ok"),
    ("colour", "color"),
    ("colours", "colors"),
    ("coloured", "colored"),
    ("colourful", "colorful"),
    ("favour", "favor"),
    ("favourite", "favorite"),
    ("favourites", "favorites"),
    ("honour", "honor"),
    ("behaviour", "behavior"),
    ("neighbour", "neighbor"),
    ("neighbours", "neighbors"),
    ("flavour", "flavor"),
    ("labour", "labor"),
    ("humour", "humor"),
    ("rumour", "rumor"),
    ("centre", "center"),
    ("theatre", "theater"),
    ("metre", "meter"),
    ("metres", "meters"),
    ("litre", "liter"),
    ("realise", "realize"),
    ("realised", "realized"),
    ("realising", "realizing"),
    ("organise", "organize"),
    ("organised", "organized"),
    ("recognise", "recognize"),
    ("recognised", "recognized"),
    ("apologise", "apologize"),
    ("analyse", "analyze"),
    ("defence", "defense"),
    ("offence", "offense"),
    ("licence", "license"),
    ("travelled", "traveled"),
    ("travelling", "traveling"),
    ("grey", "gray"),
    ("programme", "program"),
    ("tyre", "tire"),
    ("aluminium", "aluminum"),
    ("pyjamas", "pajamas"),
];

/// Two-word ones: (first, second, plain form).
const UNIFY_PAIRS: &[(&str, &str, &str)] = &[("you", "guys", "you all"), ("fixing", "to", "about to"), ("fixin", "to", "about to"), ("fixin'", "to", "about to")];

/// `text` as it's sent, with light fixes (`fix`) and/or unified wording
/// (`unify`).
pub fn tidy(text: &str, fix: bool, unify: bool) -> String {
    if (!fix && !unify) || text.starts_with('/') {
        return text.to_owned();
    }
    // Code (```…``` or `…`) is kept as it is; the rest is worked on.
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let Some(at) = rest.find('`') else {
            out.push_str(&plain(rest, fix, unify));
            break;
        };
        out.push_str(&plain(&rest[..at], fix, unify));
        let fence = if rest[at..].starts_with("```") { "```" } else { "`" };
        let after = at + fence.len();
        let end = rest[after..].find(fence).map_or(rest.len(), |e| after + e + fence.len());
        out.push_str(&rest[at..end]);
        rest = &rest[end..];
    }
    out
}

/// Text outside code, a whitespace-separated piece at a time (spaces as
/// they were, unless `unify`).
fn plain(text: &str, fix: bool, unify: bool) -> String {
    let text = if unify { calm_punctuation(text) } else { text.to_owned() };
    let mut pieces: Vec<String> = Vec::new();
    let mut spaces: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut gap = String::new();
    for c in text.chars() {
        if c.is_whitespace() {
            if !cur.is_empty() {
                pieces.push(std::mem::take(&mut cur));
                spaces.push(std::mem::take(&mut gap));
            }
            gap.push(c);
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        pieces.push(cur);
        spaces.push(std::mem::take(&mut gap));
    }
    // Spaces before the first piece and after the last are kept as they are.
    if pieces.is_empty() {
        return text;
    }
    let trail = gap;
    let mut words: Vec<String> = pieces.iter().map(|p| if untouchable(p) { p.clone() } else { piece(p, fix, unify) }).collect();
    if unify {
        // Pairs, where both words are plain and one space apart.
        let mut i = 0;
        while i + 1 < words.len() {
            let (a, b) = (core(&words[i]), core(&words[i + 1]));
            let gap = &spaces[i + 1];
            let hit = (gap == " " && !untouchable(&pieces[i]) && !untouchable(&pieces[i + 1]) && a.2.is_empty() && b.0.is_empty())
                .then(|| UNIFY_PAIRS.iter().find(|(x, y, _)| a.1.eq_ignore_ascii_case(x) && b.1.eq_ignore_ascii_case(y)))
                .flatten();
            if let Some((_, _, to)) = hit {
                words[i] = format!("{}{}{}", a.0, same_case(&a.1, to), b.2);
                words.remove(i + 1);
                spaces.remove(i + 1);
                pieces.remove(i + 1);
            }
            i += 1;
        }
    }
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        if i == 0 {
            out.push_str(&spaces[0]);
        } else {
            out.push_str(if unify && spaces[i].chars().all(|c| c == ' ') { " " } else { &spaces[i] });
        }
        out.push_str(w);
    }
    out.push_str(&trail);
    out
}

/// Links, addresses, :shortcodes: and anything with digits or odd marks
/// in it stay as they are.
fn untouchable(p: &str) -> bool {
    p.contains("://")
        || p.starts_with("www.")
        || p.starts_with(['@', '#', '!', '+', '<'])
        || (p.starts_with(':') && p[1..].contains(':'))
        || p.contains(['/', '\\', '=', '_', '|', '{', '}', '[', ']', '*', '~', '^', '<', '>'])
        || p.chars().any(|c| c.is_ascii_digit())
}

/// A piece split into what's before its word, the word, and what's after
/// ("(teh," → "(", "teh", ",").
fn core(p: &str) -> (String, String, String) {
    let is_word = |c: char| c.is_alphabetic() || c == '\'' || c == '\u{2019}';
    let start = p.find(is_word).unwrap_or(p.len());
    let end = p.rfind(|c: char| c.is_alphabetic()).map_or(start, |i| i + p[i..].chars().next().map_or(1, char::len_utf8));
    let end = end.max(start);
    // A trailing apostrophe belongs to the word ("fixin'").
    let end = if p[end..].starts_with('\'') && p[start..end].ends_with("in") { end + 1 } else { end };
    (p[..start].to_owned(), p[start..end].to_owned(), p[end..].to_owned())
}

fn piece(p: &str, fix: bool, unify: bool) -> String {
    let p = if fix { apostrophes(p) } else { p.to_owned() };
    let (before, word, after) = core(&p);
    if word.is_empty() || word.contains(['"']) {
        return p;
    }
    // Shouty or mixed-case words (names, "OwO") are left alone, except one
    // that's all capitals (kept so).
    let caps = word.chars().filter(|c| c.is_uppercase()).count();
    let letters = word.chars().filter(|c| c.is_alphabetic()).count();
    let first_only = caps == 1 && word.chars().next().is_some_and(char::is_uppercase);
    if caps > 0 && !first_only && caps != letters {
        return p;
    }
    let lower = word.to_lowercase().replace('\u{2019}', "'");
    let found = fix.then(|| FIXES.iter().find(|(a, _)| *a == lower)).flatten().or_else(|| unify.then(|| UNIFY.iter().find(|(a, _)| *a == lower)).flatten());
    match found {
        // A lone "I" stays capital; "Im" → "I'm".
        Some((_, to)) => format!("{before}{}{after}", if to.starts_with("I") && lower.starts_with('i') { (*to).to_owned() } else { same_case(&word, to) }),
        None => p,
    }
}

/// `to` in `like`'s case: all capitals, a capital first, or as it is.
fn same_case(like: &str, to: &str) -> String {
    let letters: Vec<char> = like.chars().filter(|c| c.is_alphabetic()).collect();
    if letters.len() > 1 && letters.iter().all(|c| c.is_uppercase()) {
        return to.to_uppercase();
    }
    if letters.first().is_some_and(|c| c.is_uppercase()) {
        let mut c = to.chars();
        return c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default();
    }
    to.to_owned()
}

/// "that''s" and "that"s" → "that's" (a quote mark between letters, before
/// a contraction's ending).
fn apostrophes(p: &str) -> String {
    let p = p.replace("''", "'");
    let chars: Vec<char> = p.chars().collect();
    let mut out = String::with_capacity(p.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == '"' && i > 0 && chars[i - 1].is_alphabetic() {
            let tail: String = chars[i + 1..].iter().take_while(|c| c.is_alphabetic()).collect::<String>().to_lowercase();
            let ends = chars.get(i + 1 + tail.chars().count()).is_none_or(|c| !c.is_alphabetic());
            if ends && ["s", "t", "re", "ve", "ll", "d", "m"].contains(&tail.as_str()) && chars.iter().filter(|&&c| c == '"').count() == 1 {
                out.push('\'');
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// Runs of "!" or "?" become one, and dots past three become three: how
/// many someone uses is a habit that tells them apart.
fn calm_punctuation(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut dots = 0;
    let mut prev = '\0';
    for c in text.chars() {
        if (c == '!' || c == '?') && c == prev {
            continue;
        }
        if c == '.' {
            dots += 1;
            if dots > 3 {
                continue;
            }
        } else {
            dots = 0;
        }
        if c == '…' {
            out.push_str("...");
        } else {
            out.push(c);
        }
        prev = c;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::tidy;

    #[test]
    fn light_fixes_only_fix_plain_typos() {
        let f = |t: &str| tidy(t, true, false);
        assert_eq!(f("tell tem teh news"), "tell them the news");
        assert_eq!(f("that''s it, that\"s fine"), "that's it, that's fine");
        assert_eq!(f("i dont know, Im sure"), "I don't know, I'm sure");
        assert_eq!(f("Teh end."), "The end.");
        assert_eq!(f("DONT"), "DON'T");
        // Quotes stay quotes; words that are something else stay.
        assert_eq!(f("he said \"hi\" then left"), "he said \"hi\" then left");
        assert_eq!(f("a tempo, the temple"), "a tempo, the temple");
        // Links, code, mentions, commands untouched.
        assert_eq!(f("see https://x.org/teh `teh dont` @teh:x.org"), "see https://x.org/teh `teh dont` @teh:x.org");
        assert_eq!(f("```\ndont teh\n``` dont"), "```\ndont teh\n``` don't");
        assert_eq!(f("/me dont"), "/me dont");
        // Off: nothing changes.
        assert_eq!(tidy("teh  yall!!!", false, false), "teh  yall!!!");
    }

    #[test]
    fn unifying_leaves_playful_words() {
        let u = |t: &str| tidy(t, false, true);
        assert_eq!(u("Y'all gonna love this colour!!!"), "You all going to love this color!");
        assert_eq!(u("hey you guys, I'm fixin' to leave"), "hey you all, I'm about to leave");
        assert_eq!(u("OwO what's this? awroo~ nya :3 uwu"), "OwO what's this? awroo~ nya :3 uwu");
        assert_eq!(u("wait.....  what??"), "wait... what?");
        assert_eq!(u("my Mum"), "my Mom");
        // Line breaks stay.
        assert_eq!(u("one\n\ntwo"), "one\n\ntwo");
        assert_eq!(tidy("teh yall", true, true), "the you all");
    }
}
