//! Bookmarks in the app: the Bookmark entry on a message, the small mark on
//! bookmarked ones, and the Bookmarks list (see `whisker_core::bookmarks`
//! for how they're kept and synced).

use super::*;
use whisker_core::bookmarks::{self, Bookmark, Synced};

/// One sync at a time: two at once could each put back a list without the
/// other's change.
static SYNCING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl Ctl {
    /// Reads the bookmarks of accounts just unlocked from their vaults, and
    /// lets go of those of accounts locked away.
    pub(crate) async fn load_bookmarks(&self) {
        let accounts = self.mgr.accounts().await;
        let missing: Vec<AccountSummary> = {
            let mut st = self.st.lock().unwrap();
            st.bookmarks.retain(|id, _| accounts.iter().any(|a| a.id == *id));
            st.writing.retain(|id, _| accounts.iter().any(|a| a.id == *id));
            accounts.iter().filter(|a| !st.bookmarks.contains_key(&a.id)).cloned().collect()
        };
        let mut fresh = Vec::new();
        for a in missing {
            let all: HashMap<String, Vec<Bookmark>> = self.mgr.extra(&a.vault, bookmarks::VAULT_KEY).await.unwrap_or_default();
            let list = all.get(&a.user_id).cloned().unwrap_or_default();
            let styles: HashMap<String, crate::writing::AccountWriting> = self.mgr.extra(&a.vault, crate::writing::VAULT_KEY).await.unwrap_or_default();
            let mut st = self.st.lock().unwrap();
            st.bookmarks.insert(a.id, list);
            st.writing.insert(a.id, styles.get(&a.user_id).cloned().unwrap_or_default());
            drop(st);
            fresh.push(a.id);
        }
        for id in fresh {
            let me = self.clone();
            self.spawn(async move {
                me.sync_bookmarks(id).await;
                me.sync_writing(id).await;
            });
        }
    }

    pub(crate) fn bookmarks_of(&self, account: AccountId) -> Vec<Bookmark> {
        self.st.lock().unwrap().bookmarks.get(&account).cloned().unwrap_or_default()
    }

    /// Keeps an account's list in its vault.
    async fn save_bookmarks(&self, account: AccountId) {
        let Some(a) = self.mgr.accounts().await.into_iter().find(|a| a.id == account) else { return };
        let list = self.bookmarks_of(account);
        let mut all: HashMap<String, Vec<Bookmark>> = self.mgr.extra(&a.vault, bookmarks::VAULT_KEY).await.unwrap_or_default();
        all.insert(a.user_id.clone(), list);
        if let Err(e) = self.mgr.set_extra(&a.vault, bookmarks::VAULT_KEY, &all).await {
            self.status(format!("Couldn't save your bookmarks: {e:#}"));
        }
    }

    /// Brings an account's bookmarks and the sealed copy on the server
    /// together (quietly: tried again the next time when it can't be now).
    pub(crate) async fn sync_bookmarks(&self, account: AccountId) {
        let Some(client) = self.mgr.client(account).await else { return };
        let _one = SYNCING.lock().await;
        let locks = self.locks.load(std::sync::atomic::Ordering::SeqCst);
        let local = self.bookmarks_of(account);
        match bookmarks::sync(&client, &local).await {
            Ok(Synced::Both(got)) => {
                let changed = {
                    let mut st = self.st.lock().unwrap();
                    if self.locks.load(std::sync::atomic::Ordering::SeqCst) != locks {
                        return;
                    }
                    st.bookmarks_local.remove(&account);
                    // Changed here while it was synced: kept too (it goes up next time).
                    let now = st.bookmarks.get(&account).cloned().unwrap_or_default();
                    let merged = bookmarks::merge(&now, &got, now_ms());
                    let changed = !bookmarks::same(&now, &merged);
                    st.bookmarks.insert(account, merged);
                    changed
                };
                if changed {
                    self.save_bookmarks(account).await;
                    self.bookmarks_changed(account);
                }
            }
            Ok(Synced::LocalOnly) => {
                self.st.lock().unwrap().bookmarks_local.insert(account);
            }
            Err(e) => tracing::info!("couldn't sync bookmarks: {e:#}"),
        }
        self.show_bookmark_note(account);
    }

    /// The list changed: the open room's marks and the open list follow.
    fn bookmarks_changed(&self, account: AccountId) {
        if self.st.lock().unwrap().account != Some(account) {
            return;
        }
        let me = self.clone();
        self.spawn(async move {
            me.show_messages().await;
            if me.ui.upgrade().is_some_and(|u| u.get_bookmarks_open()) {
                me.show_bookmarks().await;
            }
        });
    }

    fn show_bookmark_note(&self, account: AccountId) {
        let local = self.st.lock().unwrap().bookmarks_local.contains(&account);
        let note = if local {
            "Kept on this device only. Enter your recovery key (Settings → Security), or verify this device from another, to have them on all your devices."
        } else {
            ""
        };
        self.ui(move |u| u.set_bookmarks_note(s(note)));
    }

    /// Whether this message is bookmarked (for its row).
    pub(crate) fn is_bookmarked(st: &State, key: &RoomKey, event: &OwnedEventId) -> bool {
        st.bookmarks.get(&key.0).is_some_and(|l| bookmarks::has(l, key.1.as_str(), event.as_str()))
    }

    /// The Bookmark entry on a message: bookmarks it, or takes it away.
    pub(crate) async fn toggle_bookmark(&self, key: &RoomKey, m: &HistoryItem) {
        let (account, room) = (key.0, key.1.as_str());
        let room_name = self.read(|u| u.get_current_room_name().to_string()).await.unwrap_or_default();
        let added = {
            let mut st = self.st.lock().unwrap();
            let list = st.bookmarks.entry(account).or_default();
            if bookmarks::remove(list, room, m.event_id.as_str(), now_ms()) {
                false
            } else {
                let text = match &m.media {
                    Some(x) if !timeline::is_caption(&m.body) => x.name.clone(),
                    _ => m.body.clone(),
                };
                let media = match m.media.as_ref().map(|x| x.kind) {
                    None => 0,
                    Some(timeline::MediaKind::Image) => 1,
                    Some(timeline::MediaKind::Video) => 2,
                    Some(timeline::MediaKind::Audio) => 3,
                    Some(timeline::MediaKind::File) => 4,
                };
                let b = Bookmark {
                    room: room.to_owned(),
                    event: m.event_id.to_string(),
                    room_name,
                    sender: m.sender.to_string(),
                    sender_name: m.sender_label().to_owned(),
                    text,
                    media,
                    sent: u64::from(m.ts.get()),
                    saved: 0,
                    changed: 0,
                    removed: false,
                };
                bookmarks::add(list, b, now_ms());
                true
            }
        };
        self.update_message(key, &m.event_id);
        self.status(if added { "Bookmarked" } else { "Bookmark removed" });
        self.save_bookmarks(account).await;
        self.sync_bookmarks(account).await;
    }

    /// Opens the Bookmarks list (and syncs it).
    pub(crate) async fn open_bookmarks(&self) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        self.ui(|u| {
            u.set_bookmarks_query(s(""));
            u.set_bookmarks_open(true);
        });
        self.show_bookmarks().await;
        self.show_bookmark_note(account);
        self.sync_bookmarks(account).await;
    }

    pub(crate) async fn bookmarks_search(&self, _q: String) {
        self.show_bookmarks().await;
    }

    /// Fills the Bookmarks list: the open account's, those matching the
    /// search (in their text, who sent them or the room's name).
    pub(crate) async fn show_bookmarks(&self) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let q = self.read(|u| u.get_bookmarks_query().to_lowercase()).await.unwrap_or_default();
        let names: HashMap<String, String> = self.mgr.rooms(account).await.into_iter().filter(|r| !r.invite).map(|r| (r.room_id.to_string(), r.name)).collect();
        let list = self.bookmarks_of(account);
        let items: Vec<BookmarkItem> = bookmarks::shown(&list)
            .into_iter()
            .filter_map(|b| {
                let room_name = names.get(&b.room).cloned().unwrap_or_else(|| if b.room_name.is_empty() { "a room you left".to_owned() } else { b.room_name.clone() });
                let hit = q.is_empty() || [&b.text, &b.sender_name, &room_name].iter().any(|t| t.to_lowercase().contains(&q));
                if !hit {
                    return None;
                }
                let name = if b.sender_name.is_empty() { b.sender.clone() } else { b.sender_name.clone() };
                let (initial, hue) = initial_hue(&name);
                let sent = MilliSecondsSinceUnixEpoch(UInt::new(b.sent).unwrap_or_default());
                let kind = ["", "Picture", "Video", "Audio", "File"].get(b.media as usize).copied().unwrap_or("");
                Some(BookmarkItem {
                    room: s(&b.room),
                    event: s(&b.event),
                    who: s(name),
                    place: s(room_name),
                    when: s(fmt_when(sent)),
                    text: s(if b.text.is_empty() { kind.to_owned() } else if kind.is_empty() { b.text.clone() } else { format!("{kind}: {}", b.text) }),
                    initial,
                    hue,
                    gone: !names.contains_key(&b.room),
                })
            })
            .collect();
        let total = bookmarks::shown(&list).len() as i32;
        self.ui(move |u| {
            u.set_bookmarks(ModelRc::new(VecModel::from(items)));
            u.set_bookmarks_total(total);
        });
    }

    /// A bookmark clicked: its room opens at the message.
    pub(crate) async fn bookmark_open(&self, room: String, event: String) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let (Ok(room_id), Ok(event_id)) = (OwnedRoomId::try_from(room), OwnedEventId::try_from(event)) else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some(r) = client.get_room(&room_id).filter(|r| r.state() == matrix_sdk::RoomState::Joined) else {
            return self.status("You're no longer in that room.");
        };
        self.ui(|u| {
            u.set_bookmarks_open(false);
            u.set_exploring(false);
            u.set_pane(2);
        });
        let key = (account, room_id.clone());
        if self.current().as_ref() != Some(&key) {
            self.select_room(room_id.to_string()).await;
        }
        self.jump_to(&key, &r, event_id).await;
    }

    /// The ✕ on a bookmark.
    pub(crate) async fn bookmark_remove(&self, room: String, event: String) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let gone = {
            let mut st = self.st.lock().unwrap();
            st.bookmarks.get_mut(&account).is_some_and(|l| bookmarks::remove(l, &room, &event, now_ms()))
        };
        if !gone {
            return;
        }
        self.show_bookmarks().await;
        if let (Ok(r), Ok(e)) = (OwnedRoomId::try_from(room), OwnedEventId::try_from(event)) {
            self.update_message(&(account, r), &e);
        }
        self.save_bookmarks(account).await;
        self.sync_bookmarks(account).await;
    }

    /// An account's writing, changed on its page in Settings: `what` is
    /// "mode" (0 as Settings → Spelling, 1 plain, 2 its own), "laugh", "ok",
    /// "thanks", "yes" or a key of `WORD_FAMILIES` (an index in its list), a
    /// switch ("lower", "stop", "uk", "nose", "emoji", "ellipsis", "calm",
    /// "all-lower", "no-apostrophes", "loud", "no-question", "furry": "1"/"0"),
    /// "rules" (its own word list), "shuffle" (new habits at random) or
    /// "template" (an index in `TEMPLATES`: its style, and its slang among
    /// the rules; the account writes in it).
    pub(crate) async fn set_account_writing(&self, id: String, what: String, value: String) {
        use crate::writing::{LAUGHS, OKS, Style, THANKS, WORD_FAMILIES, YESES};
        let Ok(id) = id.parse::<AccountId>() else { return };
        let Some(a) = self.mgr.accounts().await.into_iter().find(|a| a.id == id) else { return };
        let on = value == "1";
        let w = {
            let mut st = self.st.lock().unwrap();
            let w = st.writing.entry(id).or_default();
            if what == "rules" {
                w.words = value.trim_end().to_owned();
            }
            let own = w.own.get_or_insert_with(Style::random);
            match what.as_str() {
                "rules" => {}
                "mode" => w.mode = value.parse::<u8>().unwrap_or(0).min(2),
                "laugh" => own.laugh = value.parse::<usize>().ok().and_then(|i| LAUGHS.get(i)).map(|l| (*l).to_owned()),
                "lower" => own.lowercase = on,
                "stop" => own.full_stop = on,
                "uk" => own.british = on,
                "nose" => own.nose = on,
                "ok" => own.ok = value.parse::<usize>().ok().and_then(|i| OKS.get(i)).map(|l| (*l).to_owned()),
                "thanks" => own.thanks = value.parse::<usize>().ok().and_then(|i| THANKS.get(i)).map(|l| (*l).to_owned()),
                "yes" => own.yes = value.parse::<usize>().ok().and_then(|i| YESES.get(i)).map(|l| (*l).to_owned()),
                "emoji" => own.emoji = on,
                "ellipsis" => own.ellipsis = on,
                "calm" => own.calm = on,
                "all-lower" => own.all_lower = on,
                "no-apostrophes" => own.no_apostrophes = on,
                "loud" => own.loud = on,
                "no-question" => own.no_question = on,
                "shuffle" => *own = Style::random(),
                "template" => {
                    if let Some((style, _)) = value.parse::<usize>().ok().and_then(crate::writing::template) {
                        *own = style;
                    }
                }
                "furry" => own.furry = on,
                key => {
                    let Some((k, _, choices)) = WORD_FAMILIES.iter().find(|(k, _, _)| *k == key) else { return };
                    match value.parse::<usize>().ok().filter(|i| *i > 0).and_then(|i| choices.get(i)) {
                        Some(c) => own.picks.insert((*k).to_owned(), (*c).to_owned()),
                        None => own.picks.remove(*k),
                    };
                }
            }
            // A template is a style of its own, with its slang among the
            // account's rules.
            if what == "template"
                && let Some(i) = value.parse::<usize>().ok()
                && let Some((_, rules)) = crate::writing::template(i)
            {
                w.mode = 2;
                w.words = crate::writing::with_template_rules(&w.words, crate::writing::TEMPLATES[i], rules);
            }
            w.changed = now_ms().max(w.changed + 1);
            w.clone()
        };
        if let Err(e) = self.save_writing(&a, w.clone()).await {
            return self.settings_msg(format!("Couldn't save it: {e:#}"));
        }
        let me = self.clone();
        self.spawn(async move { me.sync_writing(id).await });
        // The page shows what was picked (a shuffle, say). An AI's page
        // isn't reopened: that would drop its unsaved settings.
        if a.kind == AccountKind::Agent {
            self.ui(move |u| {
                let mut f = u.get_account_form();
                if f.id.as_str() == id.to_string() {
                    crate::ctl::apply_style(&mut f, &w);
                    u.set_account_form(f);
                }
            });
        } else {
            self.open_settings(format!("account:{id}")).await;
        }
    }

    /// What a vault keeps for each of its accounts by user id (its writing
    /// style and bookmarks), taken along when the account moves to vault
    /// `to`: left behind, it was gone at the next unlock.
    pub(crate) async fn move_kept(&self, user: &str, from: &str, to: &str) {
        for key in [crate::writing::VAULT_KEY, bookmarks::VAULT_KEY] {
            let mut old: HashMap<String, serde_json::Value> = self.mgr.extra(from, key).await.unwrap_or_default();
            let Some(v) = old.remove(user) else { continue };
            let mut new: HashMap<String, serde_json::Value> = self.mgr.extra(to, key).await.unwrap_or_default();
            new.insert(user.to_owned(), v);
            let r = match self.mgr.set_extra(to, key, &new).await {
                Ok(()) => self.mgr.set_extra(from, key, &old).await,
                Err(e) => Err(e),
            };
            if let Err(e) = r {
                tracing::warn!("couldn't move what the vault keeps for the account ({key}): {e:#}");
            }
        }
    }

    /// Keeps an account's writing style in its vault.
    async fn save_writing(&self, a: &AccountSummary, w: crate::writing::AccountWriting) -> anyhow::Result<()> {
        let mut all: HashMap<String, crate::writing::AccountWriting> = self.mgr.extra(&a.vault, crate::writing::VAULT_KEY).await.unwrap_or_default();
        all.insert(a.user_id.clone(), w);
        self.mgr.set_extra(&a.vault, crate::writing::VAULT_KEY, &all).await
    }

    /// Brings an account's writing style and the sealed copy its other
    /// devices keep on the server together: the newer wins (quietly: tried
    /// again at the next unlock or change when it can't be now).
    pub(crate) async fn sync_writing(&self, account: AccountId) {
        use crate::writing::{AccountWriting, EVENT_TYPE, PURPOSE};
        let Some(client) = self.mgr.client(account).await else { return };
        let Some(w) = self.st.lock().unwrap().writing.get(&account).cloned() else { return };
        let Ok(value) = serde_json::to_value(&w) else { return };
        // A style set before this was kept (never stamped) still goes up
        // when the server has none; an untouched one never does.
        let changed = if w == AccountWriting::default() { 0 } else { w.changed.max(1) };
        match whisker_core::synced::sync(&client, EVENT_TYPE, PURPOSE, changed, &value).await {
            Ok(Some((_, v))) => {
                let Ok(newer) = serde_json::from_value::<AccountWriting>(v) else { return };
                {
                    let mut st = self.st.lock().unwrap();
                    let here = st.writing.entry(account).or_default();
                    // Changed here meanwhile: that stands (and goes up next time).
                    if here.changed >= newer.changed {
                        return;
                    }
                    *here = newer.clone();
                }
                let Some(a) = self.mgr.accounts().await.into_iter().find(|a| a.id == account) else { return };
                if let Err(e) = self.save_writing(&a, newer).await {
                    tracing::warn!("couldn't keep the writing style from another device: {e:#}");
                }
            }
            Ok(None) => {}
            Err(e) => tracing::debug!("writing style not synced: {e:#}"),
        }
    }
}
