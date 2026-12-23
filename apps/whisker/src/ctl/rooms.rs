//! Picking an account or room, its encryption choices and what's been read.

use crate::*;

impl Ctl {
    pub(crate) async fn select_account(&self, id: String) {
        let Ok(id) = id.parse::<AccountId>() else { return };
        if let Some(left) = self.current().filter(|k| k.0 != id) {
            self.let_go(&left);
        }
        {
            let mut st = self.st.lock().unwrap();
            st.account_chosen = true;
            if st.account == Some(id) {
                return;
            }
            st.account = Some(id);
            st.room = None;
            st.reply_to = None;
            release_pending(std::mem::take(&mut st.pending_files));
            st.editing = None;
            st.explore = Default::default();
        }
        self.ui(|u| {
            ui::with(|m| m.messages.set_vec(Vec::new()));
            u.set_reply_to(s(""));
            u.set_pending_files(ModelRc::default());
            u.set_editing(s(""));
            u.set_public_rooms(ModelRc::default());
            u.set_exploring(false);
        });
        // The room list first: that's what the click was for.
        self.refresh_rooms().await;
        self.refresh_accounts_only().await;
    }

    pub(crate) fn cycle_tag(&self, current: String) {
        let c = self.clone();
        self.spawn(async move {
            let tags: Vec<String> = c.mgr.all_tags().await.into_iter().collect();
            let next = if current.is_empty() {
                tags.first().cloned()
            } else {
                tags.iter().position(|t| *t == current).and_then(|i| tags.get(i + 1).cloned())
            };
            c.st.lock().unwrap().tag_filter = next.clone();
            let label = next.unwrap_or_default();
            c.ui(move |u| u.set_tag_filter(s(label)));
            c.refresh_accounts().await;
        });
    }

    pub(crate) async fn search_rooms(&self, q: String) {
        self.st.lock().unwrap().room_search = q;
        self.refresh_rooms().await;
    }

    /// The note about elliptic curves goes away for the open room (until
    /// Whisker restarts).
    pub(crate) fn hide_ecc_note(&self) {
        let Some(key) = self.current() else { return };
        self.st.lock().unwrap().ecc_hidden.insert(key);
        self.ui(|u| u.set_current_room_ecc_only(false));
    }

    /// The "this device isn't verified" line goes away for the open
    /// account (until Whisker restarts).
    pub(crate) fn hide_device_note(&self) {
        let Some((account, _)) = self.current() else { return };
        self.st.lock().unwrap().device_note_hidden.insert(account);
        self.ui(|u| u.set_current_device_unverified(false));
    }

    /// Adds a room to the open space, or takes it out.
    pub(crate) async fn space_child(&self, id: String, add: bool) {
        let Some((_, space)) = self.current_room().await else { return };
        let Ok(child) = OwnedRoomId::try_from(id) else { return };
        match whisker_core::rooms::set_space_child(&space.client(), &space, &child, add).await {
            Ok(()) => {
                self.open_room_info().await;
                self.refresh_rooms().await;
            }
            Err(e) => {
                let m = format!("{e:#}");
                self.ui(move |u| u.set_room_info_status(s(m)));
            }
        }
    }

    /// Turns encryption on in the open room (for good), then shows its
    /// info again.
    pub(crate) async fn room_encrypt(&self) {
        let Some((_, room)) = self.current_room().await else { return };
        match room.enable_encryption().await {
            Ok(()) => self.status("Encryption is on in this room: new messages are encrypted. Earlier ones stay as they were."),
            Err(e) => self.status(format!("Couldn't turn encryption on: {e}")),
        }
        self.open_room_info().await;
    }

    /// Moves the open chat to a new one with the post-quantum lock, and
    /// opens that.
    /// A member's changed post-quantum identity accepted, as compared.
    pub(crate) async fn accept_pq_identity(&self, user: String, identity: String) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        match whisker_core::secure::accept_identity(&client, &user, &identity) {
            Ok(true) => self.status(format!("Accepted {user}'s new post-quantum identity: their devices under it get padlocked messages again.")),
            Ok(false) => self.status("That identity is no longer the one waiting; look again."),
            Err(e) => self.status(format!("Couldn't accept it: {e:#}")),
        }
        self.open_room_info().await;
    }

    pub(crate) async fn move_to_pq(&self) {
        let Some((_, room)) = self.current_room().await else { return };
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        self.ui(|u| u.set_moving_pq(true));
        let r = whisker_core::rooms::move_to_pq(&client, &room).await;
        self.ui(|u| u.set_moving_pq(false));
        match r {
            Ok(new) => {
                self.status("Moved: everyone was invited to the new chat with the post-quantum lock, and told so in the old one.");
                self.select_room(new.room_id().to_string()).await;
            }
            Err(e) => self.status(format!("Couldn't move it: {e:#}")),
        }
    }

    /// Messages in the open room go without the post-quantum lock (other
    /// apps can read them), or with it again. This account's only: another
    /// of yours in the same room keeps its own padlock.
    pub(crate) async fn set_pq_off(&self, off: bool) {
        let Some((_, room)) = self.current_room().await else { return };
        whisker_core::secure::set_lock_off(room.own_user_id(), room.room_id(), off);
        self.ui(move |u| u.set_pq_off(off));
        self.status(if off {
            "Messages here now go without the post-quantum lock (only the usual encryption), so other apps can read them. Tap the padlock to lock them again; it's on again after a restart."
        } else {
            "Messages here have the post-quantum lock again."
        });
    }

    /// Seals messages in the open room (made without the lock), or stops.
    pub(crate) async fn set_seal_on(&self, on: bool) {
        let Some((account, room_id)) = self.current() else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some(room) = client.get_room(&room_id) else { return };
        if let Err(e) = whisker_core::secure::set_lock_on(&room, on) {
            self.status(format!("Couldn't change the lock: {e:#}"));
            return;
        }
        self.ui(move |u| u.set_seal_on(on));
        if on {
            self.status("Your messages here now have the post-quantum lock too. Only Whisker can read them: other apps show nothing, and Whisker users read them once their Whisker has seen your key (you need to be online once after that).");
            let r = room.clone();
            self.spawn(async move {
                if let Err(e) = whisker_core::secure::announce(&r).await {
                    tracing::info!("couldn't announce this device's post-quantum key: {e:#}");
                }
            });
        } else {
            self.status("Your messages here go with the usual encryption only again, so other apps can read them.");
        }
    }

    pub(crate) async fn select_room(&self, id: String) {
        let Ok(room_id) = OwnedRoomId::try_from(id) else { return };
        self.end_preview();
        self.st.lock().unwrap().row_limit = None;
        // A video playing in the room being left stops.
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        player::stop(&self.ui);
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some(room) = client.get_room(&room_id) else { return };
        let key = (account, room_id.clone());
        if let Some(left) = self.current().filter(|k| *k != key) {
            self.let_go(&left);
        }
        // A post-quantum room: this device's key is said there (once), so
        // the others can hand it the room's secrets.
        if room.state() == matrix_sdk::RoomState::Joined {
            let r = room.clone();
            self.spawn(async move {
                if let Err(e) = whisker_core::secure::announce(&r).await {
                    tracing::info!("couldn't announce this device's post-quantum key: {e:#}");
                }
                if let Err(e) = whisker_core::secure::catch_up(&r).await {
                    tracing::info!("couldn't hand earlier post-quantum room secrets out: {e:#}");
                }
            });
        }
        let joined = room.state() == matrix_sdk::RoomState::Joined;
        let pq = joined && whisker_core::secure::kind(&room).await.pq;
        let off = whisker_core::secure::lock_off(room.own_user_id(), &room_id);
        let encrypted = room.latest_encryption_state().await.map(|e| e.is_encrypted()).unwrap_or(false);
        let ecc_only = joined && encrypted && !pq && !self.st.lock().unwrap().ecc_hidden.contains(&key);
        let can_seal = joined && encrypted && !pq;
        let seal_on = can_seal && whisker_core::secure::lock_on(&room);
        let direct = room.is_direct().await.unwrap_or(false) && room.joined_members_count() + room.invited_members_count() <= 2;
        // Your other devices send this one no keys while it isn't verified:
        // a quiet line says so (asked off the room's way, it may ask the
        // server).
        if !self.st.lock().unwrap().device_note_hidden.contains(&account) {
            let me = self.clone();
            let c = client.clone();
            self.spawn(async move {
                let unverified = whisker_core::verify::known_identity(&c).await == Some(true) && whisker_core::verify::own_session(&c).await == 1;
                me.ui(move |u| u.set_current_device_unverified(unverified));
            });
        } else {
            self.ui(|u| u.set_current_device_unverified(false));
        }
        self.ui(move |u| {
            u.set_current_room_pq(pq);
            u.set_pq_off(off);
            u.set_current_room_can_seal(can_seal);
            u.set_seal_on(seal_on);
            u.set_current_room_ecc_only(ecc_only);
            u.set_current_room_direct(direct);
        });
        // An invitation opens as a card with Accept / Decline.
        if room.state() == matrix_sdk::RoomState::Invited {
            {
                let mut st = self.st.lock().unwrap();
                st.room = Some(room_id.clone());
                st.reply_to = None;
                release_pending(std::mem::take(&mut st.pending_files));
                st.editing = None;
            }
            let from = match room.invite_details().await {
                Ok(i) => i.inviter.map(|m| m.display_name().unwrap_or(m.user_id().as_str()).to_owned()).unwrap_or_else(|| i.inviter_id.to_string()),
                Err(_) => String::new(),
            };
            self.ui(move |u| {
                u.set_current_invite(true);
                u.set_invite_from(s(from));
                u.set_loading_history(false);
            });
            self.refresh_rooms().await;
            return self.show_messages().await;
        }
        self.ui(|u| u.set_current_invite(false));
        // A room whose creation event isn't here yet (just made or joined
        // elsewhere): the server says whether it's a space, or a space
        // opened as a chat.
        if room.create_content().is_none() {
            timeline::check_room_type(&room).await;
        }
        // A space opens (double-clicked; a click only folds it) as a page
        // of its rooms, unfolded in the list.
        if timeline::is_space(&room) {
            {
                let mut st = self.st.lock().unwrap();
                st.closed_spaces.remove(&room_id);
                st.room = Some(room_id.clone());
                st.reply_to = None;
                release_pending(std::mem::take(&mut st.pending_files));
                st.editing = None;
                st.thread = None;
            }
            self.ui(|u| {
                ui::with(|m| m.messages.set_vec(Vec::new()));
                u.set_current_space(true);
                u.set_thread_open(false);
                u.set_loading_history(false);
                u.set_reply_to(s(""));
                u.set_pending_files(ModelRc::default());
                u.set_editing(s(""));
                u.set_space_status(s(""));
            });
            self.refresh_rooms().await;
            return self.show_space(&key, &room).await;
        }
        self.ui(|u| u.set_current_space(false));
        // Where you'd read up to, before opening it marks it read.
        let read = timeline::own_read(&room).await;
        {
            let mut st = self.st.lock().unwrap();
            match read {
                Some(r) => st.last_read.insert(key.clone(), r),
                None => st.last_read.remove(&key),
            };
        }
        self.ui(|u| {
            u.set_last_read_id(s(""));
            u.set_last_read_seen(false);
        });
        // Encrypted rooms need the full member list before the first send;
        // fetch it now so pressing Enter doesn't wait for it.
        if room.encryption_state().is_encrypted() {
            let r = room.clone();
            let (c, k) = (self.clone(), key.clone());
            tokio::spawn(async move {
                let started = Instant::now();
                if r.sync_members().await.is_ok() {
                    tracing::debug!(room = %r.room_id(), ms = started.elapsed().as_millis() as u64, "members fetched ahead of sending");
                    // Read receipts are looked up per member: again, now
                    // that all of them are known.
                    if c.current().as_ref() == Some(&k) {
                        c.schedule_marks(k);
                    }
                }
            });
        }
        {
            let mut st = self.st.lock().unwrap();
            st.room = Some(room_id.clone());
            st.reply_to = None;
            release_pending(std::mem::take(&mut st.pending_files));
            st.editing = None;
            st.checked.clear();
            st.thread = None;
            st.row_limit = Some(ROWS_FIRST);
            st.window.remove(&key);
        }
        let pins = room.pinned_event_ids().map_or(0, |v| v.len()) as i32;
        self.ui(move |u| {
            u.set_current_pins(pins);
            u.set_thread_open(false);
            u.set_loading_history(true);
            u.set_reply_to(s(""));
            u.set_pending_files(ModelRc::default());
            u.set_editing(s(""));
            u.set_checked_count(0);
            u.set_stick_bottom(true);
        });
        // What we already have goes up first; the rest follows.
        self.show_messages().await;
        self.show_typing(&key).await;
        self.schedule_marks(key.clone());
        // Can our account kick or ban here, and delete others' messages?
        // (Only the second shows Delete on their messages.)
        let (can_moderate, can_delete_others) = match (room.power_levels().await, client.user_id()) {
            (Ok(pl), Some(me)) => (pl.user_can_kick(me) || pl.user_can_ban(me), pl.user_can_redact_event_of_other(me)),
            _ => (false, false),
        };
        let files_go = whisker_core::anoncat::deletes_files(&client);
        self.ui(move |u| {
            u.set_can_moderate(can_moderate);
            u.set_can_delete_others(can_delete_others);
            u.set_files_deleted_too(files_go);
        });
        self.refresh_rooms().await;

        let fetched = self.st.lock().unwrap().older.contains_key(&key);
        if !fetched {
            match timeline::history(&room, None, PAGE).await {
                Ok(page) => {
                    self.mgr.note_history(account, &room_id, &page.items);
                    self.merge(&key, page.items);
                    self.merge_reactions(&key, page.reactions);
                    self.merge_votes(&key, page.votes);
                    self.forget_deleted(&key, &page.gone);
                    self.st.lock().unwrap().older.insert(key.clone(), page.older);
                    if self.current().as_ref() == Some(&key) {
                        self.show_messages().await;
                    }
                }
                // A server in the room being down mustn't fill the status
                // line: new messages still come with syncing, and it's
                // tried again next time the room opens.
                Err(e) => tracing::info!("couldn't load history of {room_id}: {e:#}"),
            }
        }
        self.ui(|u| u.set_loading_history(false));
        // The history brought more members (and their receipts) with it.
        self.schedule_marks(key.clone());
        self.grow_messages(&key).await;
        self.show_last_read(&key).await;
        self.mark_read(&key).await;
    }

    /// The row of `key`'s loaded messages that its last read falls on: the
    /// message itself, or the last one shown before its time (it may have
    /// been a reaction or something else not shown). `Err` when that's
    /// older than all that's loaded; `Ok(None)` when it's the newest (all
    /// read) or there's no last read.
    pub(crate) async fn last_read_row(&self, key: &RoomKey) -> Result<Option<OwnedEventId>, ()> {
        let Some((id, ts)) = self.st.lock().unwrap().last_read.get(key).cloned() else { return Ok(None) };
        let rows = self.rows(key).await;
        let Some(newest) = rows.last() else { return Ok(None) };
        if newest.item.event_id == id || ts.is_some_and(|t| newest.item.ts <= t) {
            return Ok(None);
        }
        if let Some(r) = rows.iter().find(|r| r.item.event_id == id) {
            return Ok(Some(r.item.event_id.clone()));
        }
        match ts {
            Some(t) if rows.first().is_some_and(|r| r.item.ts <= t) => Ok(rows.iter().rev().find(|r| r.item.ts <= t).map(|r| r.item.event_id.clone())),
            _ => Err(()),
        }
    }

    /// Marks where you'd read the open room up to (a "New" line under that
    /// message), with a button to jump there while it's out of view.
    pub(crate) async fn show_last_read(&self, key: &RoomKey) {
        let id = match self.last_read_row(key).await {
            Ok(None) => return,
            Ok(Some(row)) => row.to_string(),
            // Further back than what's loaded: the button fetches it.
            Err(()) => match self.st.lock().unwrap().last_read.get(key) {
                Some((id, _)) => id.to_string(),
                None => return,
            },
        };
        if self.current().as_ref() == Some(key) {
            self.ui(move |u| u.set_last_read_id(s(id)));
        }
    }

    /// "Jump to last read": fetches older messages until it's loaded, draws
    /// the rows around it, and scrolls there.
    pub(crate) async fn jump_last_read(&self) {
        let Some(key) = self.current() else { return };
        let mut row = self.last_read_row(&key).await;
        for _ in 0..JUMP_LOOKS {
            if row.is_ok() {
                break;
            }
            let more = self.st.lock().unwrap().older.get(&key).cloned().flatten().is_some();
            if !more || self.current().as_ref() != Some(&key) {
                break;
            }
            self.fetch_older().await;
            row = self.last_read_row(&key).await;
        }
        let Ok(Some(row)) = row else {
            self.ui(|u| u.set_last_read_seen(true));
            return self.status("Couldn't reach where you last read: it's further back than the server gives.");
        };
        self.st.lock().unwrap().row_limit = None;
        self.window_around(&key, &row).await;
        self.show_messages().await;
        let id = row.to_string();
        self.ui(move |u| {
            u.set_stick_bottom(false);
            u.set_last_read_id(s(id.clone()));
            u.set_jump_id(s(id));
        });
    }

    /// Clears a room's unread badge now and tells the server (privately).
    pub(crate) async fn mark_read(&self, key: &RoomKey) {
        if let Some(n) = self.mgr.rooms(key.0).await.iter().find(|r| r.room_id == key.1).map(|r| r.unread) {
            self.st.lock().unwrap().cleared.insert(key.clone(), n);
        }
        self.st.lock().unwrap().fresh.remove(key);
        self.refresh_rooms().await;
        if let Err(e) = self.mgr.mark_read(key.0, &key.1).await {
            tracing::debug!("read receipt failed: {e}");
        }
    }
}
