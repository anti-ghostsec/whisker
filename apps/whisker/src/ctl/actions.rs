//! What's done to a message: its menu, votes, reactions and forwarding.

use crate::*;

impl Ctl {
    pub(crate) async fn message_action(&self, action: String, id: String) {
        // A link in a message's text. A person named there: a reply to them
        // (their profile is in the message's menu). Anything else opens.
        if let Some(l) = action.strip_prefix("link|") {
            let found = match self.current_room().await {
                Some((key, _)) => self.find(&key, &id),
                None => None,
            };
            match (room_link(l), found) {
                (Some(RoomLink::User(user)), Some(m)) if !m.notice => match OwnedUserId::try_from(user) {
                    Ok(u) => self.greet(&m, u).await,
                    Err(_) => {}
                },
                _ => self.open_any_link(l.to_owned()).await,
            }
            return;
        }
        let Some((key, room)) = self.current_room().await else { return };
        let Some(m) = self.find(&key, &id) else { return };
        match action.as_str() {
            // Clicking a name replies, but not when that "click" ended a drag selection.
            #[cfg(not(target_os = "android"))]
            "reply" if select::take_just_dragged() => {}
            "jump" => {
                if let Some(target) = m.reply_to.clone() {
                    self.jump_to(&key, &room, target).await;
                }
            }
            "reply" => {
                self.st.lock().unwrap().reply_to = Some(m.event_id.clone());
                let label = format!("{}: {}", ui::short_name(m.sender_label()), m.body.lines().next().unwrap_or_default());
                self.ui(move |u| {
                    u.set_editing(s(""));
                    u.set_reply_label(s(label));
                    u.set_reply_to(s(&id));
                });
            }
            "quote" => {
                let quoted: String = m.body.lines().map(|l| format!("> {l}\n")).collect();
                self.ui(move |u| {
                    let draft = format!("{quoted}\n{}", u.get_draft());
                    // Ready to type the answer under the quote.
                    u.set_cursor_at((quoted.len() + 1) as i32);
                    u.set_draft(s(draft));
                    u.set_cursor_request(u.get_cursor_request() + 1);
                });
            }
            // Developer mode: everything a room event changed.
            "changes" => {
                let text = m.details.join("\n");
                self.ui(move |u| {
                    u.set_select_title(s("What changed"));
                    u.set_select_text(s(text));
                });
            }
            "source" => {
                let text = match room.event(&m.event_id, None).await {
                    Ok(ev) => {
                        let pretty = |j: &str| serde_json::from_str::<serde_json::Value>(j).and_then(|v| serde_json::to_string_pretty(&v)).unwrap_or_else(|_| j.to_owned());
                        let shown = pretty(ev.raw().json().get());
                        match ev.encryption_info() {
                            Some(info) => format!("{shown}\n\n// Decrypted. Sent from session {}.", info.sender_device.as_deref().map(|d| d.as_str()).unwrap_or("unknown")),
                            None => shown,
                        }
                    }
                    Err(e) => format!("Couldn't fetch the source: {e}"),
                };
                self.ui(move |u| {
                    u.set_select_title(s("Message source"));
                    u.set_select_text(s(text));
                });
            }
            "edit" => {
                self.st.lock().unwrap().editing = Some(m.event_id.clone());
                // A file's text is its caption, or a stand-in when it has none.
                let body = if m.media.is_some() && !timeline::is_caption(&m.body) { String::new() } else { m.body.clone() };
                self.ui(move |u| {
                    u.set_reply_to(s(""));
                    u.set_editing(s(&id));
                    u.set_draft(s(body));
                });
            }
            "delete" => {
                // Our own message's files, read before deleting empties it,
                // so the server can delete them too (anoncat).
                let files = if m.sender == room.own_user_id() { whisker_core::anoncat::own_files(&room, &m.event_id).await } else { Vec::new() };
                match room.redact(&m.event_id, None, None).await {
                Ok(_) => {
                    self.delete_files(&room, files);
                    let n = {
                        let mut st = self.st.lock().unwrap();
                        st.checked.remove(&m.event_id);
                        st.checked.len()
                    };
                    self.ui(move |u| u.set_checked_count(n as i32));
                    self.remove_message(&key, &m.event_id)
                }
                Err(e) => self.status(format!("Couldn't delete: {e}")),
                }
            }
            "bookmark" => self.toggle_bookmark(&key, &m).await,
            // The small box on a message: ticked or not.
            "check" => {
                let n = {
                    let mut st = self.st.lock().unwrap();
                    if !st.checked.remove(&m.event_id) {
                        st.checked.insert(m.event_id.clone());
                    }
                    st.checked.len()
                };
                self.ui(move |u| u.set_checked_count(n as i32));
                self.update_message(&key, &m.event_id);
            }
            "uncheck-all" => {
                let was: Vec<OwnedEventId> = self.st.lock().unwrap().checked.drain().collect();
                self.ui(|u| u.set_checked_count(0));
                for id in &was {
                    self.update_message(&key, id);
                }
            }
            // Everything ticked, deleted one after another; the chat stays
            // where it is.
            "delete-checked" => {
                let ids: Vec<OwnedEventId> = self.st.lock().unwrap().checked.iter().cloned().collect();
                // Others' messages (ticked to save their pictures) only
                // where this account may delete them.
                let others_ok = self.read(|u| u.get_can_delete_others()).await.unwrap_or(false);
                let me = room.own_user_id().to_owned();
                let (ids, kept): (Vec<OwnedEventId>, Vec<OwnedEventId>) = ids.into_iter().partition(|id| others_ok || self.find(&key, id.as_str()).is_some_and(|m| m.sender == me));
                if ids.is_empty() {
                    return self.status("None of the checked messages are yours to delete.");
                }
                let total = ids.len();
                self.status(format!("Deleting {total} messages…"));
                let mut gone = Vec::new();
                let mut failed = None;
                for id in ids {
                    let files = if self.find(&key, id.as_str()).is_some_and(|m| m.sender == me) { whisker_core::anoncat::own_files(&room, &id).await } else { Vec::new() };
                    match room.redact(&id, None, None).await {
                        Ok(_) => {
                            self.delete_files(&room, files);
                            gone.push(id)
                        }
                        Err(e) => failed = Some(e.to_string()),
                    }
                }
                let n = {
                    let mut st = self.st.lock().unwrap();
                    for id in &gone {
                        st.checked.remove(id);
                    }
                    st.checked.len()
                };
                self.ui(move |u| u.set_checked_count(n as i32));
                self.forget_deleted(&key, &gone);
                self.schedule_rooms();
                if self.current().as_ref() == Some(&key) {
                    self.show_messages().await;
                    self.show_thread().await;
                }
                match failed {
                    Some(e) => self.status(format!("Deleted {} of {total}; the rest couldn't be ({e}) and are still ticked", gone.len())),
                    None if kept.is_empty() => self.status(format!("Deleted {total} messages")),
                    None => self.status(format!("Deleted {total} messages; {} checked aren't yours, so they're left (and still ticked)", kept.len())),
                }
            }
            "kick" | "ban" => {
                let a = if action == "kick" {
                    ModAction::Kick { user: m.sender.clone(), reason: None }
                } else {
                    ModAction::Ban { user: m.sender.clone(), reason: None }
                };
                match a.apply(&room).await {
                    Ok(()) => self.status(format!("Done: {a}")),
                    Err(e) => self.status(format!("Failed: {e}")),
                }
            }
            "retry-media" if self.st.lock().unwrap().picture_unreadable.contains(&m.event_id) => self.view_image(&key, m).await,
            "retry-media" => self.retry_picture(&key, m),
            "link-preview" => {
                let url = {
                    let mut st = self.st.lock().unwrap();
                    st.link_cards.get_mut(&m.event_id).filter(|c| c.state == ui::CardState::Offer).map(|c| {
                        c.state = ui::CardState::Loading;
                        c.url.clone()
                    })
                };
                if let Some(url) = url {
                    self.update_message(&key, &m.event_id);
                    self.load_link_card(&key, m.event_id.clone(), url);
                }
            }
            "copy-file" => {
                let Some(media) = &m.media else { return };
                let (link, keyed) = files::link_for(&media.source, &room, &m.event_id);
                self.ui(move |u| u.invoke_copy_text(s(link)));
                if keyed {
                    self.status("Copied. The file is encrypted, so the link works for people in this room.");
                }
            }
            // Whisker's own notes (where history starts) are nobody's.
            "profile" if m.notice && m.event_id.as_str().starts_with("$whisker-") => {}
            // A join, leave, kick…: the person it's about, not who did it.
            // A pin change: the message it's about.
            "profile" if m.notice && m.reply_to.is_some() => {
                if let Some(target) = m.reply_to.clone() {
                    self.jump_to(&key, &room, target).await;
                }
            }
            "profile" => self.open_profile(&key, m.member.as_ref().map_or_else(|| m.sender.clone(), |c| c.user.clone())).await,
            // Block (Matrix's ignore): from the message menu, when turned on.
            "block" if !m.notice && !m.sender.as_str().is_empty() => {
                self.profile_action("ignore".into(), m.sender.to_string()).await;
                self.load_blocked().await;
            }
            "save" => self.save_media(&key, m, false).await,
            "save-checked" => self.save_checked(&key).await,
            "share-checked" => self.share_checked(&key).await,
            "share" => self.save_media(&key, m, true).await,
            a @ ("save-sticker" | "save-emoji") => {
                let Some(media) = m.media.clone() else { return };
                let as_emoji = a == "save-emoji";
                let stem = media.name.rsplit_once('.').map_or(media.name.as_str(), |(a, _)| a).to_owned();
                let suggested = stickers::clean_name(&stem).unwrap_or_default();
                // Custom emoji are plain files (that's how every app reads
                // them): an encrypted picture needs a plain copy.
                let note = if as_emoji && matches!(media.source, MediaSource::Encrypted(_)) {
                    "This picture is encrypted. Custom emoji have to be plain files, so saving it uploads an unencrypted copy (without its metadata) that your server can see."
                } else {
                    ""
                };
                {
                    let mut st = self.st.lock().unwrap();
                    st.sticker_from = Some(media);
                    st.sticker_as_emoji = as_emoji;
                }
                self.ui(move |u| {
                    u.set_sticker_name(s(suggested));
                    u.set_sticker_error(s(""));
                    u.set_sticker_as_emoji(as_emoji);
                    u.set_sticker_note(s(note));
                    u.set_sticker_save_open(true);
                });
            }
            "play" if m.media.is_none() => self.play_youtube(&key, m).await,
            "play" => {
                PLAY_BIG.store(false, std::sync::atomic::Ordering::Relaxed);
                self.play_media(&key, m).await
            }
            "play-big" => {
                PLAY_BIG.store(true, std::sync::atomic::Ordering::Relaxed);
                self.play_media(&key, m).await
            }
            "view" => self.view_image(&key, m).await,
            // From the room panel's file list: the message it came in.
            // From the room's files: the list stays open when the message
            // is too far back to load.
            "show-in-chat" => {
                if self.scroll_to(&key, &m.event_id).await || self.go_back_to(&key, &room, &m).await {
                    let id = m.event_id.to_string();
                    // The panel goes first. On a phone the chat isn't drawn
                    // while it's open: rows made with the message already
                    // marked never scrolled to it (nothing changed for
                    // them), so it stayed wherever the chat was. Marked a
                    // moment later, once the chat is back, it's scrolled to.
                    self.ui(|u| {
                        u.set_room_info_open(false);
                        u.set_jump_id(s(""));
                    });
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    self.ui(move |u| u.set_jump_id(s(id)));
                } else {
                    self.status("That's further back than Whisker loads at once. Play, save or forward it from here.");
                }
            }
            // From the room's files: played big, as there's no message on
            // screen to play it in; anything else is saved.
            "open-file" => match m.media.as_ref().map(|md| &md.kind) {
                Some(MediaKind::Video | MediaKind::Audio) => {
                    PLAY_BIG.store(true, std::sync::atomic::Ordering::Relaxed);
                    // Already playing in its message: made big.
                    #[cfg(any(target_os = "linux", target_os = "android", windows))]
                    if player::is_loaded(m.event_id.as_str()) {
                        return player::set_large(&self.ui, true);
                    }
                    self.play_media(&key, m).await;
                }
                Some(MediaKind::Image) => self.view_image(&key, m).await,
                // Whisker can't show it: on Android, which app to open it
                // with (or Save, unencrypted) is asked, never saved at once.
                #[cfg(target_os = "android")]
                _ => self.offer_file(&key, m, file_apps::How::View).await,
                #[cfg(not(target_os = "android"))]
                _ => self.save_media(&key, m, false).await,
            },
            "forward" => self.open_forward(key, m.event_id).await,
            "thread" => self.open_thread(m.thread.clone().unwrap_or(m.event_id)).await,
            a if a.starts_with("react:") => self.toggle_reaction(&key, &room, &m.event_id, &a[6..]).await,
            a if a.starts_with("vote:") => self.vote(&key, &room, m, &a[5..]).await,
            "end-poll" => {
                if let Err(e) = whisker_core::polls::end(&room, &m.event_id).await {
                    self.status(format!("Couldn't end the poll: {e:#}"));
                }
            }
            _ => {}
        }
    }

    /// Picks `answer` in a poll (or takes it back if it was picked). With
    /// one answer allowed, picking another replaces it; with more, it's
    /// added (while there's room).
    pub(crate) async fn vote(&self, key: &RoomKey, room: &matrix_sdk::Room, m: HistoryItem, answer: &str) {
        let Some(poll) = &m.poll else { return };
        let me = room.own_user_id().to_owned();
        let (picked, ended) = {
            let st = self.st.lock().unwrap();
            let votes: Vec<&whisker_core::polls::Vote> = st.votes.get(key).map(|l| l.iter().filter(|v| v.poll == m.event_id).collect()).unwrap_or_default();
            let t = whisker_core::polls::tally(poll, &m.sender, &votes, Some(&me));
            let picked: Vec<String> = poll.answers.iter().zip(&t.mine).filter(|(_, mine)| **mine).map(|((id, _), _)| id.clone()).collect();
            (picked, t.ended)
        };
        if ended {
            return self.status("This poll has ended.");
        }
        let mut now = picked.clone();
        if now.iter().any(|a| a == answer) {
            now.retain(|a| a != answer);
        } else if poll.max_selections == 1 {
            now = vec![answer.to_owned()];
        } else if now.len() < poll.max_selections {
            now.push(answer.to_owned());
        } else {
            return self.status(format!("You can pick at most {} answers: take one back first.", poll.max_selections));
        }
        // Shown at once; the server's copy replaces it.
        let local = whisker_core::polls::Vote {
            event_id: OwnedEventId::try_from(format!("{}vote-{}", timeline::LOCAL_ECHO, whisker_core::vault::random_secret())).unwrap_or_else(|_| m.event_id.clone()),
            poll: m.event_id.clone(),
            sender: me,
            ts: MilliSecondsSinceUnixEpoch::now(),
            answers: now.clone(),
            end: false,
        };
        let local_id = local.event_id.clone();
        self.merge_votes(key, vec![local]);
        self.update_message(key, &m.event_id);
        let res = whisker_core::polls::vote(room, &m.event_id, &now).await;
        {
            let mut st = self.st.lock().unwrap();
            if let Some(list) = st.votes.get_mut(key) {
                list.retain(|v| v.event_id != local_id);
            }
        }
        match res {
            Ok(id) => {
                let vote = whisker_core::polls::Vote { event_id: id, poll: m.event_id.clone(), sender: room.own_user_id().to_owned(), ts: MilliSecondsSinceUnixEpoch::now(), answers: now, end: false };
                self.merge_votes(key, vec![vote]);
            }
            Err(e) => self.status(format!("Couldn't vote: {e:#}")),
        }
        self.update_message(key, &m.event_id);
    }

    /// Adds our `emoji` reaction to a message, or takes it back if it's there.
    pub(crate) async fn toggle_reaction(&self, key: &RoomKey, room: &matrix_sdk::Room, target: &OwnedEventId, emoji: &str) {
        let me = room.own_user_id().to_owned();
        let ours = self.st.lock().unwrap().reactions.get(key).and_then(|l| l.iter().find(|r| &r.target == target && r.key == emoji && r.sender == me).map(|r| r.event_id.clone()));
        match ours {
            Some(id) => {
                if let Some(l) = self.st.lock().unwrap().reactions.get_mut(key) {
                    l.retain(|r| r.event_id != id);
                }
                self.update_message(key, target);
                if !id.as_str().starts_with(timeline::LOCAL_ECHO) {
                    match room.redact(&id, None, None).await {
                        Err(e) => self.status(format!("Couldn't remove the reaction: {e}")),
                        // Your own custom emoji: anoncat deletes its file with
                        // the reaction, so it's uploaded again from the vault.
                        Ok(_) if whisker_core::anoncat::is_kept(emoji) && whisker_core::anoncat::deletes_files(&room.client()) => {
                            let name = self.st.lock().unwrap().emoji.iter().find(|(_, x)| x.mxc().is_some_and(|m| m.as_str() == emoji)).map(|(_, x)| x.name.clone());
                            if let Some(name) = name {
                                let c = self.clone();
                                self.spawn(async move {
                                    // After the server's deleted it.
                                    tokio::time::sleep(Duration::from_secs(3)).await;
                                    c.reupload_emoji(&name).await;
                                });
                            }
                        }
                        Ok(_) => {}
                    }
                }
            }
            None => {
                // Show it straight away; swap in the real id once sent.
                let Ok(local) = OwnedEventId::try_from(format!("{}{}", timeline::LOCAL_ECHO, &whisker_core::vault::random_secret()[..12])) else { return };
                let r = timeline::Reaction { event_id: local, target: target.clone(), key: emoji.to_owned(), sender: me };
                self.merge_reactions(key, vec![r.clone()]);
                self.update_message(key, target);
                let sent = timeline::react(room, target, emoji).await;
                let mut st = self.st.lock().unwrap();
                let list = st.reactions.entry(key.clone()).or_default();
                match sent {
                    Ok(id) => {
                        if list.iter().any(|x| x.event_id == id) {
                            list.retain(|x| x.event_id != r.event_id);
                        } else if let Some(x) = list.iter_mut().find(|x| x.event_id == r.event_id) {
                            x.event_id = id;
                        }
                    }
                    Err(e) => {
                        list.retain(|x| x.event_id != r.event_id);
                        drop(st);
                        self.status(format!("Couldn't react: {e:#}"));
                    }
                }
                self.update_message(key, target);
            }
        }
    }

    /// The signed-in accounts for Forward's and Share's account choice,
    /// with their pictures on the way.
    pub(crate) async fn picker_accounts(&self) -> (Vec<AccountSummary>, PixelCache) {
        let accounts = self.mgr.accounts().await;
        for a in &accounts {
            if let Some(m) = &a.avatar {
                self.fetch_avatars(a.id, [m.clone()]);
            }
        }
        (accounts, self.avatars.clone())
    }

    /// Opens "Forward to…" for a message, listing the account's rooms.
    pub(crate) async fn open_forward(&self, key: RoomKey, event_id: OwnedEventId) {
        let account = key.0;
        {
            let mut st = self.st.lock().unwrap();
            st.forwarding = Some((key, event_id));
            st.forward_account = Some(account);
        }
        let (accounts, px) = self.picker_accounts().await;
        self.ui(move |u| {
            u.set_forward_accounts(ModelRc::new(VecModel::from(account_items(&accounts, &px))));
            u.set_forward_account(s(account.to_string()));
            u.set_forward_query(s(""));
            u.set_forward_status(s(""));
            u.set_forward_open(true);
        });
        self.forward_search(String::new()).await;
    }

    /// Forwarding from another of the signed-in accounts.
    pub(crate) async fn forward_pick_account(&self, id: String) {
        let Ok(id) = id.parse::<AccountId>() else { return };
        self.st.lock().unwrap().forward_account = Some(id);
        self.ui(move |u| {
            u.set_forward_account(s(id.to_string()));
            u.set_forward_query(s(""));
            u.set_forward_status(s(""));
        });
        self.forward_search(String::new()).await;
    }

    pub(crate) async fn forward_search(&self, q: String) {
        let Some(account) = self.st.lock().unwrap().forward_account else { return };
        self.room_choices(account, q).await;
    }
}
