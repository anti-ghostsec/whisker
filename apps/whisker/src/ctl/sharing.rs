//! Forwarding's room choice, spaces, and sharing from other apps.

use crate::*;

impl Ctl {
    /// Fills the room list the Forward and Share dialogs pick from: the
    /// account's rooms whose name has `q`. Returns how many there are.
    pub(crate) async fn room_choices(&self, account: AccountId, q: String) -> usize {
        let q = q.to_lowercase();
        let rooms: Vec<_> = self.mgr.rooms(account).await.into_iter().filter(|r| !r.invite && !r.is_space && (q.is_empty() || r.name.to_lowercase().contains(&q))).collect();
        let n = rooms.len();
        self.fetch_avatars(account, rooms.iter().filter_map(|r| r.avatar.clone()));
        let px = self.avatars.clone();
        self.ui(move |_| {
            ui::with(|m| {
                let items: Vec<ForwardItem> = rooms
                    .iter()
                    .map(|r| {
                        let (initial, hue) = initial_hue(&r.name);
                        ForwardItem { id: s(r.room_id.as_str()), name: s(&r.name), initial, hue, avatar: m.avatar(&r.avatar, &px), sent: false }
                    })
                    .collect();
                m.forward.set_vec(items);
            });
        });
        n
    }

    pub(crate) async fn forward_to(&self, target: String) {
        let (Some(((account, from_id), event_id)), Some(sender)) = ({
            let st = self.st.lock().unwrap();
            (st.forwarding.clone(), st.forward_account)
        }) else {
            return;
        };
        let Some(client) = self.mgr.client(account).await else { return };
        // Sent by another account: the message is read with its own account
        // and sent with the other (a plain file's address travels in the
        // message; an encrypted file goes as a fresh copy with its own key).
        let Some(sending) = self.mgr.client(sender).await else { return };
        let (Some(from), Some(to)) = (client.get_room(&from_id), OwnedRoomId::try_from(target.as_str()).ok().and_then(|id| sending.get_room(&id))) else { return };
        // An edited text message goes as its newest text.
        let found = self.find(&(account, from_id.clone()), event_id.as_str());
        // An encrypted file goes as a fresh copy (downloaded, then uploaded
        // again with a key of its own), which takes a while for a big one:
        // say so, instead of a greyed button and nothing else.
        // Unless it's sent as it is (Settings): only by the account that has
        // it, so another account's copy never shares its address.
        let as_is = sender == account && self.settings.lock().unwrap().forward_as_is;
        if let Some(media) = found.as_ref().and_then(|m| m.media.as_ref()).filter(|m| !as_is && matches!(m.source, MediaSource::Encrypted(_))) {
            let size = media.size.map(|s| format!(" ({})", ui::human_size(s))).unwrap_or_default();
            self.ui(move |u| u.set_forward_status(s(format!("Copying the file{size}: it's downloaded, then uploaded again with a new key. This takes a while for a big file…"))));
        }
        let edited = found.filter(|m| m.edited && m.media.is_none()).map(|m| m.body);
        let mark = |sent: bool, id: String| {
            move |_: &AppWindow| {
                ui::with(|m| {
                    if let Some(i) = (0..m.forward.row_count()).find(|&i| m.forward.row_data(i).is_some_and(|r| r.id == id.as_str())) {
                        let mut r = m.forward.row_data(i).unwrap();
                        r.sent = sent;
                        m.forward.set_row_data(i, r);
                    }
                });
            }
        };
        self.ui(mark(true, target.clone()));
        let opts = self.settings.lock().unwrap().upload.clone();
        match timeline::forward(&from, &event_id, &to, edited.as_deref(), &opts, as_is).await {
            Ok(_) => {
                let name = timeline::room_name(&to).await;
                self.ui(move |u| u.set_forward_status(s(format!("Forwarded to {name}."))));
            }
            Err(e) => {
                let m = format!("Couldn't forward: {e:#}");
                self.ui(mark(false, target));
                self.ui(move |u| u.set_forward_status(s(m)));
            }
        }
    }

    // ---- spaces ----

    /// Fills the space page: the rooms the space lists, joined or not.
    pub(crate) async fn show_space(&self, key: &RoomKey, space: &matrix_sdk::Room) {
        let cached = self.st.lock().unwrap().space_rooms.get(key).filter(|(t, _)| t.elapsed() < Duration::from_secs(60)).map(|(_, l)| l.clone());
        let list = match cached {
            Some(l) => l,
            None => {
                self.ui(|u| {
                    u.set_space_loading(true);
                    u.set_space_rooms(ModelRc::default());
                });
                let l = timeline::space_rooms(space).await;
                self.st.lock().unwrap().space_rooms.insert(key.clone(), (Instant::now(), l.clone()));
                l
            }
        };
        if self.current().as_ref() != Some(key) {
            return;
        }
        self.fetch_avatars(key.0, list.iter().filter_map(|r| r.avatar.clone()));
        let client = space.client();
        let joined: Vec<bool> = list.iter().map(|r| client.get_room(&r.room_id).is_some_and(|x| x.state() == matrix_sdk::RoomState::Joined)).collect();
        let px = self.avatars.clone();
        self.ui(move |u| {
            let items: Vec<SpaceRoomItem> = ui::with(|m| {
                list.iter()
                    .zip(joined)
                    .map(|(r, joined)| {
                        let (initial, hue) = initial_hue(&r.name);
                        SpaceRoomItem {
                            id: s(r.room_id.as_str()),
                            name: s(&r.name),
                            topic: s(first_line(r.topic.as_deref().unwrap_or_default())),
                            members: s(if r.members == 1 {
                                "1 member".into()
                            } else {
                                format!("{} members", r.members)
                            }),
                            initial,
                            hue,
                            avatar: m.avatar(&r.avatar, &px),
                            joined,
                            space: r.is_space,
                            busy: false,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
            u.set_space_rooms(ModelRc::new(VecModel::from(items)));
            u.set_space_loading(false);
        });
    }

    /// Joins a room listed on the open space's page, then opens it.
    pub(crate) async fn space_join(&self, id: String) {
        let Some((key, space)) = self.current_room().await else { return };
        let Some(r) = self.st.lock().unwrap().space_rooms.get(&key).and_then(|(_, l)| l.iter().find(|r| r.room_id.as_str() == id).cloned()) else { return };
        let busy = |on: bool, id: String| {
            move |u: &AppWindow| {
                let rows = u.get_space_rooms();
                if let Some(i) = (0..rows.row_count()).find(|&i| rows.row_data(i).is_some_and(|x| x.id == id.as_str())) {
                    let mut x = rows.row_data(i).unwrap();
                    x.busy = on;
                    rows.set_row_data(i, x);
                }
            }
        };
        self.ui(busy(true, id.clone()));
        match timeline::join_listed(&space.client(), &r).await {
            Ok(room) => {
                self.st.lock().unwrap().space_rooms.remove(&key);
                self.ui(move |u| {
                    u.set_current_room(s(room.room_id().as_str()));
                    u.set_stick_bottom(true);
                });
                self.select_room(id).await;
            }
            Err(e) => {
                let m = format!("Couldn't join {}: {e:#}", r.name);
                self.ui(busy(false, id));
                self.ui(move |u| u.set_space_status(s(m)));
            }
        }
    }

    // ---- sharing from other apps ----

    /// Takes files or text shared from another app (any thread). Opens the
    /// Share dialog, or waits for the vault to be unlocked.
    pub(crate) fn receive_share(&self, items: Vec<share::Shared>) {
        let c = self.clone();
        self.spawn(async move {
            c.ui(|u| {
                let _ = u.show();
            });
            if items.is_empty() {
                return;
            }
            let (what, unlocked) = {
                let mut st = c.st.lock().unwrap();
                st.sharing.extend(items);
                (share::summary(&st.sharing), st.active_vault.is_some())
            };
            c.ui(move |u| u.set_share_what(s(what)));
            if unlocked {
                c.open_share().await;
            }
        });
    }

    /// The Share dialog: which account sends it (skipped when there's only one).
    pub(crate) async fn open_share(&self) {
        let (accounts, px) = self.picker_accounts().await;
        let only = (accounts.len() == 1).then(|| accounts[0].id);
        self.ui(move |u| {
            let items = account_items(&accounts, &px);
            u.set_share_accounts(ModelRc::new(VecModel::from(items)));
            u.set_share_step(0);
            u.set_share_query(s(""));
            u.set_share_status(s(""));
            u.set_share_busy(false);
            u.set_share_open(true);
        });
        if let Some(id) = only {
            self.share_pick_account(id.to_string()).await;
        }
    }

    pub(crate) async fn share_pick_account(&self, id: String) {
        let Ok(id) = id.parse::<AccountId>() else { return };
        self.st.lock().unwrap().share_account = Some(id);
        let name = self.mgr.accounts().await.into_iter().find(|a| a.id == id).map(|a| a.display_name).unwrap_or_default();
        self.ui(move |u| {
            ui::with(|m| m.forward.set_vec(Vec::new()));
            u.set_share_account_name(s(name));
            u.set_share_query(s(""));
            u.set_share_step(1);
        });
        // Right after unlock the account may still be loading its rooms.
        for _ in 0..30 {
            if self.st.lock().unwrap().share_account != Some(id) || self.room_choices(id, String::new()).await > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    pub(crate) async fn share_search(&self, q: String) {
        let Some(account) = self.st.lock().unwrap().share_account else { return };
        self.room_choices(account, q).await;
    }

    pub(crate) fn share_back(&self) {
        self.st.lock().unwrap().share_account = None;
        self.ui(|u| {
            ui::with(|m| m.forward.set_vec(Vec::new()));
            u.set_share_status(s(""));
            u.set_share_step(0);
        });
    }

    pub(crate) fn share_cancel(&self) {
        {
            let mut st = self.st.lock().unwrap();
            st.sharing.clear();
            st.share_account = None;
        }
        self.ui(|u| {
            u.set_share_open(false);
            u.set_share_what(s(""));
        });
    }

    /// Opens the room and sends everything shared to it in the background,
    /// the way files picked in a chat go: Whisker can be used meanwhile, the
    /// status line says how far it is, and its ✕ stops it.
    pub(crate) async fn share_to(&self, target: String) {
        let (Some(account), items) = ({
            let mut st = self.st.lock().unwrap();
            (st.share_account, std::mem::take(&mut st.sharing))
        }) else {
            return;
        };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some(room) = OwnedRoomId::try_from(target.as_str()).ok().and_then(|id| client.get_room(&id)) else {
            self.st.lock().unwrap().sharing = items;
            return;
        };
        {
            let mut st = self.st.lock().unwrap();
            st.share_account = None;
            st.account_chosen = true;
            st.account = Some(account);
            st.room = None;
        }
        self.sticker_vault_changed(false);
        let room_id = target.clone();
        self.ui(move |u| {
            u.set_share_busy(false);
            u.set_share_open(false);
            u.set_share_what(s(""));
            u.set_share_status(s(""));
            u.set_exploring(false);
            u.set_pane(2);
            u.set_current_room(s(&room_id));
        });
        let c = self.clone();
        self.spawn(async move {
            let ticket = c.uploads_start();
            let total = items.iter().filter(|i| !matches!(i, share::Shared::TooBig(_))).count();
            let mut too_big = Vec::new();
            let mut failed = Vec::new();
            let mut sent = 0;
            let mut stopped = false;
            for item in items {
                if c.upload_stopped(ticket) {
                    stopped = true;
                    break;
                }
                let r = match item {
                    share::Shared::File { name, data } => {
                        c.status(if total > 1 { format!("Sending {} of {total}: {name}…", sent + 1) } else { format!("Sending {name}…") });
                        let opts = c.settings.lock().unwrap().upload.clone();
                        c.stoppable(ticket, timeline::send_bytes(&room, &name, data, &opts)).await.map_err(|e| (name, e))
                    }
                    share::Shared::Text(t) => c.stoppable(ticket, async { timeline::send_text(&room, &t, None, &[]).await.map(drop) }).await.map_err(|e| ("the text".into(), e)),
                    share::Shared::TooBig(name) => {
                        too_big.push(name);
                        continue;
                    }
                };
                match r {
                    Ok(_) => sent += 1,
                    Err((_, e)) if e.to_string() == "cancelled" => {
                        stopped = true;
                        break;
                    }
                    Err((name, e)) => failed.push(format!("{name}: {e:#}")),
                }
            }
            c.uploads_end();
            let mut notes = Vec::new();
            if stopped {
                notes.push(format!("Stopped: sent {sent} of {total}."));
            }
            match failed.as_slice() {
                [] => {}
                [one] => notes.push(format!("Couldn't send {one}")),
                many => notes.push(format!("Couldn't send {} files. {}", many.len(), many.join("; "))),
            }
            if !too_big.is_empty() {
                notes.push(format!("Not sent (over 100 MB): {}", too_big.join(", ")));
            }
            c.status(notes.join(" "));
            c.refresh_accounts_only().await;
        });
        self.select_room(target).await;
        // More came in while the first lot was being chosen for.
        let more = !self.st.lock().unwrap().sharing.is_empty();
        if more {
            let what = share::summary(&self.st.lock().unwrap().sharing);
            self.ui(move |u| u.set_share_what(s(what)));
            self.open_share().await;
        }
    }
}
