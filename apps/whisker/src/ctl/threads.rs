//! Deleted messages, trust marks and threads.

use crate::*;

impl Ctl {
    pub(crate) fn remove_message(&self, key: &RoomKey, id: &OwnedEventId) {
        self.forget_deleted(key, std::slice::from_ref(id));
        // The room list's preview may have been the deleted message.
        self.schedule_rooms();
        if self.current().as_ref() == Some(key) {
            let c = self.clone();
            self.spawn(async move {
                c.show_messages().await;
                c.show_thread().await;
            });
        }
    }

    /// Drops every copy of deleted messages: in the chat, its reactions,
    /// pictures and link cards, the file list, and quotes in replies to it
    /// (which then say it was deleted).
    pub(crate) fn forget_deleted(&self, key: &RoomKey, ids: &[OwnedEventId]) -> bool {
        if ids.is_empty() {
            return false;
        }
        let mut st = self.st.lock().unwrap();
        let mut changed = false;
        if let Some(list) = st.messages.get_mut(key) {
            let n = list.len();
            list.retain(|m| !ids.contains(&m.event_id));
            changed |= list.len() != n;
        }
        if let Some(list) = st.reactions.get_mut(key) {
            let n = list.len();
            list.retain(|r| !ids.contains(&r.event_id) && !ids.contains(&r.target));
            changed |= list.len() != n;
        }
        if let Some(list) = st.votes.get_mut(key) {
            let n = list.len();
            list.retain(|v| !ids.contains(&v.event_id) && !ids.contains(&v.poll));
            changed |= list.len() != n;
        }
        if let Some(f) = st.files.as_mut().filter(|f| &f.key == key) {
            f.items.retain(|m| !ids.contains(&m.event_id));
        }
        for id in ids {
            st.pictures.remove(id);
            st.animations.remove(id);
            st.link_cards.remove(id);
            st.reply_cache.insert(id.clone(), Some(("↪".to_owned(), "a deleted message".to_owned())));
        }
        changed
    }

    /// Works out a room's read receipts again soon (at most every half
    /// second), then redraws it.
    /// Looks up whether `account` verified each of `users` it hasn't
    /// checked yet (from the local crypto store, no network), and redraws
    /// when one turns out verified or changed.
    pub(crate) fn fetch_trust(&self, account: AccountId, users: impl Iterator<Item = OwnedUserId>) {
        let todo: Vec<OwnedUserId> = {
            let mut st = self.st.lock().unwrap();
            let mut todo: Vec<OwnedUserId> = users.filter(|u| !st.trust.contains_key(&(account, u.clone()))).collect();
            todo.sort();
            todo.dedup();
            for u in &todo {
                st.trust.insert((account, u.clone()), ui::Trust::Unknown);
            }
            todo
        };
        if todo.is_empty() {
            return;
        }
        let c = self.clone();
        self.spawn(async move {
            let Some(client) = c.mgr.client(account).await else { return };
            let mut changed = false;
            for user in todo {
                let t = match client.encryption().get_user_identity(&user).await {
                    Ok(Some(i)) if i.has_verification_violation() => ui::Trust::Changed,
                    Ok(Some(i)) if i.is_verified() => ui::Trust::Verified,
                    Ok(Some(_)) => ui::Trust::Unverified,
                    _ => ui::Trust::Unknown,
                };
                changed |= matches!(t, ui::Trust::Verified | ui::Trust::Changed);
                c.st.lock().unwrap().trust.insert((account, user), t);
            }
            if changed && c.current().is_some_and(|k| k.0 == account) {
                c.show_messages().await;
            }
        });
    }

    pub(crate) fn schedule_marks(&self, key: RoomKey) {
        if !self.st.lock().unwrap().marks_pending.insert(key.clone()) {
            return;
        }
        let c = self.clone();
        self.spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            c.st.lock().unwrap().marks_pending.remove(&key);
            c.refresh_marks(&key).await;
            if c.current().as_ref() == Some(&key) {
                c.show_messages().await;
            }
        });
    }

    pub(crate) async fn refresh_marks(&self, key: &RoomKey) {
        let Some(room) = self.mgr.client(key.0).await.and_then(|c| c.get_room(&key.1)) else { return };
        let marks = timeline::read_marks(&room).await;
        self.st.lock().unwrap().marks.insert(key.clone(), marks);
    }

    /// Redraws the thread panel, if a thread is open.
    pub(crate) async fn show_thread(&self) {
        let (Some(key), Some(root)) = (self.current(), self.st.lock().unwrap().thread.clone()) else { return };
        let rows = self.rows_for(&key, Some(&root)).await;
        self.fetch_avatars(key.0, rows.iter().filter_map(|r| r.item.sender_avatar.clone()));
        let items: Vec<HistoryItem> = rows.iter().map(|r| r.item.clone()).collect();
        self.fetch_pictures(&key, &items);
        let px = self.avatars.clone();
        let sigs: Vec<u64> = rows.iter().map(|r| ui::row_sig(r, &px)).collect();
        self.ui(move |_| {
            ui::with(|m| {
                let items = m.message_rows(&rows, &sigs, &px);
                ui::sync_rows(&m.thread, items, |a, b| a.id == b.id);
            });
        });
    }

    pub(crate) async fn open_thread(&self, root: OwnedEventId) {
        self.st.lock().unwrap().thread = Some(root);
        self.ui(|u| {
            ui::with(|m| m.thread.set_vec(Vec::new()));
            u.set_profile_open(false);
            u.set_room_info_open(false);
            u.set_thread_open(true);
        });
        self.show_thread().await;
    }

    /// Sends `text` into the open thread.
    pub(crate) async fn thread_send(&self, text: String) {
        let text = text.trim().to_owned();
        let (Some((key, room)), Some(root)) = (self.current_room().await, self.st.lock().unwrap().thread.clone()) else { return };
        if text.is_empty() {
            return;
        }
        let latest = self.rows_for(&key, Some(&root)).await.last().map(|r| r.item.event_id.clone()).unwrap_or_else(|| root.clone());
        // Hidden in the thread: "/hidden text", or anything in a thread
        // that starts with a hidden event (so the whole thread stays hidden).
        let root_hidden = self.find(&key, root.as_str()).is_some_and(|m| m.is_hidden_event());
        let asked = text.strip_prefix("/hidden ").map(str::trim).filter(|r| !r.is_empty()).map(str::to_owned);
        if root_hidden || asked.is_some() {
            let text = asked.unwrap_or(text);
            self.ui(|u| u.set_stick_bottom(true));
            let shown = self.settings.lock().unwrap().show_hidden;
            match timeline::send_hidden(&room, &text, None, Some((&root, &latest))).await {
                Ok(_) if shown => self.status(""),
                Ok(_) => self.status("Sent as a hidden event: only apps that show hidden events see it (Settings → Show hidden events)."),
                Err(e) => self.status(format!("Couldn't send the hidden event: {e:#}")),
            }
            self.show_thread().await;
            return;
        }
        let me = room.own_user_id().to_owned();
        let account = self.mgr.accounts().await.into_iter().find(|a| a.id == key.0);
        // As the server's copy will show it: your name and picture in this
        // room (always saved here), else your account's. The account's could
        // still be loading, which left the name and picture blank until the
        // server's copy came.
        let mine = timeline::member_profile(&room, &me).await;
        let Ok(local) = OwnedEventId::try_from(format!("{}{}", timeline::LOCAL_ECHO, &whisker_core::vault::random_secret()[..12])) else { return };
        let item = HistoryItem {
            bot: false,
            event_id: local.clone(),
            sender: me,
            sender_name: mine.0.or_else(|| account.as_ref().and_then(|a| a.profile_name.clone())),
            sender_avatar: mine.1.or_else(|| account.and_then(|a| a.avatar)),
            body: text.clone(),
            ts: MilliSecondsSinceUnixEpoch::now(),
            reply_to: None,
            media: None,
            edited: false,
            notice: false,
            member: None,
            thread: Some(root.clone()),
            pills: Vec::new(),

            shield: None,
            details: Vec::new(),
            dev_only: false,
            poll: None,
        };
        self.merge(&key, vec![item]);
        self.show_thread().await;
        self.update_message(&key, &root);
        match timeline::send_in_thread(&room, &root, &latest, &text).await {
            Ok(real) => self.settle_echo(&key, &local, Some(real)).await,
            Err(e) => {
                self.settle_echo(&key, &local, None).await;
                self.status(format!("Not sent: {e:#}"));
            }
        }
        self.show_thread().await;
    }
}
