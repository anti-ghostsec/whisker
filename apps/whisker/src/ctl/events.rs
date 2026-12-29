//! Auto-lock and what the accounts report.

use crate::*;

impl Ctl {
    /// Locks everything once the user has been idle for the chosen time.
    pub(crate) async fn auto_lock_loop(self) {
        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;
            let minutes = self.settings.lock().unwrap().auto_lock_minutes;
            let idle = self.st.lock().unwrap().last_activity.map(|t| t.elapsed());
            if minutes > 0 && idle.is_some_and(|d| d >= Duration::from_secs(minutes * 60)) {
                self.lock().await;
            }
        }
    }

    /// Feeds live events from every account into the UI.
    pub(crate) async fn pump(self) {
        let mut rx = self.mgr.subscribe();
        loop {
            let ev = match rx.recv().await {
                Ok(ev) => ev,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    // Fell behind (a big catch-up sync on several accounts):
                    // what was skipped is fetched again, as after a gap.
                    tracing::warn!("{n} events skipped; fetching the open room again");
                    if let Some(key) = self.current() {
                        self.fill_gap(key);
                    }
                    self.refresh_rooms().await;
                    continue;
                }
                Err(_) => return,
            };
            let selected = |a: AccountId| self.st.lock().unwrap().account == Some(a);
            match ev {
                ClientEvent::AccountsChanged => self.refresh_accounts().await,
                // Its server moved and it carries on at the new address (a
                // new client): the room list comes from that one now.
                ClientEvent::Moved { account } => {
                    tracing::info!("account {account} follows its server to a new address");
                    self.refresh_accounts().await;
                    if selected(account) {
                        self.refresh_rooms().await;
                    }
                }
                ClientEvent::Synced { account } => {
                    self.st.lock().unwrap().counts_stale.insert(account);
                    // Back in touch: a "can't reach" from a moment ago is over,
                    // unless it's the account being looked at that's still out.
                    let still = {
                        let mut st = self.st.lock().unwrap();
                        st.offline.remove(&account);
                        st.account.is_some_and(|a| st.offline.contains(&a))
                    };
                    if self.st.lock().unwrap().failed.remove(&account).is_some() {
                        self.show_account_problem().await;
                    }
                    if !still {
                        self.ui(|u| {
                            if u.get_status() == OFFLINE {
                                u.set_status(s(""));
                            }
                        });
                    }
                    let first = self.st.lock().unwrap().synced.insert(account);
                    if first {
                        // Signed in (or unlocked): what it and its twins share, both ways.
                        self.queue_twin_keys(account, None, true).await;
                        self.refresh_accounts().await;
                        let c = self.clone();
                        tokio::spawn(async move {
                            c.mgr.fill_previews(account).await;
                            c.schedule_rooms();
                        });
                    } else if selected(account) {
                        self.schedule_rooms();
                    } else {
                        // Another account: only its count, a few times a minute at most.
                        let pending = std::mem::replace(&mut self.st.lock().unwrap().counts_pending, true);
                        if !pending {
                            let c = self.clone();
                            self.spawn(async move {
                                tokio::time::sleep(Duration::from_secs(3)).await;
                                c.st.lock().unwrap().counts_pending = false;
                                c.refresh_account_counts(None).await;
                            });
                        }
                    }
                }
                ClientEvent::Message { account, room_id, event_id, sender, sender_name, sender_avatar, body, origin_server_ts, reply_to, media, thread, pills, shield, poll, is_notice, .. } => {
                    {
                        let c = self.clone();
                        let (room_id, sender, name, body) = (room_id.clone(), sender.clone(), sender_name.clone(), body.clone());
                        self.spawn(async move { c.maybe_notify(account, room_id, sender, name, body, origin_server_ts).await });
                    }
                    let key = (account, room_id);
                    // New since the last sync, from someone else, in a room that
                    // isn't open: counts towards the room's badge.
                    let live = self.st.lock().unwrap().synced.contains(&account);
                    if live && self.current().as_ref() != Some(&key) && !self.st.lock().unwrap().own_ids.contains(sender.as_str()) {
                        self.st.lock().unwrap().fresh.entry(key.clone()).or_default().insert(event_id.clone());
                    }
                    let item = HistoryItem { event_id, sender, sender_name, sender_avatar, body, ts: origin_server_ts, reply_to, media: media.map(|m| *m), edited: false, notice: false, member: None, thread: thread.clone(), pills, shield, details: Vec::new(), dev_only: false, poll, bot: is_notice };
                    // Kept for every room, so opening one shows something at once
                    // (its history still loads on first open).
                    self.merge(&key, vec![item]);
                    {
                        if self.current().as_ref() == Some(&key) {
                            self.st.lock().unwrap().fresh.remove(&key);
                            // A thread reply updates its thread, not the timeline's end.
                            match &thread {
                                Some(root) => self.update_message(&key, root),
                                None => self.append_last(&key).await,
                            }
                            let c = self.clone();
                            let k = key.clone();
                            self.spawn(async move { c.mark_read(&k).await });
                        }
                    }
                    if selected(account) {
                        self.schedule_rooms();
                    }
                }
                ClientEvent::Gap { account, room_id, joined } => {
                    let key = (account, room_id);
                    // What's cached may have a hole before the newest: the
                    // history is fetched afresh (now if the room is open, or
                    // just joined, for its place in the room list; otherwise
                    // when it's next opened).
                    self.st.lock().unwrap().older.remove(&key);
                    // Just joined: a twin may have the keys for what was said before.
                    if joined {
                        for twin in whisker_core::twins::twins_of(&self.mgr, key.0).await {
                            self.queue_twin_keys(twin, Some(vec![key.1.clone()]), false).await;
                        }
                    }
                    if self.current().as_ref() == Some(&key) || joined {
                        self.fill_gap(key);
                    }
                }
                ClientEvent::Notice { account, room_id, item } => {
                    let key = (account, room_id);
                    if self.st.lock().unwrap().older.contains_key(&key) {
                        self.merge(&key, vec![*item]);
                        if self.current().as_ref() == Some(&key) && { let p = self.settings.lock().unwrap(); p.show_events || p.developer_mode || p.show_hidden } {
                            self.append_last(&key).await;
                        }
                    }
                }
                ClientEvent::Typing { account, room_id, users } => {
                    let key = (account, room_id);
                    self.st.lock().unwrap().typing.insert(key.clone(), users);
                    if self.current().as_ref() == Some(&key) {
                        self.show_typing(&key).await;
                    }
                }
                ClientEvent::RoomKeys { account, rooms } => {
                    self.queue_twin_keys(account, Some(rooms.clone()), false).await;
                    for room_id in rooms {
                        self.redecrypt((account, room_id));
                    }
                }
                ClientEvent::Receipts { account, room_id } => {
                    let key = (account, room_id);
                    if self.current().as_ref() == Some(&key) {
                        self.schedule_marks(key);
                    }
                }
                ClientEvent::Edited { account, room_id, target, sender, body } => {
                    let key = (account, room_id);
                    let found = {
                        let mut st = self.st.lock().unwrap();
                        // Only the message's own sender can edit it.
                        st.messages.get_mut(&key).and_then(|l| l.iter_mut().find(|m| m.event_id == target && m.sender == sender)).map(|m| {
                            m.body = body;
                            m.edited = true;
                        })
                    };
                    if found.is_some() {
                        self.update_message(&key, &target);
                    }
                }
                ClientEvent::Reaction { account, room_id, reaction } => {
                    let key = (account, room_id);
                    if self.st.lock().unwrap().older.contains_key(&key) {
                        let target = reaction.target.clone();
                        self.merge_reactions(&key, vec![reaction]);
                        self.update_message(&key, &target);
                    }
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                ClientEvent::Call { account, room_id, sender, said, ts } => {
                    let c = self.clone();
                    self.spawn(async move { c.call_said(account, room_id, sender, said, ts).await });
                }
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                ClientEvent::Call { .. } => {}
                ClientEvent::Vote { account, room_id, vote } => {
                    let key = (account, room_id);
                    if self.st.lock().unwrap().older.contains_key(&key) {
                        let poll = vote.poll.clone();
                        self.merge_votes(&key, vec![vote]);
                        self.update_message(&key, &poll);
                    }
                }
                ClientEvent::Redacted { account, room_id, target } => {
                    let key = (account, room_id);
                    // A vote taken back by deleting it.
                    let unvoted = {
                        let mut st = self.st.lock().unwrap();
                        let list = st.votes.entry(key.clone()).or_default();
                        let hit = list.iter().find(|v| v.event_id == target).map(|v| v.poll.clone());
                        list.retain(|v| v.event_id != target);
                        hit
                    };
                    if let Some(poll) = unvoted {
                        self.update_message(&key, &poll);
                        continue;
                    }
                    // A taken-back reaction, or a deleted message.
                    let unreacted = {
                        let mut st = self.st.lock().unwrap();
                        let list = st.reactions.entry(key.clone()).or_default();
                        let hit = list.iter().find(|r| r.event_id == target).map(|r| r.target.clone());
                        list.retain(|r| r.event_id != target);
                        hit
                    };
                    match unreacted {
                        Some(message) => self.update_message(&key, &message),
                        None => self.remove_message(&key, &target),
                    }
                }
                ClientEvent::Identities { account, users } => {
                    // Looked up again as their messages are next drawn.
                    let had = {
                        let mut st = self.st.lock().unwrap();
                        users.iter().fold(false, |had, u| st.trust.remove(&(account, u.clone())).is_some() || had)
                    };
                    if had && self.current().is_some_and(|k| k.0 == account) {
                        let c = self.clone();
                        self.spawn(async move { c.show_messages().await });
                    }
                }
                ClientEvent::Verification { account, user, flow_id, state } => {
                    let c = self.clone();
                    self.spawn(async move { c.on_verification(account, user, flow_id, state).await });
                }
                ClientEvent::AccountError { account, message } => {
                    let message = tidy_error(&message);
                    self.st.lock().unwrap().failed.insert(account, message.clone());
                    self.show_account_problem().await;
                    if message == OFFLINE {
                        // Said only for the account being looked at: another
                        // account's server (or proxy) being out of reach kept
                        // putting it back while this one worked fine.
                        self.st.lock().unwrap().offline.insert(account);
                        if selected(account) {
                            self.status(message);
                        }
                    } else {
                        self.status(message);
                    }
                }
            }
        }
    }
}
