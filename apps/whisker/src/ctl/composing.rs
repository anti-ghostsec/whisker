//! Notifications, typing, and the message box's suggestions.

use crate::*;

impl Ctl {
    /// Shows a desktop notification for a new message when it should:
    /// not our own (or our other accounts'), not old, not in the room you're
    /// looking at, not for an AI account, and following the room's setting
    /// (all messages, mentions only, or muted; by default DMs and mentions).
    pub(crate) async fn maybe_notify(&self, account: AccountId, room_id: OwnedRoomId, sender: OwnedUserId, sender_name: Option<String>, body: String, ts: MilliSecondsSinceUnixEpoch) {
        use matrix_sdk::notification_settings::RoomNotificationMode as Mode;
        let detail = notify::Detail::from_index(self.settings.lock().unwrap().notify_level);
        if detail == notify::Detail::Off || !self.st.lock().unwrap().synced.contains(&account) {
            return;
        }
        let age = MilliSecondsSinceUnixEpoch::now().get().saturating_sub(ts.get());
        if age > UInt::from(120_000u32) {
            return;
        }
        let key = (account, room_id.clone());
        let looking = {
            let st = self.st.lock().unwrap();
            st.account == Some(account) && st.room.as_ref() == Some(&room_id) && st.last_activity.is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        };
        let accounts = self.mgr.accounts().await;
        let me = accounts.iter().find(|a| a.id == account);
        if looking || me.is_none_or(|a| a.kind == AccountKind::Agent) || self.st.lock().unwrap().own_ids.contains(sender.as_str()) {
            return;
        }
        // A hidden vault's rooms and people must not reach the desktop's
        // notification history (or a locked screen): just "New message",
        // and not kept in that history at all.
        let hidden = me.is_some_and(|a| self.st.lock().unwrap().main_vault.as_ref().is_some_and(|m| m != &a.vault));
        let detail = if hidden && detail != notify::Detail::Off { notify::Detail::Nothing } else { detail };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some(room) = client.get_room(&room_id) else { return };
        let direct = room.is_direct().await.unwrap_or(false) || room.joined_members_count() <= 2;
        let mut names = vec![sender_of_me(&client), me.map(|a| a.display_name.clone()).unwrap_or_default()];
        names.retain(|n| n.chars().count() > 1);
        let mentioned = whisker_agent::memory::mentioned(&body, &names);
        let mode = room.notification_mode().await;
        let wanted = match mode {
            Some(Mode::Mute) => false,
            Some(Mode::AllMessages) => true,
            Some(Mode::MentionsAndKeywordsOnly) => mentioned,
            None => direct || mentioned,
        };
        if !wanted {
            return;
        }
        let who = sender_name.unwrap_or_else(|| sender.localpart().to_owned());
        let room_name = timeline::room_name(&room).await;
        let text = if timeline::is_undecryptable(&body) { "Encrypted message".to_owned() } else { body };
        let Some((summary, text)) = notify::content(detail, &who, &room_name, direct, &text) else { return };
        // One notification per room: a newer message replaces it.
        let replaces = self.st.lock().unwrap().notified.get(&key).filter(|(_, t)| t.elapsed() < Duration::from_secs(300)).map_or(0, |n| n.0);
        if let Ok(Some(id)) = tokio::task::spawn_blocking(move || notify::show(&summary, &text, replaces, hidden)).await {
            self.st.lock().unwrap().notified.insert(key, (id, Instant::now()));
        }
    }

    /// "Bob is typing…" under the open room.
    pub(crate) async fn show_typing(&self, key: &RoomKey) {
        let users = self.st.lock().unwrap().typing.get(key).cloned().unwrap_or_default();
        let room = self.mgr.client(key.0).await.and_then(|c| c.get_room(&key.1));
        let mut names = Vec::new();
        for u in &users {
            let n = match &room {
                Some(r) => timeline::member_profile(r, u).await.0,
                None => None,
            };
            names.push(n.unwrap_or_else(|| u.localpart().to_owned()));
        }
        let text = match names.as_slice() {
            [] => String::new(),
            [a] => format!("{a} is typing…"),
            [a, b] => format!("{a} and {b} are typing…"),
            [a, b, rest @ ..] => format!("{a}, {b} and {} more are typing…", rest.len()),
        };
        self.ui(move |u| u.set_typing_text(s(text)));
    }

    /// The draft changed: offer @-mentions or :emoji: for the word being
    /// typed, and say we're typing if that's on.
    pub(crate) async fn draft_edited(&self, text: String) {
        // Typing counts as use for auto-lock.
        self.touch();
        // A finished `:name:` becomes its emoji straight away.
        let word = last_word(&text);
        if let Some(e) = word
            .strip_prefix(':')
            .and_then(|w| w.strip_suffix(':'))
            .filter(|n| {
                let st = self.st.lock().unwrap();
                !n.is_empty() && !st.stickers.iter().any(|(_, x)| x.name == *n) && !st.emoji.iter().any(|(_, x)| x.name == *n)
            })
            .and_then(emoji::shortcode)
        {
            let new = format!("{}{e}", &text[..text.len() - word.len()]);
            self.st.lock().unwrap().draft = new.clone();
            self.ui(move |u| {
                u.set_suggestions(ModelRc::default());
                u.set_draft(s(&new));
                u.set_cursor_at(new.len() as i32);
                u.set_cursor_request(u.get_cursor_request() + 1);
            });
            return;
        }
        self.st.lock().unwrap().draft = text.clone();
        // (label, detail, insert, kind); built into Slint rows on the UI thread.
        let mut out: Vec<(String, String, String, i32)> = Vec::new();
        let mut pics: HashMap<String, Pixels> = HashMap::new();
        if let Some(q) = word.strip_prefix('@').filter(|q| !q.is_empty()) {
            if let Some((key, room)) = self.current_room().await {
                for (user, name) in best_members(&self.members(&key, &room).await, q).into_iter().take(6) {
                    out.push((name.clone(), user.to_string(), name, 0));
                }
            }
        // `:name` suggestions only on desktops. On phones the list was in
        // the way over the box, and isn't needed: the keyboard has emoji,
        // and a typed `:name:` sends your custom emoji or sticker anyway.
        } else if let Some(q) = word.strip_prefix(':').filter(|q| !cfg!(target_os = "android") && !q.is_empty() && !q.contains(':')) {
            let found: Vec<Sticker> = {
                let st = self.st.lock().unwrap();
                let list: Vec<Sticker> = st.stickers.iter().map(|(_, x)| x.clone()).collect();
                let found: Vec<Sticker> = stickers::suggest(&list, q).into_iter().take(4).cloned().collect();
                for x in &found {
                    if let Some(Some(p)) = st.sticker_pics.get(&x.name) {
                        pics.insert(x.name.clone(), p.clone());
                    }
                }
                found
            };
            if found.iter().any(|x| !pics.contains_key(&x.name)) {
                self.load_sticker_pics();
            }
            for x in &found {
                let tag = format!(":{}:", x.name);
                out.push((x.name.clone(), format!("{tag} · sticker"), tag, 2));
            }
            // Your custom emoji (their pictures under "emoji:name").
            let custom: Vec<Sticker> = {
                let st = self.st.lock().unwrap();
                let list: Vec<Sticker> = st.emoji.iter().map(|(_, x)| x.clone()).collect();
                let found: Vec<Sticker> = stickers::suggest(&list, q).into_iter().take(4).cloned().collect();
                for x in &found {
                    if let Some(Some(p)) = st.sticker_pics.get(&format!("emoji:{}", x.name)) {
                        pics.insert(format!("emoji:{}", x.name), p.clone());
                    }
                }
                found
            };
            for x in &custom {
                let tag = format!(":{}:", x.name);
                out.push((x.name.clone(), format!("{tag} · your emoji"), tag, 3));
            }
            for e in emoji::suggest(q).into_iter().take(8) {
                out.push((e.to_owned(), format!(":{}:", emoji::name_of(e)), e.to_owned(), 1));
            }
        }
        // Made for this text: the box may have moved on (sent, emptied,
        // another room) while they were looked up, and they'd stay open.
        let made_for = text.clone();
        self.ui(move |u| {
            if u.get_draft().as_str() != made_for {
                return;
            }
            let rows: Vec<Suggestion> = out
                .iter()
                .map(|(label, detail, insert, kind)| Suggestion {
                    picture: match kind {
                        1 => ui::emoji_image(label),
                        2 => pics.get(label).map(|p| Image::from_rgba8(p.clone())).unwrap_or_default(),
                        3 => pics.get(&format!("emoji:{label}")).map(|p| Image::from_rgba8(p.clone())).unwrap_or_default(),
                        _ => Image::default(),
                    },
                    label: s(label),
                    detail: s(detail),
                    insert: s(insert),
                    kind: *kind,
                })
                .collect();
            u.set_suggestions(ModelRc::new(VecModel::from(rows)));
        });
        self.composing(text.is_empty()).await;
    }

    /// Puts a picked suggestion in place of the word being typed.
    pub(crate) fn pick_suggestion(&self, insert: String, user: String) {
        let new = {
            let mut st = self.st.lock().unwrap();
            let word = last_word(&st.draft).len();
            let keep = st.draft.len() - word;
            let mut new = st.draft[..keep].to_owned();
            new.push_str(&insert);
            new.push(' ');
            if let Ok(u) = OwnedUserId::try_from(user) {
                st.mentions.push((insert.clone(), u));
            }
            st.draft = new.clone();
            new
        };
        self.ui(move |u| {
            u.set_suggestions(ModelRc::default());
            u.set_draft(s(&new));
            u.set_cursor_at(new.len() as i32);
            u.set_cursor_request(u.get_cursor_request() + 1);
        });
    }

    /// Joined members of a room, fetched at most once a minute.
    pub(crate) async fn members(&self, key: &RoomKey, room: &matrix_sdk::Room) -> Vec<(OwnedUserId, String)> {
        if let Some((t, m)) = self.st.lock().unwrap().members_cache.get(key)
            && t.elapsed() < Duration::from_secs(60)
        {
            return m.clone();
        }
        let me = room.own_user_id().to_owned();
        let list: Vec<(OwnedUserId, String)> = room
            .members_no_sync(matrix_sdk::RoomMemberships::JOIN)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.user_id() != me)
            .map(|m| (m.user_id().to_owned(), m.display_name().unwrap_or(m.user_id().localpart()).to_owned()))
            .collect();
        self.st.lock().unwrap().members_cache.insert(key.clone(), (Instant::now(), list.clone()));
        list
    }

    /// The draft changed: tell the room we're typing, if that's turned on.
    pub(crate) async fn composing(&self, empty: bool) {
        if !self.settings.lock().unwrap().send_typing {
            return;
        }
        let Some((key, room)) = self.current_room().await else { return };
        // The server shows it for a few seconds; refresh at most every 3.
        let due = {
            let mut st = self.st.lock().unwrap();
            let fresh = st.typing_sent.as_ref().is_some_and(|(k, t)| *k == key && t.elapsed() < Duration::from_secs(3));
            if empty {
                st.typing_sent.take().is_some()
            } else if fresh {
                false
            } else {
                st.typing_sent = Some((key.clone(), Instant::now()));
                true
            }
        };
        if due && let Err(e) = room.typing_notice(!empty).await {
            tracing::debug!("typing notice failed: {e}");
        }
    }
}
