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
//!   Beyond words, the habits a writing-style model learns people by are
//!   evened out too: laughter ("hahaha", "lmao", "jajaja", "kkkk", "xDD"
//!   all become "haha", "lol" or "XD"), emoticons (":-)", "=)" → ":)"),
//!   stretched words ("sooo" → "so", when the short one is a word, so
//!   "awroooo" stays), the keyboard's marks (curly quotes, dashes, a
//!   space before "?" as French keyboards add), capitals (each sentence
//!   starts with one) and a full stop at the very end (left off, as most
//!   do).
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
    ("k", "ok"),
    ("okie", "ok"),
    ("okey", "ok"),
    ("oki", "ok"),
    ("okies", "ok"),
    ("mkay", "ok"),
    ("m'kay", "ok"),
    ("yep", "yeah"),
    ("yup", "yeah"),
    ("yea", "yeah"),
    ("yeh", "yeah"),
    ("yah", "yeah"),
    ("aye", "yeah"),
    ("nah", "no"),
    ("naw", "no"),
    ("nope", "no"),
    ("ty", "thanks"),
    ("tysm", "thanks"),
    ("thanx", "thanks"),
    ("tnx", "thanks"),
    ("thankyou", "thanks"),
    ("cya", "see you"),
    ("seeya", "see you"),
    ("sup", "what's up"),
    ("wassup", "what's up"),
    ("whaddup", "what's up"),
    ("r", "are"),
    ("luv", "love"),
    ("gud", "good"),
    ("nite", "night"),
    ("tonite", "tonight"),
    ("thru", "through"),
    ("abt", "about"),
    ("prolly", "probably"),
    ("probs", "probably"),
    ("rly", "really"),
    ("rlly", "really"),
    ("srsly", "seriously"),
    ("ppl", "people"),
    ("msg", "message"),
    ("tmrw", "tomorrow"),
    ("tmr", "tomorrow"),
    ("tomoz", "tomorrow"),
    ("nvm", "never mind"),
    ("imho", "imo"),
    ("omfg", "omg"),
    ("cannot", "can't"),
    ("yinz", "you all"),
    ("arse", "ass"),
    ("maths", "math"),
    ("aeroplane", "airplane"),
];

/// British spellings and their US forms: plain writing (and a style
/// writing US English) uses the second, a style writing British the first.
const SPELLING: &[(&str, &str)] = &[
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
    ("mum", "mom"),
    ("apologised", "apologized"),
    ("apologising", "apologizing"),
    ("organising", "organizing"),
    ("realises", "realizes"),
    ("recognises", "recognizes"),
    ("criticise", "criticize"),
    ("emphasise", "emphasize"),
    ("prioritise", "prioritize"),
    ("summarise", "summarize"),
    ("memorise", "memorize"),
    ("minimise", "minimize"),
    ("maximise", "maximize"),
    ("optimise", "optimize"),
    ("customise", "customize"),
    ("finalise", "finalize"),
    ("utilise", "utilize"),
    ("analysed", "analyzed"),
    ("catalogue", "catalog"),
    ("cheque", "check"),
    ("jewellery", "jewelry"),
    ("manoeuvre", "maneuver"),
    ("plough", "plow"),
    ("sceptical", "skeptical"),
    ("enrol", "enroll"),
    ("fulfil", "fulfill"),
    ("cancelled", "canceled"),
    ("cancelling", "canceling"),
    ("modelling", "modeling"),
    ("labelled", "labeled"),
    ("fuelled", "fueled"),
    ("favourable", "favorable"),
    ("favoured", "favored"),
    ("honours", "honors"),
    ("behaviours", "behaviors"),
    ("neighbourhood", "neighborhood"),
    ("mould", "mold"),
    ("moustache", "mustache"),
    ("ageing", "aging"),
    ("judgement", "judgment"),
];

/// US words in [`SPELLING`] that also mean something else ("check that",
/// "I tire", "a gas meter", "a computer program"): a British style leaves
/// them as typed, though "cheque" is still evened out to "check".
const NOT_BRITISH: [&str; 6] = ["check", "tire", "meter", "meters", "license", "program"];

/// Two-word ones: (first, second, plain form).
const UNIFY_PAIRS: &[(&str, &str, &str)] = &[
    ("you", "guys", "you all"),
    ("you", "lot", "you all"),
    ("fixing", "to", "about to"),
    ("fixin", "to", "about to"),
    ("fixin'", "to", "about to"),
    ("see", "ya", "see you"),
    ("thank", "u", "thanks"),
    ("thank", "you", "thanks"),
    // How formally someone writes "not" is a habit too: the short form
    // (only for "not", which can always be shortened, even last).
    ("do", "not", "don't"),
    ("does", "not", "doesn't"),
    ("did", "not", "didn't"),
    ("is", "not", "isn't"),
    ("are", "not", "aren't"),
    ("was", "not", "wasn't"),
    ("were", "not", "weren't"),
    ("have", "not", "haven't"),
    ("has", "not", "hasn't"),
    ("had", "not", "hadn't"),
    ("will", "not", "won't"),
    ("would", "not", "wouldn't"),
    ("could", "not", "couldn't"),
    ("should", "not", "shouldn't"),
    ("can", "not", "can't"),
    ("must", "not", "mustn't"),
];

/// How an account writes once its wording is evened out: the plain form
/// everyone shares ([`Style::PLAIN`]), or habits of its own, so that two
/// accounts of one person don't write alike (kept per account, in its
/// vault).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Style {
    /// Laughter as: "haha", "hehe", "lol" or "lmao" (`None`: "haha" or
    /// "lol", whichever it was).
    #[serde(default)]
    pub laugh: Option<String>,
    /// Sentences start in lowercase (rather than with a capital).
    #[serde(default)]
    pub lowercase: bool,
    /// A full stop at the end of a message that ends in a word.
    #[serde(default)]
    pub full_stop: bool,
    /// British spellings (colour), rather than US (color).
    #[serde(default)]
    pub british: bool,
    /// Smileys with a nose (":-)").
    #[serde(default)]
    pub nose: bool,
    /// "ok" as: one of [`OKS`] (`None`: "ok").
    #[serde(default)]
    pub ok: Option<String>,
    /// "thanks" as: one of [`THANKS`] (`None`: "thanks").
    #[serde(default)]
    pub thanks: Option<String>,
    /// "yeah" as: one of [`YESES`] (`None`: "yeah").
    #[serde(default)]
    pub yes: Option<String>,
    /// Smileys as emoji (🙂), not drawn with marks.
    #[serde(default)]
    pub emoji: bool,
    /// "…" (one character) rather than "...".
    #[serde(default)]
    pub ellipsis: bool,
    /// No exclamation marks: "great!" → "great.".
    #[serde(default)]
    pub calm: bool,
    /// Its own word for each of [`WORD_FAMILIES`] (by key; none: the plain one).
    #[serde(default)]
    pub picks: std::collections::BTreeMap<String, String>,
    /// Everything in lowercase, "I" too.
    #[serde(default)]
    pub all_lower: bool,
    /// No apostrophes: "don't" → "dont".
    #[serde(default)]
    pub no_apostrophes: bool,
    /// "!" and "?" doubled at the end of a sentence.
    #[serde(default)]
    pub loud: bool,
    /// No "?" at the very end of a message.
    #[serde(default)]
    pub no_question: bool,
    /// Furry faces: ":)" → ":3", ";)" → ";3", ":D" → "xD", laughter
    /// ending a message as "xD", and now and then "!" ending one as " xD".
    #[serde(default)]
    pub furry: bool,
}

/// Your own list (Settings → Spelling, or an account's rules): words
/// changed as they're sent, and words never changed. Written one per line:
/// "gonna = going to" (or ">", "→", "->" for "="), or a word on its own to
/// keep it as you type it. A rule can have several answers, one picked at
/// random each time: "so > anyways | any who", or more lines for the same
/// word, each adding to its list. Lines starting with "#" are notes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Words {
    /// (what, into): what is lowercase (a phrase when it has spaces); into
    /// holds its answers.
    pub swaps: Vec<(String, Vec<String>)>,
    /// Kept as typed (lowercase).
    pub keep: Vec<String>,
    /// "[start] > …" and "[end] > …": one of the answers put before or
    /// after a message, with this chance in percent ("[end 30%]").
    pub starts: Vec<(u8, Vec<String>)>,
    pub ends: Vec<(u8, Vec<String>)>,
}

impl Words {
    pub fn parse(text: &str) -> Words {
        let mut w = Words::default();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let split = line
                .split_once("->")
                .or_else(|| line.split_once('→'))
                .or_else(|| line.split_once('='))
                .or_else(|| line.split_once('>'));
            match split {
                Some((a, b)) if !a.trim().is_empty() => {
                    let what = a.trim().to_lowercase();
                    let answers = b.split('|').map(str::trim).filter(|x| !x.is_empty()).map(str::to_owned);
                    // "[end]", "[start 25%]": added to messages, not swapped.
                    if let Some(inner) = what.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
                        let mut parts = inner.split_whitespace();
                        let list = match parts.next() {
                            Some("end") => &mut w.ends,
                            Some("start") => &mut w.starts,
                            _ => continue,
                        };
                        let pct = parts.next().and_then(|p| p.trim_end_matches('%').parse::<u8>().ok()).unwrap_or(100).min(100);
                        match list.iter_mut().find(|(p, _)| *p == pct) {
                            Some((_, l)) => l.extend(answers),
                            None => list.push((pct, answers.collect())),
                        }
                        continue;
                    }
                    match w.swaps.iter_mut().find(|(x, _)| *x == what) {
                        Some((_, list)) => list.extend(answers),
                        None => w.swaps.push((what, answers.collect())),
                    }
                }
                Some(_) => {}
                None => w.keep.push(line.to_lowercase()),
            }
        }
        w
    }

    /// `self` first, then `rest` (so this list's rules win).
    pub fn then(mut self, rest: Words) -> Words {
        self.swaps.extend(rest.swaps);
        self.keep.extend(rest.keep);
        self.starts.extend(rest.starts);
        self.ends.extend(rest.ends);
        self
    }

    fn is_empty(&self) -> bool {
        self.swaps.is_empty() && self.keep.is_empty() && self.starts.is_empty() && self.ends.is_empty()
    }
}

/// One of a rule's answers, at random ("" for a rule with none: the word
/// is left out).
fn answer(list: &[String]) -> &str {
    match list.len() {
        0 => "",
        1 => &list[0],
        n => {
            let mut b = [0u8; 4];
            let _ = getrandom::fill(&mut b);
            &list[u32::from_le_bytes(b) as usize % n]
        }
    }
}

/// Where each vault's own list is kept (its text).
pub const WORDS_KEY: &str = "writing-words";

/// Where accounts' writing is kept in a vault: by user id.
pub const VAULT_KEY: &str = "writing-styles";
/// Its sealed copy in the account's data on the server, so the account's
/// other devices write the same way (see `whisker_core::synced`).
pub const EVENT_TYPE: &str = "org.whisker.writing";
/// What the account identity's key is made for.
pub const PURPOSE: &str = "writing v1";

/// How one account's messages are evened out.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AccountWriting {
    /// 0: as Settings → Spelling says; 1: the plain form everyone shares;
    /// 2: its own style.
    #[serde(default)]
    pub mode: u8,
    #[serde(default)]
    pub own: Option<Style>,
    /// Its own rules, written like the list in Settings → Spelling
    /// ("anything = how this account says it"). Used whatever the mode,
    /// before the vault's list.
    #[serde(default)]
    pub words: String,
    /// When it last changed (ms since 1970), so the newer of two devices'
    /// copies wins. 0: never changed.
    #[serde(default)]
    pub changed: u64,
}

impl AccountWriting {
    /// The style its messages are sent in (`unify`: the setting for all).
    pub fn style(&self, unify: bool) -> Option<Style> {
        match self.mode {
            1 => Some(Style::PLAIN),
            2 => Some(self.own.clone().unwrap_or(Style::PLAIN)),
            _ => unify.then_some(Style::PLAIN),
        }
    }
}

/// What an account's laughter can be.
pub const LAUGHS: [&str; 8] = ["haha", "hehe", "lol", "lmao", "hahaha", "heh", "lmfao", "ahah"];
/// What "ok", "thanks" and "yeah" can be.
pub const OKS: [&str; 4] = ["ok", "okay", "k", "oki"];
pub const THANKS: [&str; 4] = ["thanks", "thx", "ty", "thank you"];
pub const YESES: [&str; 4] = ["yeah", "yep", "yes", "yup"];

/// More words an account can say its own way: (key, label, choices). The
/// first choice is the plain form; any of them typed becomes the pick.
pub const WORD_FAMILIES: &[(&str, &str, &[&str])] = &[
    ("no", "Says no as", &["no", "nah", "nope"]),
    ("hi", "Says hi as", &["hi", "hey", "hello", "heya", "hiya", "yo", "awroof"]),
    ("bye", "Says bye as", &["bye", "cya", "see you", "bye bye", "laters"]),
    ("please", "Says please as", &["please", "pls", "plz"]),
    ("sorry", "Says sorry as", &["sorry", "sry", "soz", "my bad"]),
    ("because", "Says because as", &["because", "cuz", "bc", "coz"]),
    ("you", "Says you as", &["you", "u"]),
    ("really", "Says really as", &["really", "rly", "rlly"]),
    ("probably", "Says probably as", &["probably", "prolly", "probs"]),
    ("tomorrow", "Says tomorrow as", &["tomorrow", "tmrw", "tmr", "tomoz"]),
    ("though", "Says though as", &["though", "tho"]),
    ("people", "Says people as", &["people", "ppl"]),
    ("what", "Says what as", &["what", "wut", "wat"]),
    ("love", "Says love as", &["love", "luv"]),
    ("omg", "Says omg as", &["omg", "omfg", "oh my god", "oh my gosh"]),
    ("little", "Says little as", &["little", "lil"]),
    ("aww", "Says aww as", &["aww", "naww", "awww"]),
];

/// Styles to start from, picked in an account's Writing style tab.
pub const TEMPLATES: [&str; 5] = ["Furry", "Gen Z", "Gen Alpha", "Millennial", "Boomer"];

/// Template `i`'s style and its slang, as rules ("what > how | or so").
pub fn template(i: usize) -> Option<(Style, &'static str)> {
    let rules = |list: &[(&str, &str)]| list.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect::<std::collections::BTreeMap<_, _>>();
    Some(match i {
        0 => (
            Style::furry(),
            "tired > eepy | sleepy | so eepy\nsleepy > eepy\nsleep > eep | snooze\nhungry > hungies | snacky\nfood > noms | snackies\neat > nom | munch\nhug > hugs | *hugs*\nhugs > *hugs tight* | snuggles\ncuddle > snuggle | cuddles\ncute > cyute | adorable\nfriend > fren\nfriends > frens\nsmall > smol\nlittle > lil | smol\nlove > wuv | luv\nsorry > sowwy | sorry :c\nsad > sad :c | sadge\nhappy > happy :3 | waggy\nexcited > waggy | tail wagging\ndog > doggo | pupper\ncat > kitty | kitteh\nfluffy > floofy\nfur > floof\nhello > awroof | hewwo\ngood night > nini | night night\ngoodnight > nini\nplease > pwease | pls\nthank you > thankies | ty\nthanks > thankies | thanks\nyes > yesh | yus\nwhat > wha\nawesome > pawsome\nperfect > purrfect\nkiss > smooch | boop\nbored > so bored :c\nscared > scawed | spooked\noh no > oh nu\nfeet > foots | paws\nhurt > hurted | owie\nhurts > hurted | owie\nwow > OwO | wowie\nwhat's this > OwO what's this\nnotices > *notices* OwO\n[end 25%] > :3 | ~ | OwO | xD",
        ),
        1 => (
            Style { all_lower: true, lowercase: true, laugh: Some("lmao".to_owned()), picks: rules(&[("you", "u"), ("though", "tho"), ("people", "ppl")]), ..Style::PLAIN },
            "really > fr\nfor real > fr\nhonestly > ngl\nto be honest > tbh\nlol > 💀 | 😭 | lmao\nhaha > 😭 | lmaooo\nok > bet\nokay > bet\ncool > fire | valid\ngreat > fire\namazing > fire | elite\nfunny > sending me\nvery > so",
        ),
        2 => (
            Style { all_lower: true, lowercase: true, no_apostrophes: true, ..Style::PLAIN },
            "lol > 💀\nhaha > 💀\nhi > wsg\nhey > wsg\nhello > wsg\ncool > sigma | goated\ngreat > goated | bussin\ngood > bussin\namazing > goated\nreally > fr fr\nfor real > fr fr\nok > bet\nokay > bet\ncrazy > skibidi | delulu\nweird > sus\nsuspicious > sus\nembarrassing > cringe\ncharm > rizz",
        ),
        3 => (
            Style { laugh: Some("lol".to_owned()), emoji: true, picks: rules(&[("omg", "omg")]), ..Style::PLAIN },
            "lol > 😂 | lol\nhaha > 😂 | haha\nfunny > hilarious\nyes > yasss | yes\ncongratulations > congrats 🎉\namazing > literally amazing",
        ),
        4 => (
            Style { full_stop: true, nose: true, ok: Some("okay".to_owned()), thanks: Some("thank you".to_owned()), laugh: Some("haha".to_owned()), ..Style::PLAIN },
            "lol > LOL\nbye > bye for now\nsee you > talk soon\nthanks > thank you very much",
        ),
        _ => return None,
    })
}

/// The account's rules with template `name`'s block put in place of any
/// earlier template's (the lines between "# template:" and "# end of
/// template"); its own lines stay as they are.
pub fn with_template_rules(words: &str, name: &str, rules: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut inside = false;
    for line in words.lines() {
        if line.starts_with("# template:") {
            inside = true;
        } else if inside && line.starts_with("# end of template") {
            inside = false;
        } else if !inside {
            out.push(line);
        }
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    let mut text = out.join("\n");
    if !rules.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&format!("# template: {name} (picking another template changes these lines; yours outside them stay)\n{rules}\n# end of template"));
    }
    text
}

/// Words only the furry style uses: Shuffle never picks them.
const FURRY_ONLY: [&str; 2] = ["awroof", "oki"];

/// Families whose plain word has other meanings ("no time", "hi-fi"): only
/// changed when it stands on its own (the whole message, or followed by a
/// mark) or was typed in another of its forms.
const ALONE_ONLY: [&str; 3] = ["no", "hi", "bye"];

/// The family `word` belongs to.
fn family(word: &str) -> Option<&'static (&'static str, &'static str, &'static [&'static str])> {
    WORD_FAMILIES.iter().find(|(_, _, c)| c.contains(&word))
}

/// The account's own word for `canon` ("ok", "thanks", "yeah"), if it has one.
fn voiced<'a>(style: &'a Style, canon: &str) -> Option<&'a str> {
    match canon {
        "ok" => style.ok.as_deref(),
        "thanks" => style.thanks.as_deref(),
        "yeah" => style.yes.as_deref(),
        _ => family(canon).and_then(|(k, _, _)| style.picks.get(*k)).map(String::as_str),
    }
}

/// A plain smiley as an emoji.
fn smiley_emoji(e: &str) -> &'static str {
    match e {
        ":)" => "🙂",
        ":(" => "🙁",
        ":D" => "😄",
        ";)" => "😉",
        ":P" => "😛",
        ":/" => "😕",
        ":|" => "😐",
        _ => "😮",
    }
}

impl Style {
    /// The plain form everyone shares.
    pub const PLAIN: Style = Style {
        laugh: None,
        lowercase: false,
        full_stop: false,
        british: false,
        nose: false,
        ok: None,
        thanks: None,
        yes: None,
        emoji: false,
        ellipsis: false,
        calm: false,
        picks: std::collections::BTreeMap::new(),
        all_lower: false,
        no_apostrophes: false,
        loud: false,
        no_question: false,
        furry: false,
    };

    /// The furry style: "hi" → "Awroof", "oki", "lil", "naww", laughs as
    /// "lmao" (and "xD" at the end), ":3" for smiles.
    pub fn furry() -> Style {
        let picks = [("hi", "awroof"), ("little", "lil"), ("aww", "naww")].into_iter().map(|(k, w)| (k.to_owned(), w.to_owned())).collect();
        Style { laugh: Some("lmao".to_owned()), ok: Some("oki".to_owned()), picks, furry: true, ..Style::PLAIN }
    }

    /// Habits picked at random, for an account of its own.
    pub fn random() -> Style {
        let mut b = [0u8; 15 + 2 * WORD_FAMILIES.len()];
        getrandom::fill(&mut b).expect("the system's random numbers");
        let pick = |list: &[&str], r: u8| Some(list[r as usize % list.len()].to_owned());
        Style {
            laugh: pick(&LAUGHS, b[0]),
            lowercase: b[1] % 3 == 0,
            full_stop: b[2] % 3 == 0,
            british: b[3] % 2 == 0,
            nose: b[4] % 4 == 0,
            ok: pick(&OKS[..3], b[5]),
            thanks: pick(&THANKS, b[6]),
            yes: pick(&YESES, b[7]),
            emoji: b[8] % 4 == 0,
            ellipsis: b[9] % 3 == 0,
            calm: b[10] % 4 == 0,
            // About half the families get a word of their own.
            picks: WORD_FAMILIES
                .iter()
                .enumerate()
                .filter(|(i, _)| b[15 + 2 * i] % 2 == 0)
                .map(|(i, (k, _, c))| ((*k).to_owned(), c[b[16 + 2 * i] as usize % c.len()].to_owned()))
                .filter(|(_, w)| family(w).is_some_and(|(_, _, c)| c[0] != w) && !FURRY_ONLY.contains(&w.as_str()))
                .collect(),
            all_lower: b[11] % 8 == 0,
            no_apostrophes: b[12] % 8 == 0,
            loud: b[13] % 8 == 0,
            no_question: b[14] % 8 == 0,
            furry: false,
        }
    }
}

/// [`tidy`], with each of `keep` (the names of people mentioned) left just
/// as it is: a lowercase style made "Tod" "tod", which then wasn't found
/// to link to Tod.
pub fn tidy_keeping(text: &str, fix: bool, style: Option<&Style>, own: &Words, keep: &[String]) -> String {
    let mut keep: Vec<&String> = keep.iter().filter(|k| !k.is_empty() && text.contains(k.as_str())).collect();
    if keep.is_empty() {
        return tidy(text, fix, style, own);
    }
    // Longest first, so "Tod Smith" goes before "Tod".
    keep.sort_by_key(|k| std::cmp::Reverse(k.len()));
    keep.dedup();
    // Each stands in as a mark no rule touches (a digit makes it untouchable).
    let mark = |i: usize| format!("\u{E000}{i}\u{E001}");
    let mut held = text.to_owned();
    for (i, k) in keep.iter().enumerate() {
        held = held.replace(k.as_str(), &mark(i));
    }
    let mut out = tidy(&held, fix, style, own);
    for (i, k) in keep.iter().enumerate() {
        out = out.replace(&mark(i), k);
    }
    out
}

/// `text` as it's sent, with light fixes (`fix`) and/or its wording evened
/// out to `style`.
pub fn tidy(text: &str, fix: bool, style: Option<&Style>, own: &Words) -> String {
    let unify = style.is_some();
    let plain_style = Style::PLAIN;
    let style = style.unwrap_or(&plain_style);
    if (!fix && !unify && own.is_empty()) || text.starts_with('/') {
        return text.to_owned();
    }
    // Code (```…``` or `…`) is kept as it is; the rest is worked on.
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let first = out.is_empty();
        let Some(at) = rest.find('`') else {
            out.push_str(&plain(rest, fix, unify, style, own, first, true));
            break;
        };
        out.push_str(&plain(&rest[..at], fix, unify, style, own, first, false));
        let fence = if rest[at..].starts_with("```") { "```" } else { "`" };
        let after = at + fence.len();
        let end = rest[after..].find(fence).map_or(rest.len(), |e| after + e + fence.len());
        out.push_str(&rest[at..end]);
        rest = &rest[end..];
    }
    ends(out, own)
}

/// True `pct` times in a hundred, at random.
fn chance(pct: u8) -> bool {
    let mut b = [0u8; 2];
    pct >= 100 || (getrandom::fill(&mut b).is_ok() && u16::from_le_bytes(b) % 100 < u16::from(pct))
}

/// The rules' "[start]" and "[end]": the first list of each (an
/// account's own before the vault's) may add one of its answers.
fn ends(text: String, own: &Words) -> String {
    if text.trim().is_empty() {
        return text;
    }
    let mut text = text;
    if let Some((pct, list)) = own.starts.first()
        && chance(*pct)
        && let a = answer(list)
        && !a.is_empty()
        && !text.trim_start().to_lowercase().starts_with(&a.to_lowercase())
    {
        let body = text.trim_start();
        // "Hey there" → "Awroof hey there": the capital moves to the start.
        let capital = body.chars().next().is_some_and(char::is_uppercase);
        let (first, rest) = body.split_once(' ').unwrap_or((body, ""));
        let first = if capital { lowercased(first) } else { first.to_owned() };
        let a = if capital { capitalized_any(a) } else { a.to_owned() };
        text = if rest.is_empty() { format!("{a} {first}") } else { format!("{a} {first} {rest}") };
    }
    if let Some((pct, list)) = own.ends.first()
        && chance(*pct)
        && let a = answer(list)
        && !a.is_empty()
    {
        let body = text.trim_end();
        if !body.ends_with('`') && !body.ends_with(a) {
            // "~" and marks go straight on; words and faces after a space.
            let glue = if a.starts_with(['~', '!', '?', '.', ',']) { "" } else { " " };
            text = format!("{body}{glue}{a}");
        }
    }
    text
}

/// `s` with its first letter a capital, whatever word it is.
fn capitalized_any(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// Text outside code, a whitespace-separated piece at a time (spaces as
/// they were, unless `unify`). `first`: it starts the message; `last`: it
/// ends it.
fn plain(text: &str, fix: bool, unify: bool, style: &Style, own: &Words, first: bool, last: bool) -> String {
    let text = if unify { calm_punctuation(&typography(text)) } else { text.to_owned() };
    let text = phrases(&text, own);
    // "hi,how" → "hi, how", before it's cut into words (links and the like left).
    let text = if unify {
        text.split_inclusive(char::is_whitespace)
            .map(|tok| {
                let w = tok.trim_end();
                if untouchable(w) { tok.to_owned() } else { comma_space(w) + &tok[w.len()..] }
            })
            .collect::<String>()
    } else {
        text
    };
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
    let mut words: Vec<String> = pieces
        .iter()
        .enumerate()
        .map(|(i, p)| match unify.then(|| emoticon(p).or_else(|| CANON_SMILEYS.iter().find(|s| **s == p.as_str()).copied())).flatten() {
            Some(e) if style.furry && matches!(e, ":)" | ";)" | ":D" | ":P") => furry_face(e).to_owned(),
            Some(e) if style.emoji => smiley_emoji(e).to_owned(),
            Some(e) if style.nose => format!("{}-{}", &e[..1], &e[1..]),
            Some(e) => e.to_owned(),
            None if untouchable(p) => p.clone(),
            None => piece(p, fix, unify, style, own, pieces.len() == 1, first && i == 0),
        })
        .collect();
    if unify {
        // Pairs, where both words are plain and one space apart.
        let mut i = 0;
        while i + 1 < words.len() {
            let (a, b) = (core(&words[i]), core(&words[i + 1]));
            let gap = &spaces[i + 1];
            let shouted = b.1.chars().count() > 1 && b.1.chars().all(|c| !c.is_alphabetic() || c.is_uppercase());
            let hit = (gap == " " && !shouted && !untouchable(&pieces[i]) && !untouchable(&pieces[i + 1]) && a.2.is_empty() && b.0.is_empty())
                .then(|| UNIFY_PAIRS.iter().find(|(x, y, _)| a.1.eq_ignore_ascii_case(x) && b.1.eq_ignore_ascii_case(y)))
                .flatten();
            if let Some((_, _, to)) = hit {
                let to = voiced(style, to).unwrap_or(to);
                words[i] = format!("{}{}{}", a.0, same_case(&a.1, to), b.2);
                words.remove(i + 1);
                spaces.remove(i + 1);
                pieces.remove(i + 1);
            }
            i += 1;
        }
        // A mark on its own after a word ("what ?") goes on the word.
        let mut i = 1;
        while i < words.len() {
            if spaces[i] == " " && ["?", "!", ".", ",", ";", ":", "?!", "!?"].contains(&pieces[i].as_str()) {
                let mark = words.remove(i);
                words[i - 1].push_str(&mark);
                spaces.remove(i);
                pieces.remove(i);
            } else {
                i += 1;
            }
        }
        // "…" for a style that uses it (never in links and the like).
        if style.ellipsis {
            for (w, p) in words.iter_mut().zip(&pieces) {
                if !untouchable(p) {
                    *w = w.replace("...", "…");
                }
            }
        }
        // A calm style has no exclamation marks.
        if style.calm {
            for (w, p) in words.iter_mut().zip(&pieces) {
                let base = w.trim_end_matches('!');
                if untouchable(p) || base.len() == w.len() || base.is_empty() || base.ends_with('?') {
                    continue;
                }
                *w = if base.ends_with('.') { base.to_owned() } else { format!("{base}.") };
            }
        }
        // Each sentence starts with a capital (or, for a lowercase style,
        // without one).
        for i in 0..words.len() {
            let starts = if i == 0 { first } else { ends_sentence(&words[i - 1]) || spaces[i].contains('\n') };
            if starts && !untouchable(&pieces[i]) {
                words[i] = if style.lowercase { lowercased(&words[i]) } else { capitalized(&words[i]) };
            }
        }
        // Everything in lowercase, for a style that writes so.
        if style.all_lower {
            for (w, p) in words.iter_mut().zip(&pieces) {
                if !untouchable(p) {
                    *w = w.to_lowercase();
                }
            }
        }
        // "dont", "im" for a style without apostrophes.
        if style.no_apostrophes {
            for (w, p) in words.iter_mut().zip(&pieces) {
                if !untouchable(p) {
                    *w = no_apostrophes(w);
                }
            }
        }
        // "!!" and "??" for a loud one.
        if style.loud {
            for (w, p) in words.iter_mut().zip(&pieces) {
                let end = w.chars().last();
                let before = w.chars().rev().nth(1);
                if !untouchable(p) && matches!(end, Some('!' | '?')) && before.is_some_and(char::is_alphanumeric) {
                    w.push(end.unwrap_or('!'));
                }
            }
        }
        // And no "?" at the end, for a style that leaves it off.
        if style.no_question && last && pieces.last().is_some_and(|p| !untouchable(p)) && let Some(w) = words.last_mut() {
            let base = w.trim_end_matches('?');
            if base.len() != w.len() && base.chars().last().is_some_and(char::is_alphanumeric) {
                *w = base.to_owned();
            }
        }
        // Furry: laughter ending the message as "xD", and now and then
        // "!" ending it as " xD".
        if style.furry && last && pieces.last().is_some_and(|p| !untouchable(p)) && let Some(w) = words.last_mut() {
            let (before, word, after) = core(w);
            if laugh(&word.to_lowercase()).is_some() && after.chars().all(|c| matches!(c, '!' | '.')) {
                *w = format!("{before}xD");
            } else if w.ends_with('!') && !w.ends_with("!!") && w.chars().rev().nth(1).is_some_and(char::is_alphabetic) && one_in(3) {
                w.pop();
                w.push_str(" xD");
            }
        }
        // And the message doesn't end in a full stop (or, for a style
        // that uses one, a message ending in a word gets one).
        if last && pieces.last().is_some_and(|p| !untouchable(p)) && let Some(w) = words.last_mut() {
            if !style.full_stop && w.ends_with('.') && !w.ends_with("..") && w.chars().rev().nth(1).is_some_and(|c| c.is_alphabetic() || c == ')' || c == '"') {
                w.pop();
            } else if style.full_stop && w.chars().last().is_some_and(char::is_alphabetic) && laugh(&w.to_lowercase()).is_none() {
                w.push('.');
            }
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

/// `single`: the whole message; `opening`: its first word.
fn piece(p: &str, fix: bool, unify: bool, style: &Style, own: &Words, single: bool, opening: bool) -> String {
    let p = if fix { apostrophes(p) } else { p.to_owned() };
    let (before, word, after) = core(&p);
    if word.is_empty() || word.contains(['"']) {
        return p;
    }
    // Your own list first: kept as typed, or changed as you said.
    let lower = word.to_lowercase();
    if own.keep.contains(&lower) {
        return p;
    }
    if let Some((_, to)) = own.swaps.iter().find(|(a, _)| *a == lower) {
        return format!("{before}{}{after}", same_case(&word, answer(to)));
    }
    // What a rule of yours made ("going to = gonna") stays so.
    if own.swaps.iter().any(|(_, to)| to.iter().any(|t| t.to_lowercase() == lower)) {
        return p;
    }
    if unify && let Some(l) = laugh(&word.to_lowercase()) {
        let l = match &style.laugh {
            Some(own) if l != "XD" => own.as_str(),
            _ => l,
        };
        let to = if l == "XD" { l.to_owned() } else { same_case(&word, l) };
        return format!("{before}{to}{after}");
    }
    // Stretched ("sooo"): the plain word, when there is one.
    let (p, word) = match unify.then(|| unstretch(&word)).flatten() {
        Some(w) => (format!("{before}{w}{after}"), w),
        None => (p, word),
    };
    // Shouty or mixed-case words (names, "OwO") are left alone, except one
    // that's all capitals (kept so).
    let caps = word.chars().filter(|c| c.is_uppercase()).count();
    let letters = word.chars().filter(|c| c.is_alphabetic()).count();
    let first_only = caps == 1 && word.chars().next().is_some_and(char::is_uppercase);
    if caps > 0 && !first_only && caps != letters {
        return p;
    }
    let lower = word.to_lowercase().replace('\u{2019}', "'");
    // A capital letter on its own ("vitamin K", "plan R") isn't chat shorthand.
    let unify = unify && !(word.chars().count() == 1 && word.chars().all(char::is_uppercase));
    let spelling = || SPELLING.iter().find_map(|&(uk, us)| if style.british { (lower == us && !NOT_BRITISH.contains(&us)).then_some((us, uk)) } else { (lower == uk).then_some((uk, us)) });
    let found = fix
        .then(|| FIXES.iter().find(|(a, _)| *a == lower).copied())
        .flatten()
        .or_else(|| unify.then(|| UNIFY.iter().find(|(a, _)| *a == lower).copied().or_else(spelling)).flatten());
    // The account's own "okay", "thx", "yep"…
    let canon = found.map_or(lower.as_str(), |(_, to)| to);
    // "no" in "no time" isn't the answer "no": only one on its own.
    // A greeting opening the message ("hi lol", "bye all") is one; "no"
    // opening it often isn't ("no problem").
    let alone = single || !after.is_empty() || lower != canon || (opening && canon != "no") || family(canon).is_none_or(|(k, _, _)| !ALONE_ONLY.contains(k));
    if unify && alone && let Some(v) = voiced(style, canon) {
        return format!("{before}{}{after}", same_case(&word, v));
    }
    match found {
        // A lone "I" stays capital; "Im" → "I'm".
        Some((_, to)) => format!("{before}{}{after}", if to.starts_with("I") && lower.starts_with('i') { to.to_owned() } else { same_case(&word, to) }),
        None => p,
    }
}

/// "don't" → "dont": apostrophes between letters left out.
fn no_apostrophes(w: &str) -> String {
    let c: Vec<char> = w.chars().collect();
    c.iter()
        .enumerate()
        .filter(|&(i, ch)| {
            !(matches!(ch, '\'' | '\u{2019}') && i > 0 && c[i - 1].is_alphabetic() && c.get(i + 1).is_some_and(|n| n.is_alphabetic()))
        })
        .map(|(_, ch)| ch)
        .collect()
}

/// "hi,how" → "hi, how": a missing space after a comma (between letters).
fn comma_space(p: &str) -> String {
    let c: Vec<char> = p.chars().collect();
    let mut out = String::with_capacity(p.len() + 2);
    for (i, &ch) in c.iter().enumerate() {
        out.push(ch);
        if ch == ',' && i > 0 && c[i - 1].is_alphabetic() && c.get(i + 1).is_some_and(|n| n.is_alphabetic()) {
            out.push(' ');
        }
    }
    out
}

/// Your own phrases ("you lot = you all"), whole words only, any case.
fn phrases(text: &str, own: &Words) -> String {
    let mut text = text.to_owned();
    // Phrases, and marks (":) = :3", "! = !!"), which a word-by-word pass can't see.
    let marks_only = |a: &str| !a.chars().any(char::is_alphanumeric);
    for (from, to) in own.swaps.iter().filter(|(a, _)| a.contains(' ') || marks_only(a)) {
        let mut out = String::with_capacity(text.len());
        let lower = text.to_ascii_lowercase();
        let mut at = 0;
        while let Some(i) = lower[at..].find(from.as_str()).map(|i| i + at) {
            let end = i + from.len();
            let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
            if marks_only(from) || (edge(text[..i].chars().last()) && edge(text[end..].chars().next())) {
                out.push_str(&text[at..i]);
                out.push_str(&same_case(&text[i..end], answer(to)));
            } else {
                out.push_str(&text[at..end]);
            }
            at = end;
        }
        out.push_str(&text[at..]);
        text = out;
    }
    text
}

/// Laughter, in one form for everyone: "haha", "lol" or "XD".
fn laugh(w: &str) -> Option<&'static str> {
    let w = w.trim_end_matches(['\'', '\u{2019}']);
    let n = w.chars().count();
    let only = |set: &[char], min: usize| n >= min && w.chars().all(|c| set.contains(&c));
    if matches!(w, "lol" | "lool" | "loool" | "lolol" | "lololol" | "lolz" | "lul" | "lel" | "rofl" | "roflmao" | "lmfao" | "lmaof") || (w.starts_with("lmao") && w[4..].chars().all(|c| c == 'o')) {
        return Some("lol");
    }
    if w.starts_with('x') && w.len() >= 2 && w[1..].chars().all(|c| c == 'd') {
        return Some("XD");
    }
    // kkkk (Portuguese), rsrs, www (Japanese), ㅋㅋ (Korean).
    if only(&['k'], 3) || only(&['w'], 3) || only(&['ㅋ'], 2) || only(&['ㅎ'], 2) || (n >= 4 && n.is_multiple_of(2) && w.chars().collect::<Vec<_>>().chunks(2).all(|c| c == ['r', 's'])) {
        return Some("haha");
    }
    // ha, he, hi, ja, je, ji repeated (hehe, jajaja, ahahah, hahah).
    let c: Vec<char> = w.chars().collect();
    let mut i = usize::from(c.first().is_some_and(|x| matches!(x, 'a' | 'e' | 'i')));
    let mut pairs = 0;
    while i + 1 < c.len() && matches!(c[i], 'h' | 'j') && matches!(c[i + 1], 'a' | 'e' | 'i') {
        pairs += 1;
        i += 2;
    }
    if i + 1 == c.len() && matches!(c[i], 'h' | 'j') {
        i += 1;
    }
    (pairs >= 2 && i == c.len()).then_some("haha")
}

/// A stretched word ("sooo", "yesss", "goood") as the word it stretches,
/// when that's a word; made-up ones ("awroooo") aren't changed.
fn unstretch(word: &str) -> Option<String> {
    let chars: Vec<char> = word.chars().collect();
    let stretched = chars.windows(3).any(|w| w[0] == w[1] && w[1] == w[2] && w[0].is_alphabetic());
    if !stretched {
        return None;
    }
    let squeeze = |keep: usize| {
        let mut out = String::new();
        let mut run = 0;
        let mut prev = '\0';
        for &c in &chars {
            run = if c.to_lowercase().eq(prev.to_lowercase()) { run + 1 } else { 1 };
            prev = c;
            if run <= keep {
                out.push(c);
            }
        }
        out
    };
    [squeeze(2), squeeze(1)].into_iter().find(|w| crate::spell::known(w))
}

/// A smiley the furry way.
fn furry_face(e: &str) -> &'static str {
    match e {
        ":)" => ":3",
        ";)" => ";3",
        _ => "xD",
    }
}

/// True one time in `n`, at random.
fn one_in(n: u8) -> bool {
    let mut b = [0u8; 1];
    getrandom::fill(&mut b).is_ok() && b[0] % n == 0
}

/// The forms emoticons are evened out to.
const CANON_SMILEYS: [&str; 8] = [":)", ":(", ":D", ";)", ":P", ":/", ":|", ":O"];

/// Emoticons drawn with a nose or the other way round, in one form.
fn emoticon(p: &str) -> Option<&'static str> {
    Some(match p {
        ":-)" | "=)" | ":]" | "(:" | "=]" | ":^)" => ":)",
        ":-(" | "=(" | ":[" | "):" => ":(",
        ":-D" | "=D" => ":D",
        ";-)" | ";]" | "(;" => ";)",
        ":-P" | ":p" | ":-p" | "=P" | "=p" => ":P",
        ":-/" | "=/" | ":\\" | ":-\\" => ":/",
        ":-|" | "=|" => ":|",
        ":-O" | ":o" | ":-o" => ":O",
        _ => return None,
    })
}

/// Marks that come from the keyboard rather than the writer: curly quotes,
/// « », long dashes and odd spaces, in their plain forms.
fn typography(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{2018}' | '\u{2019}' | '\u{201B}' | '\u{2032}' => out.push('\''),
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{00AB}' | '\u{00BB}' | '\u{2033}' => out.push('"'),
            '\u{00A0}' | '\u{202F}' | '\u{2009}' | '\u{2007}' | '\u{2002}' | '\u{2003}' => out.push(' '),
            '\u{2013}' | '\u{2014}' | '\u{2015}' => {
                if !out.ends_with(' ') && !out.is_empty() {
                    out.push(' ');
                }
                out.push('-');
                if chars.peek().is_some_and(|n| !n.is_whitespace()) {
                    out.push(' ');
                }
            }
            _ => out.push(c),
        }
    }
    out.replace(" -- ", " - ")
}

/// Whether a word ends a sentence ("end." but not "wait...").
fn ends_sentence(w: &str) -> bool {
    let w = w.trim_end_matches(['"', ')', '\'']);
    (w.ends_with(['.', '!', '?']) && !w.ends_with("..")) || w.ends_with("?!")
}

/// A sentence's first word with a capital, when it's a plain lowercase
/// word (made-up ones like "owo" and "nya" stay as they are).
/// A word from the lists a style picks from ("heya", "cya", "awroof"):
/// a word, though the spelling list doesn't have it.
fn listed(word: &str) -> bool {
    family(word).is_some() || [&OKS[..], &THANKS[..], &YESES[..]].iter().any(|l| l.contains(&word))
}

fn capitalized(p: &str) -> String {
    let (before, word, after) = core(p);
    let lower = word.chars().all(|c| !c.is_alphabetic() || c.is_lowercase());
    if word.is_empty() || !lower || !(crate::spell::known(&word) || laugh(&word).is_some() || listed(&word)) {
        return p.to_owned();
    }
    let mut c = word.chars();
    let w: String = c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default();
    format!("{before}{w}{after}")
}

/// A sentence's first word without its capital, for a lowercase style
/// ("I" and names that aren't also words stay).
fn lowercased(p: &str) -> String {
    let (before, word, after) = core(p);
    let mut c = word.chars();
    let capital_first = c.next().is_some_and(char::is_uppercase) && c.all(|c| !c.is_alphabetic() || c.is_lowercase());
    let lower = word.to_lowercase();
    if !capital_first || word == "I" || word.starts_with("I'") || !(crate::spell::known(&lower) || laugh(&lower).is_some() || listed(&lower)) {
        return p.to_owned();
    }
    format!("{before}{}{after}", word.to_lowercase())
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
    use super::{Style, TEMPLATES, Words, template, tidy, tidy_keeping, with_template_rules};

    fn tidy_(text: &str, fix: bool, style: Option<&Style>) -> String {
        tidy(text, fix, style, &Words::default())
    }

    #[test]
    fn mentioned_names_keep_their_capitals() {
        let quiet = Style { all_lower: true, lowercase: true, ..Style::PLAIN };
        let keep = ["Tod Smith".to_owned(), "Mira".to_owned()];
        let out = tidy_keeping("Hey Tod Smith and Mira, Look", false, Some(&quiet), &Words::default(), &keep);
        assert_eq!(out, "hey Tod Smith and Mira, look");
        // Without the names it's all lowercase, as before.
        assert_eq!(tidy_keeping("Hey Tod", false, Some(&quiet), &Words::default(), &[]), "hey tod");
    }

    #[test]
    fn light_fixes_only_fix_plain_typos() {
        let f = |t: &str| tidy_(t, true, None);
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
        assert_eq!(tidy_("teh  yall!!!", false, None), "teh  yall!!!");
    }

    #[test]
    fn unifying_leaves_playful_words() {
        let u = |t: &str| tidy_(t, false, Some(&Style::PLAIN));
        assert_eq!(u("Y'all gonna love this colour!!!"), "You all going to love this color!");
        assert_eq!(u("hey you guys, I'm fixin' to leave"), "Hey you all, I'm about to leave");
        assert_eq!(u("OwO what's this? awroo~ nya :3 uwu"), "OwO what's this? awroo~ nya :3 uwu");
        assert_eq!(u("wait.....  what??"), "Wait... what?");
        assert_eq!(u("my Mum"), "My Mom");
        // Line breaks stay.
        assert_eq!(u("one\n\ntwo"), "One\n\nTwo");
        assert_eq!(tidy_("teh yall", true, Some(&Style::PLAIN)), "The you all");
    }

    #[test]
    fn unifying_evens_out_habits() {
        let u = |t: &str| tidy_(t, false, Some(&Style::PLAIN));
        // Laughter.
        for l in ["hahaha", "hehe", "jajaja", "ahahah", "kkkkk", "rsrsrs", "hihihi", "hahah"] {
            assert_eq!(u(&format!("ok {l}")), "Ok haha", "{l}");
        }
        assert_eq!(u("ok lmaooo"), "Ok lol");
        assert_eq!(u("ok LOL"), "Ok LOL");
        assert_eq!(u("ok xDDD"), "Ok XD");
        assert_eq!(u("ha he"), "Ha he");
        // Emoticons; playful ones stay.
        assert_eq!(u("nice :-) =) (:"), "Nice :) :) :)");
        assert_eq!(u("sure :3 >w< ^^"), "Sure :3 >w< ^^");
        // Stretched words, only when the short one is a word.
        assert_eq!(u("sooo goood, yesss"), "So good, yes");
        assert_eq!(u("awroooo"), "awroooo");
        // The keyboard's marks.
        assert_eq!(u("it\u{2019}s \u{201C}fine\u{201D}\u{00A0}\u{2014}really"), "It's \"fine\" - really");
        assert_eq!(u("what ? no !"), "What? No!");
        // Sentences start with a capital; the end has no full stop.
        assert_eq!(u("hello there. how are you? fine."), "Hello there. How are you? Fine");
        assert_eq!(u("see you..."), "See you...");
        assert_eq!(u("owo hi"), "owo hi");
        // Code and links stay as they are.
        assert_eq!(u("run `ls -- x.` now."), "Run `ls -- x.` now");
        assert_eq!(u("see https://x.org/a."), "See https://x.org/a.");
    }

    #[test]
    fn an_account_can_write_its_own_way() {
        let own = Style { laugh: Some("hehe".into()), lowercase: true, full_stop: true, british: true, nose: true, ..Style::PLAIN };
        let o = |t: &str| tidy_(t, false, Some(&own));
        assert_eq!(o("Hahaha that color is great :) lmao"), "hehe that colour is great :-) hehe");
        assert_eq!(o("Sure. See you later"), "sure. see you later.");
        assert_eq!(o("I think so?"), "I think so?");
        // The same message from two styles reads differently.
        let plain = tidy_("hahaha the colour is nice.", false, Some(&Style::PLAIN));
        assert_eq!(plain, "Haha the color is nice");
        assert_ne!(plain, o("hahaha the colour is nice."));
        // Styles picked at random vary.
        assert!((0..40).map(|_| Style::random()).collect::<Vec<_>>().windows(2).any(|w| w[0] != w[1]));
    }

    #[test]
    fn more_habits_of_its_own() {
        let own = Style { ok: Some("okay".into()), thanks: Some("thx".into()), yes: Some("yep".into()), emoji: true, ellipsis: true, calm: true, laugh: Some("lmfao".into()), ..Style::PLAIN };
        let o = |t: &str| tidy_(t, false, Some(&own));
        assert_eq!(o("ok thank you! yeah :)"), "Okay thx. Yep 🙂");
        assert_eq!(o("k, ty... great!!! really?!"), "Okay, thx… great. Really?!");
        assert_eq!(o("haha"), "Lmfao");
        // Links keep their marks.
        assert_eq!(o("see https://a.org/x...!"), "See https://a.org/x...!");
    }

    #[test]
    fn more_habits_are_evened_out() {
        let u = |t: &str| tidy_(t, false, Some(&Style::PLAIN));
        assert_eq!(u("yep i do not know, nope"), "Yeah i don't know, no");
        assert_eq!(u("I do NOT agree"), "I do NOT agree");
        assert_eq!(u("hi,how are you"), "Hi, how are you");
        assert_eq!(u("ty, cya tmrw"), "Thanks, see you tomorrow");
        assert_eq!(u("we cancelled the catalogue"), "We canceled the catalog");
        assert_eq!(u("1,000 and a,b"), "1,000 and a, b");
        assert_eq!(u("vitamin K is r good, k"), "Vitamin K is are good, ok");
    }

    #[test]
    fn your_own_list_comes_first() {
        let own = Words::parse("# mine\ngonna\nwhatcha = what are you\nyou lot -> you folks\nfab → great");
        assert_eq!(own.keep, ["gonna"]);
        let t = |s: &str| tidy(s, false, Some(&Style::PLAIN), &own);
        assert_eq!(t("gonna go, whatcha doing"), "Gonna go, what are you doing");
        assert_eq!(t("you lot are fab"), "You folks are great");
        // On its own too, with everything else off.
        assert_eq!(tidy("Whatcha up to", false, None, &own), "What are you up to");
        assert_eq!(tidy("allotment", false, None, &own), "allotment");
    }

    #[test]
    fn words_of_its_own_and_new_habits() {
        let mut picks = std::collections::BTreeMap::new();
        for (k, v) in [("no", "nah"), ("hi", "heya"), ("you", "u"), ("tomorrow", "tmrw"), ("bye", "cya")] {
            picks.insert(k.to_owned(), v.to_owned());
        }
        let style = Style { picks, ..Style::PLAIN };
        let t = |s: &str| tidy_(s, false, Some(&style));
        assert_eq!(t("hey, cya tomorrow"), "Heya, cya tmrw");
        assert_eq!(t("bye, I'll see you then"), "Cya, I'll see u then");
        assert_eq!(t("nope"), "Nah");
        assert_eq!(t("no, thanks"), "Nah, thanks");
        // "no" that isn't an answer stays.
        assert_eq!(t("there's no time"), "There's no time");
        assert_eq!(t("hi there"), "Heya there");
        let quiet = Style { all_lower: true, no_apostrophes: true, no_question: true, ..Style::PLAIN };
        assert_eq!(tidy_("I don't know, IS IT? https://x.org/It's", false, Some(&quiet)), "i dont know, is it? https://x.org/It's");
        assert_eq!(tidy_("Is it ok?", false, Some(&quiet)), "is it ok");
        let loud = Style { loud: true, ..Style::PLAIN };
        assert_eq!(tidy_("great! really?", false, Some(&loud)), "Great!! Really??");
        assert_eq!(tidy_("what?!", false, Some(&loud)), "What?!");
    }

    #[test]
    fn british_leaves_words_with_other_meanings() {
        let uk = Style { british: true, ..Style::PLAIN };
        assert_eq!(tidy_("check that file, the color program", false, Some(&uk)), "Check that file, the colour program");
        assert_eq!(tidy_("I tire of the meter", false, Some(&uk)), "I tire of the meter");
        assert_eq!(tidy_("a cheque", false, Some(&Style::PLAIN)), "A check");
    }

    #[test]
    fn a_rule_can_have_several_answers() {
        let own = Words::parse("so > anyways | any who\nso > anyhow\nkinda -> sort of\nhey → yo");
        assert_eq!(own.swaps[0], ("so".to_owned(), vec!["anyways".to_owned(), "any who".to_owned(), "anyhow".to_owned()]));
        assert_eq!(own.swaps[1].1, ["sort of"]);
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..200 {
            seen.insert(tidy("so, hey", false, None, &own));
        }
        assert_eq!(seen.into_iter().collect::<Vec<_>>(), ["any who, yo", "anyhow, yo", "anyways, yo"]);
    }

    #[test]
    fn the_furry_style() {
        let f = Style::furry();
        let t = |s: &str| tidy(s, false, Some(&f), &Words::default());
        assert_eq!(t("hi"), "Awroof");
        assert!(["Awroof!", "Awroof xD"].contains(&t("hey!").as_str()));
        assert_eq!(t("ok see you later"), "Oki see you later");
        assert_eq!(t("a little bit crazy"), "A lil bit crazy");
        assert_eq!(t("aww that's cute :)"), "Naww that's cute :3");
        assert_eq!(t("are you falling for me ;)"), "Are you falling for me ;3");
        assert_eq!(t("that was funny haha"), "That was funny xD");
        assert_eq!(t("haha what a day"), "Lmao what a day");
        assert_eq!(t("noooo :("), "No :(");
        // "!" at the end is now and then " xD", never anything else.
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..200 {
            seen.insert(t("good night!"));
        }
        assert_eq!(seen.into_iter().collect::<Vec<_>>(), ["Good night xD", "Good night!"]);
        // Shuffle never picks the furry words.
        for _ in 0..300 {
            let r = Style::random();
            assert!(!r.furry && r.ok.as_deref() != Some("oki") && r.picks.get("hi").map(String::as_str) != Some("awroof"));
        }
    }

    #[test]
    fn templates() {
        let words = |i: usize| {
            let (style, rules) = template(i).unwrap();
            (style, Words::parse(&with_template_rules("", TEMPLATES[i], rules)))
        };
        let (f, fw) = words(0);
        // (Its random endings now and then: ":3", "~", "OwO", "xD".)
        assert!(tidy("hi lol", false, Some(&f), &fw).starts_with("Awroof xD"));
        assert!(tidy("bye all", false, Some(&f), &fw).starts_with("Bye all"));
        for _ in 0..20 {
            let t = tidy("my feet hurt", false, Some(&f), &fw);
            assert!(["My foots hurted", "My foots owie", "My paws hurted", "My paws owie"].iter().any(|w| t.starts_with(w)), "{t}");
            let t = tidy("wow", false, Some(&f), &fw);
            assert!(t.starts_with("OwO") || t.to_lowercase().starts_with("wowie"), "{t}");
        }
        let (z, zw) = words(1);
        assert_eq!(tidy("Honestly that was really great", false, Some(&z), &zw), "ngl that was fr fire");
        let (a, aw) = words(2);
        assert_eq!(tidy("Hey, that's weird", false, Some(&a), &aw), "wsg, thats sus");
        let (m, mw) = words(3);
        assert!(["That's hilarious 😂", "That's hilarious lol"].contains(&tidy("that's funny lol", false, Some(&m), &mw).as_str()));
        let (b, bw) = words(4);
        assert_eq!(tidy("ok see you", false, Some(&b), &bw), "Okay talk soon.");
        // Picking another template swaps its block only.
        let mine = "so > anyways";
        let once = with_template_rules(mine, "Gen Z", template(1).unwrap().1);
        let twice = with_template_rules(&once, "Boomer", template(4).unwrap().1);
        assert!(twice.starts_with("so > anyways\n\n# template: Boomer") && !twice.contains("fr") && twice.ends_with("# end of template"));
        assert_eq!(with_template_rules(&twice, "Furry", ""), mine);
    }

    #[test]
    fn starts_and_ends() {
        let w = Words::parse("[end] > xD\n[start] > awroof");
        assert_eq!(tidy("Hey there", false, None, &w), "Awroof hey there xD");
        assert_eq!(tidy("ok", false, None, &w), "awroof ok xD");
        // Not twice, and "~" goes straight on.
        assert_eq!(tidy("lol xD", false, None, &Words::parse("[end] > xD")), "lol xD");
        assert_eq!(tidy("night", false, None, &Words::parse("[end] > ~")), "night~");
        // A chance: sometimes, not always.
        let w = Words::parse("[end 50%] > :3");
        let seen: std::collections::BTreeSet<String> = (0..200).map(|_| tidy("hi", false, None, &w)).collect();
        assert_eq!(seen.into_iter().collect::<Vec<_>>(), ["hi", "hi :3"]);
        // Never added to commands, and the word "end" is still a word.
        assert_eq!(tidy("/me waves", false, None, &Words::parse("[end] > xD")), "/me waves");
        assert_eq!(tidy("the end", false, None, &Words::parse("end > fin\n[end] > !")), "the fin!");
        // The furry template is heavier now.
        let (f, rules) = template(0).unwrap();
        let fw = Words::parse(&with_template_rules("", "Furry", rules));
        let out = tidy("I'm so tired, good night friend", false, Some(&f), &fw);
        assert!(out.contains("eep") && (out.contains("nini") || out.contains("night night")) && out.contains("fren"), "{out}");
    }

    #[test]
    fn an_accounts_own_rules_come_first() {
        let own = Words::parse("going to = gonna\nawesome = sick\n:) = :3\n! = !!").then(Words::parse("awesome = great\nfab = great"));
        assert_eq!(tidy("I'm going to say awesome :) and fab!", false, None, &own), "I'm gonna say sick :3 and great!!");
        // Even when everything else is evened out ("gonna" would be "going to").
        assert_eq!(tidy("I'm going to go", false, Some(&Style::PLAIN), &own), "I'm gonna go");
    }
}
