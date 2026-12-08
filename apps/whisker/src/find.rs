//! Finding messages in the open room: a slim bar under the room's name
//! (the magnifier there, or Ctrl+F), never in the way otherwise. It looks
//! through what's loaded here (also the room's file list), then back
//! through the room's history by itself (kept apart from the chat), so
//! encrypted rooms are searched too and the server is asked for nothing
//! but history. Every word typed must be there, in any order; capitals and
//! accents don't matter.

use super::*;

/// Pages of history (of [`PAGE`] events) find looks through by itself;
/// each "Look further back" goes as far again.
const FIND_PAGES: usize = 200;
/// Most messages find keeps from its look back.
const FIND_KEEP: usize = 50_000;

/// Find's own look back through the open room's history: kept apart from
/// the chat (which stays where it is) and kept while the room is open, so
/// the next words typed are looked for at once.
pub(crate) struct FindWalk {
    key: RoomKey,
    token: Option<String>,
    asked: bool,
    items: Vec<HistoryItem>,
    ids: HashSet<OwnedEventId>,
    /// How many pages it has looked through, and may.
    pages: usize,
    limit: usize,
    running: bool,
}

impl FindWalk {
    fn new(key: RoomKey) -> Self {
        Self { key, token: None, asked: false, items: Vec::new(), ids: HashSet::new(), pages: 0, limit: FIND_PAGES, running: false }
    }

    fn at_start(&self) -> bool {
        self.asked && self.token.is_none()
    }
}
/// Most results listed.
const MAX_HITS: usize = 200;

/// `s` lowercased, with accents taken off (é → e, ß → ss), and curly
/// apostrophes made straight, for matching.
pub(crate) fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars().flat_map(char::to_lowercase) {
        match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => out.push('a'),
            'ç' | 'ć' | 'č' => out.push('c'),
            'ď' | 'đ' => out.push('d'),
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' | 'ě' => out.push('e'),
            'ğ' => out.push('g'),
            'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' | 'ı' => out.push('i'),
            'ł' => out.push('l'),
            'ñ' | 'ń' | 'ň' => out.push('n'),
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => out.push('o'),
            'ř' => out.push('r'),
            'ś' | 'š' | 'ş' => out.push('s'),
            'ť' | 'ţ' => out.push('t'),
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => out.push('u'),
            'ý' | 'ÿ' => out.push('y'),
            'ź' | 'ż' | 'ž' => out.push('z'),
            'ß' => out.push_str("ss"),
            'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"),
            '\u{2018}' | '\u{2019}' => out.push('\''),
            _ => out.push(c),
        }
    }
    out
}

/// The words of a search, folded.
pub(crate) fn words(q: &str) -> Vec<String> {
    fold(q).split_whitespace().map(str::to_owned).collect()
}

/// Whether a message has every word: in its text, who sent it, or its
/// file's name.
pub(crate) fn hit(words: &[String], m: &HistoryItem) -> bool {
    if words.is_empty() {
        return true;
    }
    let name = m.media.as_ref().map(|x| x.name.as_str()).unwrap_or_default();
    let hay = fold(&format!("{}\n{}\n{}", m.body, m.sender_label(), name));
    words.iter().all(|w| hay.contains(w.as_str()))
}

/// The part of a message to show for a hit: the line with the first word
/// found, cut to about 140 characters around it.
pub(crate) fn snippet(words: &[String], m: &HistoryItem) -> String {
    let body = if m.body.trim().is_empty() { m.media.as_ref().map(|x| x.name.clone()).unwrap_or_default() } else { m.body.clone() };
    let line = body
        .lines()
        .find(|l| words.iter().any(|w| fold(l).contains(w.as_str())))
        .or_else(|| body.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or_default()
        .trim();
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= 140 {
        return line.to_owned();
    }
    // Where the word is, near enough (folding keeps most letters one to one).
    let folded = fold(line);
    let at = words.iter().filter_map(|w| folded.find(w.as_str())).min().map_or(0, |b| folded[..b].chars().count()).min(chars.len());
    let start = at.saturating_sub(50);
    let end = (start + 140).min(chars.len());
    let mut s: String = chars[start..end].iter().collect();
    if start > 0 {
        s.insert(0, '…');
    }
    if end < chars.len() {
        s.push('…');
    }
    s
}

impl Ctl {
    /// The words typed in the bar changed.
    pub(crate) async fn find_search(&self, q: String) {
        self.show_find(&q);
        if !words(&q).is_empty() {
            self.walk_find().await;
        }
    }

    /// Looks back through the room's history for find, up to its limit,
    /// showing what turns up as it goes. Stops when the bar is emptied
    /// or closed, or another room opens.
    async fn walk_find(&self) {
        let Some((key, room)) = self.current_room().await else { return };
        {
            let mut st = self.st.lock().unwrap();
            let w = st.find_walk.get_or_insert_with(|| FindWalk::new(key.clone()));
            if w.key != key {
                *w = FindWalk::new(key.clone());
            }
            if w.running || w.at_start() || w.pages >= w.limit {
                return;
            }
            w.running = true;
        }
        self.ui(|u| u.set_find_busy(true));
        let mut since_shown = 0;
        loop {
            let token = {
                let st = self.st.lock().unwrap();
                match st.find_walk.as_ref().filter(|w| w.key == key) {
                    Some(w) if !w.at_start() && w.pages < w.limit => w.token.clone(),
                    _ => break,
                }
            };
            let page = match timeline::history_within(&room, token.clone(), PAGE, 1).await {
                Ok(page) => page,
                Err(e) => {
                    tracing::info!("find couldn't look further back in {}: {e:#}", key.1);
                    break;
                }
            };
            let done = {
                let mut st = self.st.lock().unwrap();
                let Some(w) = st.find_walk.as_mut().filter(|w| w.key == key) else { break };
                for m in page.items {
                    if w.items.len() < FIND_KEEP && w.ids.insert(m.event_id.clone()) {
                        w.items.push(m);
                    }
                }
                w.token = page.older.filter(|t| Some(t) != token.as_ref());
                w.asked = true;
                w.pages += 1;
                w.at_start() || w.pages >= w.limit
            };
            since_shown += 1;
            if since_shown >= 4 || done {
                since_shown = 0;
                let q = self.read(|u| if u.get_find_open() { u.get_find_query().to_string() } else { String::new() }).await.unwrap_or_default();
                if words(&q).is_empty() || self.current().as_ref() != Some(&key) {
                    break;
                }
                self.show_find(&q);
            }
            if done {
                break;
            }
        }
        if let Some(w) = self.st.lock().unwrap().find_walk.as_mut().filter(|w| w.key == key) {
            w.running = false;
        }
        self.ui(|u| u.set_find_busy(false));
        let q = self.read(|u| u.get_find_query().to_string()).await.unwrap_or_default();
        self.show_find(&q);
    }

    /// Lists what matches in the open room, newest first.
    pub(crate) fn show_find(&self, q: &str) {
        let Some(key) = self.current() else { return };
        let words = words(q);
        let (hits, total, more, oldest) = {
            let st = self.st.lock().unwrap();
            let mut seen = HashSet::new();
            let loaded = st.messages.get(&key).into_iter().flatten();
            let files = st.files.as_ref().filter(|f| f.key == key).into_iter().flat_map(|f| f.items.iter());
            let walk = st.find_walk.as_ref().filter(|w| w.key == key);
            let walked = walk.into_iter().flat_map(|w| w.items.iter());
            let mut hits: Vec<&HistoryItem> = loaded
                .chain(walked)
                .chain(files)
                .filter(|m| !m.notice && !m.dev_only && !m.is_hidden_event() && !timeline::is_undecryptable(&m.body))
                .filter(|m| seen.insert(m.event_id.clone()))
                .filter(|m| !words.is_empty() && hit(&words, m))
                .collect();
            hits.sort_by_key(|m| std::cmp::Reverse(m.ts));
            let total = hits.len();
            let oldest = st.messages.get(&key).into_iter().flatten().chain(walk.into_iter().flat_map(|w| w.items.iter())).map(|m| m.ts).min();
            let more = match walk {
                Some(w) => !w.at_start(),
                None => matches!(st.older.get(&key), Some(Some(_))),
            };
            let rows: Vec<(String, String, String, String)> = hits
                .into_iter()
                .take(MAX_HITS)
                .map(|m| (m.event_id.to_string(), m.sender_label().to_owned(), format!("{}, {}", day_label(m.ts), fmt_time(m.ts)), snippet(&words, m)))
                .collect();
            (rows, total, more, oldest)
        };
        let back_to = oldest.map(day_label).unwrap_or_default();
        let status = match (words.is_empty(), total) {
            (true, _) => String::new(),
            (false, 0) if more => format!("Nothing found back to {back_to}."),
            (false, 0) => "Nothing found.".to_owned(),
            (false, n) => {
                let found = if n == 1 { "1 found".to_owned() } else if n > MAX_HITS { format!("{n} found, the newest {MAX_HITS} listed") } else { format!("{n} found") };
                if more { format!("{found}, back to {back_to}") } else { found }
            }
        };
        self.ui(move |u| {
            let items: Vec<FindItem> = hits
                .into_iter()
                .map(|(id, who, when, text)| {
                    let (initial, hue) = initial_hue(&who);
                    FindItem { id: s(id), who: s(who), when: s(when), text: s(text), initial, hue }
                })
                .collect();
            u.set_find_results(ModelRc::new(VecModel::from(items)));
            u.set_find_status(s(status));
            u.set_find_has_more(more);
        });
    }

    /// "Look further back": as far again through the room's history.
    pub(crate) async fn find_older(&self) {
        let Some(key) = self.current() else { return };
        {
            let mut st = self.st.lock().unwrap();
            let w = st.find_walk.get_or_insert_with(|| FindWalk::new(key.clone()));
            if w.key != key {
                *w = FindWalk::new(key.clone());
            }
            w.limit = w.pages + FIND_PAGES;
        }
        self.walk_find().await;
    }

    /// A result clicked: the chat goes to it.
    pub(crate) async fn find_go(&self, id: String) {
        let Some((key, room)) = self.current_room().await else { return };
        let Ok(target) = OwnedEventId::try_from(id) else { return };
        self.jump_to(&key, &room, target).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{fold, words};

    #[test]
    fn folding_ignores_case_and_accents() {
        assert_eq!(fold("Crème Brûlée STRAẞE it’s"), "creme brulee strasse it's");
        assert_eq!(words("  Café   NOIR "), ["cafe", "noir"]);
    }
}
